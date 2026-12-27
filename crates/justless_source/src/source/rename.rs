use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use syn::visit::{self, Visit};
use tempfile::NamedTempFile;

use justless_core::workspace::{Workspace, lock_state};
use justless_graph::index::Index;
use justless_syntax::polyglot::Grammar;
use justless_syntax::rust_syntax::Kind as RefKind;
use justless_syntax::syntax_check::{self, Change, Verdict};

use super::{
    Snapshot, clipped, format_rejection, reject_workspace_symlinks, replaceable, revision_for,
    workspace_file, write_in_place,
};

// ---------------------------------------------------------------------------
// Deterministic Workspace-Wide AST-Safe Symbol Rename Engine
// ---------------------------------------------------------------------------

/// One exact identifier token occurrence slated for replacement inside a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameSpan {
    pub bytes: Range<usize>,
    pub line: usize,
    pub column: usize,
    pub snippet: String,
    /// Optional per-span replacement text (e.g. expanding `{ foo }` to `{ foo: bar }`
    /// to preserve JS/TS object property keys); defaults to `RenamePlan::new_name`.
    pub replacement: Option<String>,
}

/// All AST-verified identifier replacements planned for a single workspace file,
/// bound to that file's path-bound content revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRename {
    pub path: String,
    pub revision: String,
    pub replacements: Vec<RenameSpan>,
}

/// A deterministic, dry-runnable multi-file symbol rename plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamePlan {
    pub qualified: String,
    pub old_name: String,
    pub new_name: String,
    pub kind: String,
    pub definition_file: String,
    pub definition_line: usize,
    pub files: Vec<FileRename>,
    /// Non-fatal manual-review notes (e.g. files referencing the symbol outside
    /// an explicit `--file` scope).
    pub warnings: Vec<String>,
}

impl RenamePlan {
    pub fn total_replacements(&self) -> usize {
        self.files.iter().map(|file| file.replacements.len()).sum()
    }
}

/// Per-file summary returned by [`apply_symbol_rename`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenamedFile {
    pub path: String,
    pub revision: String,
    pub replacements: usize,
    pub lines: Vec<usize>,
}

/// Outcome of atomically applying a [`RenamePlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameReport {
    pub qualified: String,
    pub old_name: String,
    pub new_name: String,
    pub files: Vec<RenamedFile>,
    pub total_replacements: usize,
}

/// Plans a workspace-wide, AST-safe rename of `symbol_query` to `new_name`.
///
/// Validates identifier syntax, reserved keywords, symbol uniqueness (never
/// guesses on ambiguous short names), and scope collisions before reading
/// candidate files discovered across the entire workspace index.
/// Synthetic descriptor for a Rust `enum` variant or `struct` named field
/// resolved via `Enum::Variant` / `Struct::field` when `Index::select` has no
/// direct entry for the member.
struct RustMemberTarget {
    parent_id: usize,
    owner_name: String,
    kind: &'static str,
    old_name: String,
    qualified: String,
    def_file: String,
    def_line: usize,
    sibling_names: BTreeSet<String>,
}

fn find_rust_member_in_items(
    items: &[syn::Item],
    parent_kind: &str,
    parent_short: &str,
    parent_line: usize,
    member_name: &str,
    member_line: Option<usize>,
) -> Option<(usize, BTreeSet<String>)> {
    for item in items {
        match item {
            syn::Item::Enum(en)
                if parent_kind == "enum"
                    && RustRenameVisitor::clean_ident(&en.ident) == parent_short
                    && en.ident.span().start().line == parent_line =>
            {
                let mut siblings = BTreeSet::new();
                let mut found_line = None;
                for v in &en.variants {
                    let vname = RustRenameVisitor::clean_ident(&v.ident);
                    let vline = v.ident.span().start().line;
                    if vname == member_name && member_line.is_none_or(|l| l == vline) {
                        found_line = Some(vline);
                    }
                    siblings.insert(vname);
                }
                if let Some(line) = found_line {
                    return Some((line, siblings));
                }
            }
            syn::Item::Struct(st)
                if parent_kind == "struct"
                    && RustRenameVisitor::clean_ident(&st.ident) == parent_short
                    && st.ident.span().start().line == parent_line =>
            {
                if let syn::Fields::Named(fields) = &st.fields {
                    let mut siblings = BTreeSet::new();
                    let mut found_line = None;
                    for f in &fields.named {
                        if let Some(ident) = &f.ident {
                            let fname = RustRenameVisitor::clean_ident(ident);
                            let fline = ident.span().start().line;
                            if fname == member_name && member_line.is_none_or(|l| l == fline) {
                                found_line = Some(fline);
                            }
                            siblings.insert(fname);
                        }
                    }
                    if let Some(line) = found_line {
                        return Some((line, siblings));
                    }
                }
            }
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content
                    && let Some(found) = find_rust_member_in_items(
                        inner,
                        parent_kind,
                        parent_short,
                        parent_line,
                        member_name,
                        member_line,
                    )
                {
                    return Some(found);
                }
            }
            _ => {}
        }
    }
    None
}

fn resolve_rust_member_query(
    workspace: &Workspace,
    index: &Index,
    query: &str,
) -> Option<RustMemberTarget> {
    let (sym_part, loc_filter) = match query.split_once('@') {
        Some((s, l)) => (s, Some(l)),
        None => (query, None),
    };
    let (parent_query, member_name) = sym_part.rsplit_once("::")?;
    if parent_query.is_empty() || member_name.is_empty() {
        return None;
    }
    let (file_filter, line_filter) = match loc_filter {
        Some(loc) => match loc.rsplit_once(':') {
            Some((f, l)) if l.parse::<usize>().is_ok() => (Some(f), l.parse::<usize>().ok()),
            _ => (Some(loc), None),
        },
        None => (None, None),
    };
    let parent_id = index.select(parent_query).ok()?;
    let parent_def = &index.definitions[parent_id];
    if !parent_def.location.file.ends_with(".rs")
        || !matches!(parent_def.kind.as_str(), "enum" | "struct")
    {
        return None;
    }
    if let Some(f) = file_filter
        && parent_def.location.file != f
    {
        return None;
    }
    let (parent_short, _) = symbol_short_and_scope(&parent_def.qualified);
    let snap = Snapshot::open(workspace, &parent_def.location.file).ok()?;
    let ast = justless_syntax::rust_syntax::parse_file(&snap.text).ok()?;
    let (def_line, sibling_names) = find_rust_member_in_items(
        &ast.items,
        &parent_def.kind,
        parent_short,
        parent_def.declaration,
        member_name,
        line_filter,
    )?;
    let kind = if parent_def.kind == "enum" {
        "variant"
    } else {
        "field"
    };
    Some(RustMemberTarget {
        parent_id,
        owner_name: parent_short.to_owned(),
        kind,
        old_name: member_name.to_owned(),
        qualified: format!("{}::{member_name}", parent_def.qualified),
        def_file: parent_def.location.file.clone(),
        def_line,
        sibling_names,
    })
}

fn rust_items_have_competing_field(
    items: &[syn::Item],
    owner_name: &str,
    field_name: &str,
    in_owner_mod: bool,
    cur_mod: &mut Vec<String>,
    owner_scope: Option<&RustTargetScope>,
) -> bool {
    for item in items {
        match item {
            syn::Item::Struct(st) => {
                let sname = RustRenameVisitor::clean_ident(&st.ident);
                let is_target_owner = sname == owner_name
                    && owner_scope.map_or(in_owner_mod, |scope| cur_mod == &scope.def_mod.path);
                if !is_target_owner
                    && let syn::Fields::Named(fields) = &st.fields
                    && fields.named.iter().any(|f| {
                        f.ident
                            .as_ref()
                            .is_some_and(|id| RustRenameVisitor::clean_ident(id) == field_name)
                    })
                {
                    return true;
                }
            }
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    cur_mod.push(RustRenameVisitor::clean_ident(&m.ident));
                    let found = rust_items_have_competing_field(
                        inner,
                        owner_name,
                        field_name,
                        false,
                        cur_mod,
                        owner_scope,
                    );
                    cur_mod.pop();
                    if found {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

fn plan_rust_member_rename(
    workspace: &Workspace,
    index: &Index,
    member: RustMemberTarget,
    new_name: &str,
    include_files: Option<&[String]>,
    root_given: bool,
) -> Result<RenamePlan> {
    let old_name = member.old_name.as_str();
    ensure!(
        new_name != old_name,
        "new symbol name `{new_name}` is identical to current name `{old_name}`"
    );
    validate_rename_identifier(new_name, true, None)?;
    ensure!(
        !member.sibling_names.contains(new_name),
        "name collision: `{new_name}` already exists on `{}` in {}",
        member.owner_name,
        member.def_file
    );

    let mut candidates = BTreeSet::new();
    let mut importing_target = BTreeSet::new();
    candidates.insert(member.def_file.clone());
    for edge in index.incoming(member.parent_id) {
        if edge.location.file.ends_with(".rs") {
            candidates.insert(edge.location.file.clone());
        }
        if let Some(from_id) = edge.from
            && index.definitions[from_id].location.file.ends_with(".rs")
        {
            candidates.insert(index.definitions[from_id].location.file.clone());
        }
    }
    let (rust_available_mods, rust_private_use_mods) = discover_rust_reexport_files(
        workspace,
        index,
        member.parent_id,
        &member.owner_name,
        &mut candidates,
        &mut importing_target,
    );
    let owner_scope = build_rust_target_scope(
        index,
        member.parent_id,
        &member.owner_name,
        rust_available_mods,
        rust_private_use_mods,
    );
    let parent_def = &index.definitions[member.parent_id];
    let crate_name = owner_scope
        .as_ref()
        .map(|s| s.crate_name.as_str())
        .unwrap_or_else(|| parent_def.qualified.split("::").next().unwrap_or(""));
    let def_crate_prefix = owner_scope
        .as_ref()
        .map(|s| s.def_crate_prefix.as_str())
        .unwrap_or_else(|| rust_crate_root_prefix(&member.def_file));
    let crate_root_mod = owner_scope
        .as_ref()
        .map(|s| s.crate_root_mod.clone())
        .unwrap_or_else(|| rust_crate_root_mod(&member.def_file, crate_name));
    for rs_file in index.files.keys() {
        if !rs_file.ends_with(".rs") || candidates.contains(rs_file) {
            continue;
        }
        if !rust_same_crate_file(rs_file, crate_name, def_crate_prefix, &crate_root_mod) {
            continue;
        }
        if let Ok(snap) = Snapshot::open(workspace, rs_file)
            && contains_ident_word(&snap.text, old_name)
        {
            candidates.insert(rs_file.clone());
        }
    }

    if let Some(filters) = include_files {
        let mut normalized = Vec::with_capacity(filters.len());
        for raw in filters {
            normalized.push(normalize_rename_filter(workspace, raw, root_given)?);
        }
        let whole_workspace = normalized
            .iter()
            .any(|entry| matches!(entry, RenameFilter::WholeWorkspace));
        if !whole_workspace {
            candidates.retain(|file| {
                normalized.iter().any(|entry| match entry {
                    RenameFilter::WholeWorkspace => true,
                    RenameFilter::Path(prefix) => {
                        file == prefix
                            || file
                                .strip_prefix(prefix.as_str())
                                .is_some_and(|rest| rest.starts_with('/'))
                    }
                })
            });
        }
        for entry in &normalized {
            let RenameFilter::Path(path_str) = entry else {
                continue;
            };
            if workspace
                .source_path(path_str)
                .is_ok_and(|path| path.is_file())
            {
                ensure!(
                    path_str.ends_with(".rs"),
                    "--file `{path_str}` is not in the same language family as `{}` ({})",
                    member.qualified,
                    member.def_file
                );
                candidates.insert(path_str.clone());
            }
        }
    }

    ensure!(
        !candidates.is_empty(),
        "no workspace files matched for renaming `{}`",
        member.qualified
    );

    let has_competing_field = member.kind == "field"
        && index.files.keys().any(|rs_file| {
            if !rs_file.ends_with(".rs") {
                return false;
            }
            let Ok(snap) = Snapshot::open(workspace, rs_file) else {
                return false;
            };
            if !snap.text.contains("struct") || !contains_ident_word(&snap.text, old_name) {
                return false;
            }
            let Ok(ast) = justless_syntax::rust_syntax::parse_file(&snap.text) else {
                return false;
            };
            let mut cur_mod = rust_file_mod_in_crate(rs_file, crate_name);
            rust_items_have_competing_field(
                &ast.items,
                &member.owner_name,
                old_name,
                rs_file == &member.def_file,
                &mut cur_mod,
                owner_scope.as_ref(),
            )
        });

    let empty_impls = BTreeSet::new();
    let mut files = Vec::new();
    let mut saw_definition_file = false;
    for file in &candidates {
        let snap = Snapshot::open(workspace, file)
            .with_context(|| format!("failed to open {file} while planning rename"))?;
        let raw_spans = find_rust_identifier_spans(
            index,
            file,
            &snap.text,
            old_name,
            new_name,
            member.kind,
            Some(&member.owner_name),
            Some(RustAssocKind::Inherent),
            has_competing_field,
            None,
            owner_scope.as_ref(),
            &empty_impls,
        )?;
        if raw_spans.is_empty() {
            continue;
        }
        if file == &member.def_file {
            saw_definition_file = true;
        }
        let replacements = raw_spans
            .into_iter()
            .map(|(bytes, custom)| make_rename_span(&snap, bytes, custom))
            .collect();
        files.push(FileRename {
            path: file.clone(),
            revision: snap.revision,
            replacements,
        });
    }

    ensure!(
        !files.is_empty(),
        "no AST identifier occurrences of `{old_name}` found to rename"
    );
    if candidates.contains(&member.def_file) {
        ensure!(
            saw_definition_file,
            "could not locate identifier `{old_name}` in definition file {}",
            member.def_file
        );
    }
    Ok(RenamePlan {
        qualified: member.qualified,
        old_name: member.old_name,
        new_name: new_name.to_owned(),
        kind: member.kind.to_owned(),
        definition_file: member.def_file,
        definition_line: member.def_line,
        files,
        warnings: Vec::new(),
    })
}

pub fn plan_symbol_rename(
    workspace: &Workspace,
    index: &Index,
    symbol_query: &str,
    new_name: &str,
    include_files: Option<&[String]>,
    root_given: bool,
) -> Result<RenamePlan> {
    let query = symbol_query.trim();
    ensure!(!query.is_empty(), "symbol query must not be empty");
    let target_id = match index.select(query) {
        Ok(id) => id,
        Err(orig_err) => {
            if let Some(member) = resolve_rust_member_query(workspace, index, query) {
                return plan_rust_member_rename(
                    workspace,
                    index,
                    member,
                    new_name,
                    include_files,
                    root_given,
                );
            }
            return Err(orig_err);
        }
    };
    let def = &index.definitions[target_id];
    ensure!(
        !matches!(def.kind.as_str(), "file" | "route"),
        "cannot rename {} symbol `{}`",
        def.kind,
        def.qualified
    );

    let (raw_short, scope) = symbol_short_and_scope(&def.qualified);
    let def_is_rust = def.location.file.ends_with(".rs");
    let def_grammar = if def_is_rust {
        None
    } else {
        index
            .grammar(&def.location.file)
            .or_else(|| Grammar::for_file(&def.location.file))
    };
    let old_name = if def_grammar == Some(Grammar::Sql) {
        raw_short.rsplit_once('.').map_or(raw_short, |(_, s)| s)
    } else {
        raw_short
    };
    ensure!(
        !old_name.is_empty() && !old_name.starts_with(['"', '/']),
        "symbol `{}` has non-identifier name `{old_name}` and cannot be renamed",
        def.qualified
    );
    ensure!(
        new_name != old_name,
        "new symbol name `{new_name}` is identical to current name `{old_name}`"
    );
    validate_rename_identifier(new_name, def_is_rust, def_grammar)?;

    let owner_name = matches!(
        def.kind.as_str(),
        "method" | "associated constant" | "associated type"
    )
    .then(|| scope.and_then(|s| s.rsplit("::").next()))
    .flatten();
    let rust_assoc_kind = if def_is_rust && owner_name.is_some() {
        classify_rust_assoc_def(workspace, def, old_name)?
    } else {
        None
    };

    let rust_assoc_scope =
        if def_is_rust && let (Some(owner), Some(assoc_kind)) = (owner_name, rust_assoc_kind) {
            build_rust_assoc_scope(workspace, index, target_id, owner, old_name, assoc_kind)
        } else {
            None
        };
    let (rust_trait_impl_types, rust_trait_impl_files) = if def_is_rust
        && rust_assoc_kind == Some(RustAssocKind::Trait)
        && let Some(owner) = owner_name
    {
        collect_workspace_rust_trait_impl_types(
            workspace,
            index,
            &def.location.file,
            &def.qualified,
            owner,
            old_name,
            rust_assoc_scope.as_ref(),
        )
    } else {
        (BTreeSet::new(), BTreeSet::new())
    };

    let discovery = discover_rename_files(
        workspace,
        index,
        target_id,
        old_name,
        owner_name,
        rust_assoc_kind,
        &rust_trait_impl_types,
        &rust_trait_impl_files,
        include_files,
        root_given,
    )?;
    ensure!(
        !discovery.candidates.is_empty(),
        "no workspace files matched for renaming `{}`",
        def.qualified
    );

    check_rename_collisions(
        workspace,
        index,
        target_id,
        scope,
        new_name,
        &discovery.candidates,
        &discovery.importing_target,
        &discovery.polyglot_sources,
        discovery.go_package.as_deref(),
    )?;

    let has_competing_method = def_is_rust
        && def.kind == "method"
        && index
            .definitions
            .iter()
            .enumerate()
            .any(|(other_id, other)| {
                if other_id == target_id
                    || other.kind != "method"
                    || !other.location.file.ends_with(".rs")
                {
                    return false;
                }
                let (other_short, other_scope) = symbol_short_and_scope(&other.qualified);
                other_short == old_name && other_scope != scope
            });
    let rust_scope = def_is_rust
        .then(|| {
            build_rust_target_scope(
                index,
                target_id,
                old_name,
                discovery.rust_available_mods.clone(),
                discovery.rust_private_use_mods.clone(),
            )
        })
        .flatten();

    let mut ts_parser: Option<tree_sitter::Parser> = None;
    let mut ts_lang: Option<Grammar> = None;
    let is_polyglot_member = !def_is_rust && polyglot_class_member(index, def);
    let go_method = if def_grammar.map(Grammar::family) == Some(Grammar::Go) && def.kind == "method"
    {
        Some(go_method_facts(
            workspace,
            index,
            def,
            old_name,
            new_name,
            &mut ts_parser,
            &mut ts_lang,
        )?)
    } else {
        None
    };
    let js_member =
        if def_grammar.map(Grammar::family) == Some(Grammar::JavaScript) && is_polyglot_member {
            Some(js_member_facts(
                workspace,
                index,
                def,
                old_name,
                discovery.ts_config.as_ref(),
                &mut ts_parser,
                &mut ts_lang,
            )?)
        } else {
            None
        };
    let py_member =
        if def_grammar.map(Grammar::family) == Some(Grammar::Python) && is_polyglot_member {
            Some(py_member_facts(
                workspace,
                index,
                def,
                old_name,
                &mut ts_parser,
                &mut ts_lang,
            )?)
        } else {
            None
        };
    let mut files = Vec::new();
    let mut warnings = discovery.warnings;
    let mut saw_definition_file = false;

    for file in &discovery.candidates {
        let snap = Snapshot::open(workspace, file)
            .with_context(|| format!("failed to open {file} while planning rename"))?;
        let is_rust = file.ends_with(".rs");
        let grammar = if is_rust {
            None
        } else {
            index
                .grammar(file)
                .or_else(|| Grammar::detect(file, &snap.text))
        };
        if is_rust || grammar.is_some() {
            validate_rename_identifier(new_name, is_rust, grammar)?;
        } else if file == &def.location.file {
            bail!("AST-safe rename is not supported for {file}");
        } else {
            continue;
        }

        let raw_spans: Vec<(Range<usize>, Option<String>)> = if is_rust {
            find_rust_identifier_spans(
                index,
                file,
                &snap.text,
                old_name,
                new_name,
                &def.kind,
                owner_name,
                rust_assoc_kind,
                has_competing_method,
                rust_scope.as_ref(),
                rust_assoc_scope.as_ref(),
                &rust_trait_impl_types,
            )?
        } else if let Some(grammar) = grammar {
            let poly_ctx = PolyglotRenameCtx {
                file,
                def_file: &def.location.file,
                def_kind: &def.kind,
                def_qualified: &def.qualified,
                old_name,
                new_name,
                allowed_sources: &discovery.polyglot_sources,
                allow_bare: discovery.polyglot_bare_allowed.contains(file),
                go_import_path: discovery.go_import_path.as_deref(),
                go_package: discovery.go_package.as_deref(),
                ts_config: discovery.ts_config.as_ref(),
                index: Some(index),
                go_method: go_method.as_ref(),
                js_member: js_member.as_ref(),
                py_member: py_member.as_ref(),
            };
            find_treesitter_identifier_spans_with_warnings(
                &mut ts_parser,
                &mut ts_lang,
                grammar,
                &snap.text,
                &poly_ctx,
                &mut warnings,
            )?
        } else {
            Vec::new()
        };

        if raw_spans.is_empty() {
            continue;
        }
        if file == &def.location.file {
            saw_definition_file = true;
        }
        let replacements = raw_spans
            .into_iter()
            .map(|(bytes, custom)| make_rename_span(&snap, bytes, custom))
            .collect();
        files.push(FileRename {
            path: file.clone(),
            revision: snap.revision,
            replacements,
        });
    }

    ensure!(
        !files.is_empty(),
        "no AST identifier occurrences of `{old_name}` found to rename"
    );
    if discovery.candidates.contains(&def.location.file) {
        ensure!(
            saw_definition_file,
            "could not locate identifier `{old_name}` in definition file {}",
            def.location.file
        );
    }

    Ok(RenamePlan {
        qualified: def.qualified.clone(),
        old_name: old_name.to_owned(),
        new_name: new_name.to_owned(),
        kind: def.kind.clone(),
        definition_file: def.location.file.clone(),
        definition_line: def.declaration,
        files,
        warnings,
    })
}

/// Applies `plan` atomically across all planned workspace files.
///
/// Re-verifies every file's path-bound revision, validates all byte spans,
/// builds every modified file in memory, checks write permissions, and runs
/// `syntax_check` on every modified file BEFORE writing a single byte. If an
/// I/O error occurs mid-batch, any already-written files are rolled back to
/// their original contents.
pub fn apply_symbol_rename(workspace: &Workspace, plan: &RenamePlan) -> Result<RenameReport> {
    ensure!(!plan.files.is_empty(), "rename plan has no files to update");
    ensure!(!plan.old_name.is_empty(), "rename plan has empty old_name");
    ensure!(!plan.new_name.is_empty(), "rename plan has empty new_name");
    ensure!(
        !plan.new_name.contains('\0'),
        "replacement name must be valid text"
    );

    workspace.prepare_state()?;
    let _lock = lock_state(&workspace.state.join("edit.lock"))?;
    let max_file_bytes = workspace.settings()?.max_file_bytes;

    struct PreparedRename {
        path: String,
        abs_path: PathBuf,
        original: Vec<u8>,
        edited: String,
        new_revision: String,
        replacements: usize,
        lines: Vec<usize>,
    }

    let mut seen_paths = BTreeSet::new();
    let mut seen_abs_paths = BTreeSet::new();
    let mut prepared = Vec::with_capacity(plan.files.len());

    // Phase 1: verify every revision, span, permission, and syntax parse in memory.
    for file_rename in &plan.files {
        ensure!(
            seen_paths.insert(file_rename.path.as_str()),
            "duplicate file `{}` in rename plan",
            file_rename.path
        );
        ensure!(
            !file_rename.replacements.is_empty(),
            "file `{}` in rename plan has no replacements",
            file_rename.path
        );
        reject_reserved_rename_path(&file_rename.path)?;
        reject_rename_symlinks(workspace, &file_rename.path)?;

        let abs_path = workspace.source_path(&file_rename.path)?;
        ensure!(
            seen_abs_paths.insert(abs_path.clone()),
            "duplicate canonical target `{}` in rename plan",
            file_rename.path
        );
        let snap = Snapshot::open(workspace, &file_rename.path)
            .with_context(|| format!("failed to read {} for rename", file_rename.path))?;
        ensure!(
            snap.revision == file_rename.revision,
            "stale revision for {}: expected {}, found {}; rename aborted with 0 files modified",
            file_rename.path,
            file_rename.revision,
            snap.revision
        );

        let mut spans: Vec<(&Range<usize>, Option<&str>)> = file_rename
            .replacements
            .iter()
            .map(|r| (&r.bytes, r.replacement.as_deref()))
            .collect();
        spans.sort_by_key(|(range, _)| (range.start, range.end));
        let is_rust = file_rename.path.ends_with(".rs");
        for (idx, (span, custom)) in spans.iter().enumerate() {
            ensure!(
                span.start < span.end
                    && span.end <= snap.text.len()
                    && snap.text.is_char_boundary(span.start)
                    && snap.text.is_char_boundary(span.end),
                "invalid rename span {:?} in {}; rename aborted with 0 files modified",
                span,
                file_rename.path
            );
            if idx > 0 {
                ensure!(
                    spans[idx - 1].0.end <= span.start,
                    "overlapping rename spans in {}; rename aborted with 0 files modified",
                    file_rename.path
                );
            }
            let current = &snap.text[(*span).clone()];
            let matches_old = current == plan.old_name
                || (is_rust && current.strip_prefix("r#") == Some(plan.old_name.as_str()))
                || (is_rust
                    && custom.is_some()
                    && is_rust_shorthand_field_pat(current, &plan.old_name));
            ensure!(
                matches_old,
                "span {:?} in {} holds `{current}` instead of `{}`; rename aborted with 0 files modified",
                span,
                file_rename.path,
                plan.old_name
            );
        }

        let mut edited = String::with_capacity(snap.text.len());
        let mut offset = 0usize;
        let mut shift = 0isize;
        let mut changes = Vec::with_capacity(spans.len());
        let mut lines = Vec::with_capacity(spans.len());
        for (span, custom) in &spans {
            lines.push(snap.line(span.start));
            edited.push_str(&snap.text[offset..span.start]);
            let after_start = span.start.saturating_add_signed(shift);
            let replacement = custom.unwrap_or(plan.new_name.as_str());
            ensure!(
                !replacement.contains('\0'),
                "replacement name must be valid text"
            );
            edited.push_str(replacement);
            shift += replacement.len() as isize - span.len() as isize;
            changes.push(Change {
                before: (*span).clone(),
                after: after_start..after_start + replacement.len(),
            });
            offset = span.end;
        }
        edited.push_str(&snap.text[offset..]);
        lines.dedup();

        ensure!(
            edited.len() as u64 <= max_file_bytes,
            "renamed {} exceeds max_file_bytes; rename aborted with 0 files modified",
            file_rename.path
        );

        // Verify write permission up front before mutating any file.
        justless_core::text::open_regular_write_nofollow(&abs_path).with_context(|| {
            format!(
                "{} is not writable; rename aborted with 0 files modified",
                file_rename.path
            )
        })?;

        if edited != snap.text {
            let verdict = syntax_check::judge(
                &workspace.root,
                &file_rename.path,
                Some(&snap.text),
                &edited,
                &changes,
                true,
            );
            if matches!(
                verdict,
                Some(Verdict::Introduced {
                    parsed_before: true,
                    ..
                })
            ) {
                bail!(
                    "{}",
                    format_rejection(
                        workspace,
                        &file_rename.path,
                        &edited,
                        &changes,
                        verdict.as_ref(),
                        true,
                    )
                );
            }
        }

        let new_revision = revision_for(&file_rename.path, edited.as_bytes());
        prepared.push(PreparedRename {
            path: file_rename.path.clone(),
            abs_path,
            original: snap.text.into_bytes(),
            edited,
            new_revision,
            replacements: spans.len(),
            lines,
        });
    }

    // Phase 2: write all files, rolling back any already-written file on I/O error.
    let mut written: Vec<usize> = Vec::with_capacity(prepared.len());
    for (idx, item) in prepared.iter().enumerate() {
        if item.edited.as_bytes() == item.original.as_slice() {
            continue;
        }
        if let Err(err) = write_rename_bytes(&item.abs_path, item.edited.as_bytes()) {
            let mut rollback_errors = Vec::new();
            for &prev in written.iter().rev() {
                let prev_item = &prepared[prev];
                if let Err(rb_err) = write_rename_bytes(&prev_item.abs_path, &prev_item.original) {
                    rollback_errors.push(format!("{}: {rb_err}", prev_item.path));
                }
            }
            if rollback_errors.is_empty() {
                return Err(err).with_context(|| {
                    format!(
                        "failed writing {}; rolled back {} previously written file(s)",
                        item.path,
                        written.len()
                    )
                });
            }
            return Err(err).with_context(|| {
                format!(
                    "failed writing {}; rollback errors: {}",
                    item.path,
                    rollback_errors.join(", ")
                )
            });
        }
        written.push(idx);
    }

    let mut total_replacements = 0;
    let files = prepared
        .into_iter()
        .map(|item| {
            total_replacements += item.replacements;
            RenamedFile {
                path: item.path,
                revision: item.new_revision,
                replacements: item.replacements,
                lines: item.lines,
            }
        })
        .collect();

    Ok(RenameReport {
        qualified: plan.qualified.clone(),
        old_name: plan.old_name.clone(),
        new_name: plan.new_name.clone(),
        files,
        total_replacements,
    })
}

/// Reconstructs the post-rename preview of a single line from its `before`
/// snippet and planned spans on that line. Returns `None` if a span lies
/// outside the clipped snippet window.
fn preview_line_after(plan: &RenamePlan, before: &str, spans: &[&RenameSpan]) -> Option<String> {
    let mut ordered: Vec<&RenameSpan> = spans.to_vec();
    ordered.sort_by(|a, b| b.column.cmp(&a.column));
    let mut after = before.to_owned();
    for span in ordered {
        let char_idx = span.column.checked_sub(1)?;
        let (start_byte, _) = before.char_indices().nth(char_idx)?;
        let span_len = span.bytes.len();
        let end_byte = start_byte.checked_add(span_len)?;
        if end_byte > after.len() || !after.is_char_boundary(end_byte) {
            return None;
        }
        let slice = &after[start_byte..end_byte];
        let valid_slice = slice == plan.old_name
            || slice.strip_prefix("r#") == Some(plan.old_name.as_str())
            || (span.replacement.is_some() && is_rust_shorthand_field_pat(slice, &plan.old_name));
        if !valid_slice {
            return None;
        }
        let replacement = span.replacement.as_deref().unwrap_or(&plan.new_name);
        after.replace_range(start_byte..end_byte, replacement);
    }
    Some(clipped(&after, 120))
}

/// Renders a compact, high-signal preview of `plan` with per-file revisions,
/// occurrence counts, `L<line>` before → after previews, and any manual-review
/// warnings.
pub fn render_rename_plan(plan: &RenamePlan, dry_run: bool) -> String {
    let total = plan.total_replacements();
    let tag = if dry_run { "rename dry-run" } else { "rename" };
    let file_word = if plan.files.len() == 1 {
        "file"
    } else {
        "files"
    };
    let occ_word = if total == 1 {
        "occurrence"
    } else {
        "occurrences"
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[{tag}] {} -> {} ({} · {} {file_word}, {total} {occ_word})",
        plan.qualified,
        plan.new_name,
        plan.kind,
        plan.files.len()
    );
    for file in &plan.files {
        let count = file.replacements.len();
        let word = if count == 1 {
            "occurrence"
        } else {
            "occurrences"
        };
        let _ = writeln!(
            out,
            "{} · rev {} · {count} {word}",
            file.path, file.revision
        );
        let mut by_line: BTreeMap<usize, Vec<&RenameSpan>> = BTreeMap::new();
        for span in &file.replacements {
            by_line.entry(span.line).or_default().push(span);
        }
        for (line, spans) in by_line {
            let before = spans[0].snippet.as_str();
            let count = spans.len();
            let prefix = if count > 1 {
                format!("  L{line} (×{count}): ")
            } else {
                format!("  L{line}: ")
            };
            if let Some(after) = preview_line_after(plan, before, &spans)
                && after != before
            {
                let _ = writeln!(out, "{prefix}{before} → {after}");
            } else {
                let target = spans[0].replacement.as_deref().unwrap_or(&plan.new_name);
                let _ = writeln!(out, "{prefix}{before} ({} → {target})", plan.old_name);
            }
        }
    }
    if !plan.warnings.is_empty() {
        let _ = writeln!(out, "needs_manual_review ({}):", plan.warnings.len());
        for warning in &plan.warnings {
            let _ = writeln!(out, "  {warning}");
        }
    }
    out
}

/// Formats a [`RenamePlan`] as structured JSON including exact file paths,
/// line/column offsets, before/after line previews, and `needs_manual_review`
/// warnings.
pub fn rename_plan_json(plan: &RenamePlan, dry_run: bool) -> serde_json::Value {
    let files: Vec<serde_json::Value> = plan
        .files
        .iter()
        .map(|file| {
            let mut lines: Vec<usize> = file.replacements.iter().map(|span| span.line).collect();
            lines.sort_unstable();
            lines.dedup();
            let occurrences: Vec<serde_json::Value> = file
                .replacements
                .iter()
                .map(|span| {
                    let after = preview_line_after(plan, &span.snippet, &[span])
                        .unwrap_or_else(|| span.snippet.clone());
                    let new_text = span
                        .replacement
                        .as_deref()
                        .unwrap_or(plan.new_name.as_str());
                    serde_json::json!({
                        "line": span.line,
                        "column": span.column,
                        "start": span.bytes.start,
                        "end": span.bytes.end,
                        "old": plan.old_name,
                        "new": new_text,
                        "before": span.snippet,
                        "after": after,
                    })
                })
                .collect();
            serde_json::json!({
                "path": file.path,
                "revision": file.revision,
                "replacements": file.replacements.len(),
                "lines": lines,
                "occurrences": occurrences,
            })
        })
        .collect();
    serde_json::json!({
        "dry_run": dry_run,
        "symbol": plan.qualified,
        "kind": plan.kind,
        "definition_file": plan.definition_file,
        "definition_line": plan.definition_line,
        "old_name": plan.old_name,
        "new_name": plan.new_name,
        "files": files,
        "total_replacements": plan.total_replacements(),
        "needs_manual_review": plan.warnings,
    })
}

pub fn write_rename_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut target = justless_core::text::open_regular_write_nofollow(path)
        .with_context(|| format!("{} is not writable", path.display()))?;
    let replacement = path
        .parent()
        .and_then(|dir| NamedTempFile::new_in(dir).ok())
        .filter(|temp| replaceable(path, temp));
    match replacement {
        Some(mut temp) => {
            temp.write_all(bytes)?;
            temp.as_file()
                .set_permissions(target.metadata()?.permissions())?;
            if temp.persist(path).is_err() {
                write_in_place(&mut target, bytes)?;
            }
        }
        None => {
            write_in_place(&mut target, bytes)?;
        }
    }
    Ok(())
}

/// Whether `text` is a Rust struct-pattern shorthand binding for `old_name`,
/// optionally preceded by `ref` and/or `mut` (e.g. `bar`, `mut bar`, `ref bar`,
/// `ref mut bar`, or `r#type`).
fn is_rust_shorthand_field_pat(text: &str, old_name: &str) -> bool {
    let mut parts = text.split_whitespace();
    let Some(mut cur) = parts.next() else {
        return false;
    };
    if cur == "ref" {
        let Some(next) = parts.next() else {
            return false;
        };
        cur = next;
    }
    if cur == "mut" {
        let Some(next) = parts.next() else {
            return false;
        };
        cur = next;
    }
    parts.next().is_none() && (cur == old_name || cur.strip_prefix("r#") == Some(old_name))
}

fn symbol_short_and_scope(qualified: &str) -> (&str, Option<&str>) {
    match qualified.rsplit_once("::") {
        Some((scope, short)) => (short, Some(scope)),
        None => (qualified, None),
    }
}

fn validate_rename_identifier(name: &str, is_rust: bool, grammar: Option<Grammar>) -> Result<()> {
    ensure!(!name.is_empty(), "new symbol name must not be empty");
    let allow_dollar = matches!(
        grammar.map(Grammar::family),
        Some(Grammar::JavaScript | Grammar::Java)
    );
    let mut chars = name.chars();
    let first = chars.next().expect("non-empty name");
    let valid_start = first == '_' || first.is_alphabetic() || (allow_dollar && first == '$');
    ensure!(
        valid_start && chars.all(|c| c == '_' || c.is_alphanumeric() || (allow_dollar && c == '$')),
        "invalid symbol name `{name}`: must be a valid identifier without spaces or punctuation"
    );
    if is_language_keyword(name, is_rust, grammar) {
        let lang = if is_rust {
            "Rust"
        } else {
            grammar.map_or("target language", Grammar::name)
        };
        bail!("invalid symbol name `{name}`: reserved keyword in {lang}");
    }
    Ok(())
}

fn is_language_keyword(name: &str, is_rust: bool, grammar: Option<Grammar>) -> bool {
    const RUST: &str = "_ as async await break const continue crate dyn else enum extern false fn \
        for gen if impl in let loop match mod move mut pub ref return self Self static struct \
        super trait true type unsafe use where while abstract become box do final macro override \
        priv try typeof unsized virtual yield";
    const JS_TS: &str = "async await break case catch class const continue debugger default delete \
        do else enum export extends false finally for function if import in instanceof let new \
        null return super switch this throw true try typeof var void while with yield implements \
        interface package private protected public static type";
    const PYTHON: &str = "False None True and as assert async await break class continue def del \
        elif else except finally for from global if import in is lambda nonlocal not or pass raise \
        return try while with yield";
    const GO: &str = "break case chan const continue default defer else fallthrough for func go \
        goto if import interface map package range return select struct switch type var";
    const JVM: &str = "abstract assert boolean break byte case catch char class const continue \
        default do double else enum extends false final finally float for fun goto if implements \
        import in instanceof int interface long native new null object package private protected \
        public return short static strictfp super switch synchronized this throw throws transient \
        true try val var void volatile when while";
    const C_FAMILY: &str = "auto break case char class const continue default delete do double \
        else enum extern false float for goto if inline int long namespace new nullptr register \
        return short signed sizeof static struct switch template this throw true try typedef union \
        unsigned virtual void volatile while";
    const CSHARP: &str = "abstract as base bool break byte case catch char checked class const \
        continue decimal default delegate do double else enum event explicit extern false finally \
        fixed float for foreach goto if implicit in int interface internal is lock long namespace \
        new null object operator out override params private protected public readonly ref return \
        sbyte sealed short sizeof stackalloc static string struct switch this throw true try \
        typeof uint ulong unchecked unsafe ushort using virtual void volatile while";
    const RUBY: &str = "BEGIN END alias and begin break case class def do else elsif end ensure \
        false for if in module next nil not or redo rescue retry return self super then true undef \
        unless until when while yield";
    const PHP: &str = "abstract and array as break callable case catch class clone const continue \
        declare default do echo else elseif empty enddeclare endfor endforeach endif endswitch \
        endwhile eval exit extends final finally fn for foreach function global goto if implements \
        include instanceof interface isset list match namespace new or print private protected \
        public readonly require return static switch throw trait try unset use var while xor yield";
    const DART: &str = "abstract as assert async await base break case catch class const continue \
        covariant default deferred do dynamic else enum export extends extension external factory \
        false final finally for get hide if implements import in interface is late library mixin \
        new null on operator part required rethrow return sealed set show static super switch sync \
        this throw true try typedef var void while with yield";
    const SWIFT: &str = "_ Self actor any as associatedtype async await break case catch class \
        continue default defer deinit do else enum extension fallthrough false fileprivate final \
        for func guard if import in init inout internal is lazy let mutating nil nonmutating open \
        operator override precedencegroup private protocol public repeat rethrows return self some \
        static struct subscript super switch throw throws true try typealias unowned var weak \
        where while";
    const ELIXIR: &str = "after and catch cond def defdelegate defexception defguard defguardp \
        defimpl defmacro defmacrop defmodule defoverridable defp defprotocol defstruct do else end \
        false fn for if in nil not or quote raise receive require rescue true try unless unquote \
        use when with";
    const LUA: &str = "and break do else elseif end false for function goto if in local nil not or \
        repeat return then true until while";
    const ZIG: &str = "_ addrspace align allowzero and anyframe anytype asm async await break \
        callconv catch comptime const continue defer else enum errdefer error export extern false \
        fn for if inline linksection noalias noinline nosuspend null opaque or orelse packed pub \
        resume return struct suspend switch test threadlocal true try undefined union unreachable \
        usingnamespace var volatile while";
    const SQL: &str = "all alter and as asc begin between by case cast check commit constraint \
        create cross database declare default delete desc distinct drop else end except exists \
        false for foreign from full function grant group having if ilike in index inner insert \
        intersect into is join key left like limit loop not null offset on or order outer primary \
        procedure recursive references returning returns revoke right rollback schema select set \
        table then transaction trigger true truncate union unique update using values view when \
        where while with";
    const FALLBACK: &str = "if else for while return fn def func class struct enum true false null \
        nil let var const import pub end do in";
    if !is_rust && grammar.map(Grammar::family) == Some(Grammar::Sql) {
        return SQL
            .split_ascii_whitespace()
            .any(|kw| kw.eq_ignore_ascii_case(name));
    }
    let list = if is_rust {
        RUST
    } else {
        match grammar.map(Grammar::family) {
            Some(Grammar::JavaScript) => JS_TS,
            Some(Grammar::Python) => PYTHON,
            Some(Grammar::Go) => GO,
            Some(Grammar::Java) => JVM,
            Some(Grammar::C) => C_FAMILY,
            Some(Grammar::CSharp) => CSHARP,
            Some(Grammar::Ruby) => RUBY,
            Some(Grammar::Php) => PHP,
            Some(Grammar::Dart) => DART,
            Some(Grammar::Swift) => SWIFT,
            Some(Grammar::Elixir) => ELIXIR,
            Some(Grammar::Lua) => LUA,
            Some(Grammar::Zig) => ZIG,
            _ => FALLBACK,
        }
    };
    list.split_ascii_whitespace().any(|kw| kw == name)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RenameFilter {
    WholeWorkspace,
    Path(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenameLang {
    Rust,
    Polyglot(Grammar),
}

fn rename_lang_for_file(index: &Index, workspace: &Workspace, file: &str) -> Option<RenameLang> {
    if file.ends_with(".rs") {
        Some(RenameLang::Rust)
    } else {
        index
            .grammar(file)
            .or_else(|| Grammar::for_file(file))
            .or_else(|| {
                Snapshot::open(workspace, file)
                    .ok()
                    .and_then(|snap| Grammar::detect(file, &snap.text))
            })
            .map(|g| RenameLang::Polyglot(g.family()))
    }
}

fn reject_reserved_rename_path(rel: &str) -> Result<()> {
    if let Some(part) = rel
        .split(['/', '\\'])
        .find(|part| part.eq_ignore_ascii_case(".git") || part.eq_ignore_ascii_case(".justless"))
    {
        bail!("{rel} is inside {part}/, which justless rename never modifies");
    }
    Ok(())
}

fn reject_rename_symlinks(workspace: &Workspace, rel: &str) -> Result<()> {
    let mut cur = workspace.root.clone();
    for part in Path::new(rel).components() {
        let Component::Normal(name) = part else {
            continue;
        };
        cur.push(name);
        if fs::symlink_metadata(&cur).is_ok_and(|meta| meta.file_type().is_symlink()) {
            bail!(
                "{rel}: {} is a symlink; justless rename only operates on real workspace files",
                cur.strip_prefix(&workspace.root).unwrap_or(&cur).display()
            );
        }
    }
    Ok(())
}

fn normalize_rename_filter(
    workspace: &Workspace,
    raw: &str,
    root_given: bool,
) -> Result<RenameFilter> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "include_files entry must not be empty");
    let slashed_raw = trimmed.replace('\\', "/");
    if matches!(slashed_raw.as_str(), "." | "./") {
        if root_given || workspace.cwd == workspace.root {
            return Ok(RenameFilter::WholeWorkspace);
        }
        if let Ok(rel) = workspace.cwd.strip_prefix(&workspace.root) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            let clean = rel.trim_matches('/');
            if clean.is_empty() {
                return Ok(RenameFilter::WholeWorkspace);
            }
            return Ok(RenameFilter::Path(clean.to_owned()));
        }
        return Ok(RenameFilter::WholeWorkspace);
    }
    let joined = workspace.cwd.join(Path::new(trimmed));
    let mut resolved = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    reject_workspace_symlinks(&workspace.root, &joined, &resolved, trimmed)?;
    if let Ok(canon) = resolved.canonicalize()
        && canon == workspace.root
    {
        return Ok(RenameFilter::WholeWorkspace);
    }
    let rel = workspace_file(workspace, trimmed, root_given)?;
    let slashed = rel.replace('\\', "/");
    let clean = slashed
        .strip_prefix("./")
        .unwrap_or(&slashed)
        .trim_end_matches('/');
    if clean.is_empty() || clean == "." {
        return Ok(RenameFilter::WholeWorkspace);
    }
    reject_reserved_rename_path(clean)?;
    reject_rename_symlinks(workspace, clean)?;
    Ok(RenameFilter::Path(clean.to_owned()))
}

fn normalize_rel_path(path: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

fn strip_string_quotes(raw: &str) -> &str {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\''))
            || (s.starts_with('`') && s.ends_with('`')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn go_package_name(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = usize::from(text.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
    while i < bytes.len() {
        let rest = &text[i..];
        if let Some(ch) = rest.chars().next()
            && ch.is_whitespace()
        {
            i += ch.len_utf8();
            continue;
        }
        if rest.starts_with("//") {
            i += rest.find('\n')? + 1;
            continue;
        }
        if let Some(after_block) = rest.strip_prefix("/*") {
            i += after_block.find("*/")? + 4;
            continue;
        }
        let after_kw = rest.strip_prefix("package")?;
        let next = after_kw.chars().next()?;
        if !next.is_whitespace() {
            return None;
        }
        let name_start = after_kw.trim_start();
        let name: String = name_start
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        return (!name.is_empty()).then_some(name);
    }
    None
}

pub fn go_module_import_path(workspace: &Workspace, def_file: &str) -> Option<String> {
    let def_norm = def_file.replace('\\', "/");
    let def_dir = Path::new(&def_norm)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    for anc in def_dir.ancestors() {
        let go_mod_rel = if anc.as_os_str().is_empty() {
            PathBuf::from("go.mod")
        } else {
            anc.join("go.mod")
        };
        let Ok(contents) =
            justless_core::text::read_regular_to_string(&workspace.root.join(&go_mod_rel))
        else {
            continue;
        };
        for line in contents.lines() {
            let trimmed = line.trim().trim_start_matches('\u{feff}');
            let Some(rest) = trimmed.strip_prefix("module") else {
                continue;
            };
            if !rest.chars().next().is_some_and(char::is_whitespace) {
                continue;
            }
            let without_comment = rest.split("//").next().unwrap_or(rest).trim();
            let module_path = strip_string_quotes(without_comment).trim_end_matches('/');
            if module_path.is_empty() {
                continue;
            }
            let rel_dir = def_dir
                .strip_prefix(anc)
                .ok()
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .replace('\\', "/");
            let rel_dir = rel_dir.trim_matches('/');
            return Some(if rel_dir.is_empty() {
                module_path.to_owned()
            } else {
                format!("{module_path}/{rel_dir}")
            });
        }
    }
    None
}

#[derive(Default)]
pub struct JsTsConfig {
    base_url: Option<String>,
    /// `(prefix, optional_suffix_after_wildcard, targets)`
    paths: Vec<(String, Option<String>, Vec<String>)>,
}

const JS_TS_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "d.ts", "js", "jsx", "mts", "d.mts", "cts", "d.cts", "mjs", "cjs",
];

/// Splits a JS/TS module specifier into its path part and optional
/// `?query`/`#hash` suffix, preserving a leading `#` (Node subpath imports).
fn split_js_spec_suffix(spec: &str) -> (&str, &str) {
    let q = spec.find('?');
    let h = spec.find('#').filter(|&at| at > 0);
    match (q, h) {
        (Some(a), Some(b)) => spec.split_at(a.min(b)),
        (Some(at), None) | (None, Some(at)) => spec.split_at(at),
        (None, None) => (spec, ""),
    }
}

/// Splits a JS/TS path into `(stem, extension)`, handling compound declaration
/// extensions (`d.ts`, `d.mts`, `d.cts`) as well as single extensions.
fn split_js_ts_extension(path: &str) -> Option<(&str, &str)> {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    for compound in ["d.ts", "d.mts", "d.cts"] {
        if let Some(stem) = file_name.strip_suffix(compound)
            && let Some(stem) = stem.strip_suffix('.')
            && !stem.is_empty()
        {
            return Some((&path[..path.len() - compound.len() - 1], compound));
        }
    }
    let (stem, ext) = file_name.rsplit_once('.')?;
    if !stem.is_empty() && JS_TS_EXTENSIONS.contains(&ext) {
        Some((&path[..path.len() - ext.len() - 1], ext))
    } else {
        None
    }
}

fn js_module_stem(path: &str) -> String {
    let (path_only, _) = split_js_spec_suffix(path);
    let norm = path_only.replace('\\', "/");
    let no_ext = match split_js_ts_extension(&norm) {
        Some((stem, _)) => stem.to_owned(),
        None => norm,
    };
    no_ext
        .strip_suffix("/index")
        .unwrap_or(&no_ext)
        .trim_start_matches("./")
        .to_owned()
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

pub fn load_js_ts_config(workspace: &Workspace) -> Option<JsTsConfig> {
    let text = ["tsconfig.json", "jsconfig.json"]
        .into_iter()
        .find_map(|name| {
            justless_core::text::read_regular_to_string(&workspace.root.join(name)).ok()
        })?;
    let val: serde_json::Value = serde_json::from_str(&strip_jsonc(&text)).ok()?;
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
    (base_url.is_some() || !paths.is_empty()).then_some(JsTsConfig { base_url, paths })
}

/// A single deterministic `tsconfig.json` / `jsconfig.json` path mapping rule
/// that matched a module specifier and can reverse-map a destination path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsAliasRule {
    /// A single-target wildcard `paths` rule:
    /// `pat_prefix*pat_suffix -> target_prefix*target_suffix`.
    PathWildcard {
        pat_prefix: String,
        pat_suffix: String,
        target_prefix: String,
        target_suffix: String,
    },
    /// A `baseUrl`-relative lookup (`base_prefix` is `""` for `"."` or `"dir/"`).
    BaseUrl { base_prefix: String },
}

impl JsAliasRule {
    /// Reverse-maps `spelled_target` (a workspace-relative path spelled in the
    /// original import's extension/directory style) back into an alias specifier
    /// under this same rule, or `None` when this rule cannot cleanly express it.
    pub fn express(&self, spelled_target: &str) -> Option<String> {
        match self {
            Self::PathWildcard {
                pat_prefix,
                pat_suffix,
                target_prefix,
                target_suffix,
            } => {
                let rest = spelled_target.strip_prefix(target_prefix.as_str())?;
                let mid = rest.strip_suffix(target_suffix.as_str())?;
                if mid.is_empty() || mid.starts_with('/') {
                    return None;
                }
                Some(format!("{pat_prefix}{mid}{pat_suffix}"))
            }
            Self::BaseUrl { base_prefix } => {
                let rel = spelled_target.strip_prefix(base_prefix.as_str())?;
                if rel.is_empty()
                    || rel.starts_with('@')
                    || rel.starts_with('.')
                    || !rel.contains('/')
                {
                    return None;
                }
                Some(rel.to_owned())
            }
        }
    }
}

/// Outcome of resolving a non-relative JS/TS specifier through [`JsTsConfig`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsAliasResolution<T> {
    /// Matched a single unambiguous wildcard `paths` rule or `baseUrl` and
    /// resolved to `value`.
    Unique { rule: JsAliasRule, value: T },
    /// Matched an exact (non-wildcard) alias, a multi-target alias, or multiple
    /// equally specific rules; must not be rewritten automatically.
    AmbiguousOrFixed,
    /// Matched no configured `paths` or `baseUrl` rule.
    NoMatch,
}

fn normalize_alias_prefix(base: &str, target_prefix: &str) -> Option<String> {
    let clean = target_prefix.replace('\\', "/");
    let trailing_slash =
        clean.is_empty() || clean == "." || clean.ends_with('/') || clean.ends_with("/.");
    let joined = if base.is_empty() {
        PathBuf::from(&clean)
    } else if clean.is_empty() {
        PathBuf::from(base)
    } else {
        Path::new(base).join(&clean)
    };
    let mut parts: Vec<String> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_str()?.to_owned()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        Some(String::new())
    } else if trailing_slash {
        Some(format!("{}/", parts.join("/")))
    } else {
        Some(parts.join("/"))
    }
}

impl JsTsConfig {
    /// Resolves a non-relative module specifier `spec` (without `?query`/`#hash`
    /// suffix) using the configured `paths` and `baseUrl`, calling `resolve` on
    /// the expanded workspace-relative path. Returns `Unique` only when a single
    /// unambiguous, single-target wildcard `paths` pattern or `baseUrl` rule
    /// matches and resolves.
    pub fn resolve_alias_with<T>(
        &self,
        spec: &str,
        mut resolve: impl FnMut(&str) -> Option<T>,
    ) -> JsAliasResolution<T> {
        struct WildcardMatch<'a> {
            specificity: (usize, usize),
            pfx: &'a str,
            sfx: &'a str,
            mid: &'a str,
            targets: &'a [String],
        }
        let base = self.base_url.as_deref().unwrap_or("");
        let mut wildcard_matches: Vec<WildcardMatch<'_>> = Vec::new();
        let mut exact_matched = false;
        for (pfx, sfx_opt, targets) in &self.paths {
            match sfx_opt {
                None => {
                    if spec == pfx {
                        exact_matched = true;
                    }
                }
                Some(sfx) => {
                    if spec.len() >= pfx.len() + sfx.len()
                        && spec.starts_with(pfx.as_str())
                        && spec.ends_with(sfx.as_str())
                    {
                        let mid = &spec[pfx.len()..spec.len() - sfx.len()];
                        wildcard_matches.push(WildcardMatch {
                            specificity: (pfx.len(), sfx.len()),
                            pfx: pfx.as_str(),
                            sfx: sfx.as_str(),
                            mid,
                            targets: targets.as_slice(),
                        });
                    }
                }
            }
        }
        if exact_matched {
            return JsAliasResolution::AmbiguousOrFixed;
        }
        if !wildcard_matches.is_empty() {
            let best_spec = wildcard_matches
                .iter()
                .map(|m| m.specificity)
                .max()
                .unwrap_or((0, 0));
            let best: Vec<_> = wildcard_matches
                .into_iter()
                .filter(|m| m.specificity == best_spec)
                .collect();
            if best.len() != 1 {
                return JsAliasResolution::AmbiguousOrFixed;
            }
            let WildcardMatch {
                pfx,
                sfx,
                mid,
                targets,
                ..
            } = best[0];
            if sfx.contains('*') || targets.len() != 1 {
                return JsAliasResolution::AmbiguousOrFixed;
            }
            let target = &targets[0];
            let Some((t_pre, t_suf)) = target.split_once('*') else {
                return JsAliasResolution::AmbiguousOrFixed;
            };
            if t_suf.contains('*') {
                return JsAliasResolution::AmbiguousOrFixed;
            }
            // Reject path-traversal segments inside the wildcard capture.
            if mid.starts_with('/') || mid.split('/').any(|seg| seg == "..") {
                return JsAliasResolution::AmbiguousOrFixed;
            }
            let Some(target_prefix) = normalize_alias_prefix(base, t_pre) else {
                return JsAliasResolution::AmbiguousOrFixed;
            };
            let target_suffix = t_suf.replace('\\', "/");
            let expanded = format!("{target_prefix}{mid}{target_suffix}");
            return match resolve(&expanded) {
                Some(value) => JsAliasResolution::Unique {
                    rule: JsAliasRule::PathWildcard {
                        pat_prefix: pfx.to_owned(),
                        pat_suffix: sfx.to_owned(),
                        target_prefix,
                        target_suffix,
                    },
                    value,
                },
                None => JsAliasResolution::NoMatch,
            };
        }
        if let Some(base_dir) = &self.base_url
            && !spec.starts_with('@')
            && !spec.starts_with('.')
            && spec.contains('/')
            && !spec.split('/').any(|seg| seg == "..")
        {
            let base_prefix = if base_dir.is_empty() {
                String::new()
            } else {
                format!("{base_dir}/")
            };
            let expanded = format!("{base_prefix}{spec}");
            if let Some(value) = resolve(&expanded) {
                return JsAliasResolution::Unique {
                    rule: JsAliasRule::BaseUrl { base_prefix },
                    value,
                };
            }
        }
        JsAliasResolution::NoMatch
    }

    fn matches_def_stem(&self, spec: &str, def_stem: &str) -> bool {
        let (spec, _) = split_js_spec_suffix(spec);
        let base = self.base_url.as_deref().unwrap_or("");
        let matches_target = |candidate: &str| -> bool {
            let joined = if base.is_empty() {
                PathBuf::from(candidate)
            } else {
                Path::new(base).join(candidate)
            };
            normalize_rel_path(&joined).is_some_and(|norm| js_module_stem(&norm) == def_stem)
        };
        for (pfx, sfx_opt, targets) in &self.paths {
            let matched_mid = match sfx_opt {
                Some(sfx)
                    if spec.len() >= pfx.len() + sfx.len()
                        && spec.starts_with(pfx.as_str())
                        && spec.ends_with(sfx.as_str()) =>
                {
                    Some(&spec[pfx.len()..spec.len() - sfx.len()])
                }
                None if spec == pfx => Some(""),
                _ => None,
            };
            if let Some(mid) = matched_mid {
                for target in targets {
                    let expanded = if sfx_opt.is_some() {
                        target.replacen('*', mid, 1)
                    } else {
                        target.clone()
                    };
                    if matches_target(&expanded) {
                        return true;
                    }
                }
            }
        }
        if let Some(base_dir) = &self.base_url
            && !spec.starts_with('@')
            && !spec.starts_with('.')
            && (spec.contains('/') || !base_dir.is_empty())
        {
            return matches_target(spec);
        }
        false
    }

    /// Whether the static prefix of a dynamic template-literal import (before
    /// `${...}`) could expand through a configured `paths` alias or `baseUrl`
    /// into a path reaching `target`.
    pub fn alias_prefix_could_match(&self, prefix: &str, target: &str) -> bool {
        if prefix.is_empty() || prefix.starts_with('.') {
            return false;
        }
        let base = self.base_url.as_deref().unwrap_or("");
        for (pfx, sfx_opt, targets) in &self.paths {
            let Some(_) = sfx_opt else { continue };
            let rest_opt = if let Some(rest) = prefix.strip_prefix(pfx.as_str()) {
                Some(rest)
            } else if pfx.starts_with(prefix) {
                Some("")
            } else {
                None
            };
            let Some(rest) = rest_opt else { continue };
            for t in targets {
                let Some((t_pre, _)) = t.split_once('*') else {
                    continue;
                };
                let Some(norm_pre) = normalize_alias_prefix(base, t_pre) else {
                    continue;
                };
                let expected = format!("{norm_pre}{rest}");
                if target.starts_with(&expected) {
                    return true;
                }
            }
        }
        if let Some(base_dir) = &self.base_url
            && !prefix.starts_with('@')
            && (prefix.contains('/') || !base_dir.is_empty())
        {
            let expanded = if base_dir.is_empty() {
                prefix.to_owned()
            } else {
                format!("{base_dir}/{prefix}")
            };
            if target.starts_with(&expanded) {
                return true;
            }
        }
        false
    }
}

#[derive(Clone, Copy, Default)]
struct PolyglotImportEnv<'a> {
    go_import_path: Option<&'a str>,
    ts_config: Option<&'a JsTsConfig>,
    index: Option<&'a Index>,
}

/// Whether `spec`, a non-relative JavaScript or TypeScript module specifier in
/// `importer`, names `file` through a `tsconfig.json` or `jsconfig.json` path
/// alias or `baseUrl`, or an `@/`, `~/` or `#/` alias. `justless move` lists
/// such imports for review instead of rewriting them.
pub fn js_alias_matches(
    importer: &str,
    spec: &str,
    file: &str,
    config: Option<&JsTsConfig>,
) -> bool {
    let env = PolyglotImportEnv {
        ts_config: config,
        ..PolyglotImportEnv::default()
    };
    import_spec_matches_def_file(importer, Grammar::JavaScript, spec, file, env)
}

fn import_spec_matches_def_file(
    file: &str,
    family: Grammar,
    raw_spec: &str,
    def_file: &str,
    env: PolyglotImportEnv<'_>,
) -> bool {
    let spec = strip_string_quotes(raw_spec);
    if spec.is_empty() {
        return false;
    }
    let def_norm = def_file.replace('\\', "/");
    let file_norm = file.replace('\\', "/");
    match family {
        Grammar::JavaScript => {
            let (spec, _) = split_js_spec_suffix(spec);
            if spec.is_empty() {
                return false;
            }
            if spec.starts_with('.') {
                let directory_only = spec.len() > 1 && spec.ends_with('/');
                let parent = Path::new(&file_norm)
                    .parent()
                    .unwrap_or_else(|| Path::new(""));
                let Some(joined) = normalize_rel_path(&parent.join(spec)) else {
                    return false;
                };
                if !directory_only && !joined.is_empty() {
                    if joined == def_norm {
                        return true;
                    }
                    if let Some((stem, ext)) = split_js_ts_extension(&joined) {
                        if env.index.is_some_and(|idx| idx.files.contains_key(&joined)) {
                            return false;
                        }
                        let substitutes: &[&str] = match ext {
                            "js" => &["ts", "tsx", "d.ts"],
                            "jsx" => &["tsx"],
                            "mjs" => &["mts", "d.mts"],
                            "cjs" => &["cts", "d.cts"],
                            _ => &[],
                        };
                        return substitutes
                            .iter()
                            .any(|sub| format!("{stem}.{sub}") == def_norm);
                    }
                    for candidate_ext in JS_TS_EXTENSIONS {
                        if format!("{joined}.{candidate_ext}") == def_norm {
                            return true;
                        }
                    }
                }
                let index_prefix = if joined.is_empty() {
                    String::new()
                } else {
                    format!("{joined}/")
                };
                JS_TS_EXTENSIONS
                    .iter()
                    .any(|ext| format!("{index_prefix}index.{ext}") == def_norm)
            } else {
                let def_stem = js_module_stem(&def_norm);
                if env
                    .ts_config
                    .is_some_and(|cfg| cfg.matches_def_stem(spec, &def_stem))
                {
                    return true;
                }
                if let Some(aliased) = spec
                    .strip_prefix("@/")
                    .or_else(|| spec.strip_prefix("~/"))
                    .or_else(|| spec.strip_prefix("#/"))
                {
                    let spec_stem = js_module_stem(aliased);
                    return !spec_stem.is_empty()
                        && (def_stem == spec_stem
                            || def_stem
                                .strip_suffix(&spec_stem)
                                .is_some_and(|prefix| prefix.ends_with('/')));
                }
                let spec_stem = js_module_stem(spec);
                !spec.starts_with('@') && spec_stem.contains('/') && def_stem == spec_stem
            }
        }
        Grammar::Python => {
            let dots = spec.bytes().take_while(|&b| b == b'.').count();
            let module = spec[dots..].replace('.', "/");
            if dots > 0 {
                let parent = Path::new(&file_norm)
                    .parent()
                    .unwrap_or_else(|| Path::new(""));
                let Some(anc) = parent.ancestors().nth(dots - 1) else {
                    return false;
                };
                let joined = if module.is_empty() {
                    anc.to_path_buf()
                } else {
                    anc.join(&module)
                };
                let Some(base) = normalize_rel_path(&joined) else {
                    return false;
                };
                if base.is_empty() {
                    def_norm == "__init__.py"
                } else {
                    def_norm == format!("{base}.py") || def_norm == format!("{base}/__init__.py")
                }
            } else {
                let simple = format!("{module}.py");
                let pkg = format!("{module}/__init__.py");
                let file_dir = Path::new(&file_norm)
                    .parent()
                    .and_then(Path::to_str)
                    .unwrap_or("");
                if !file_dir.is_empty() {
                    let local_simple = format!("{file_dir}/{simple}");
                    let local_pkg = format!("{file_dir}/{pkg}");
                    if def_norm == local_simple || def_norm == local_pkg {
                        return true;
                    }
                    if env.index.is_some_and(|idx| {
                        idx.files.contains_key(&local_simple) || idx.files.contains_key(&local_pkg)
                    }) {
                        return false;
                    }
                }
                if def_norm == simple || def_norm == pkg {
                    return true;
                }
                if env.index.is_some_and(|idx| {
                    idx.files.contains_key(&simple) || idx.files.contains_key(&pkg)
                }) {
                    return false;
                }
                let slash_simple = format!("/{simple}");
                let slash_pkg = format!("/{pkg}");
                let Some(def_prefix) = def_norm
                    .strip_suffix(&slash_simple)
                    .or_else(|| def_norm.strip_suffix(&slash_pkg))
                else {
                    return false;
                };
                if file_dir == def_prefix
                    || file_dir
                        .strip_prefix(def_prefix)
                        .is_some_and(|rest| rest.starts_with('/'))
                {
                    return true;
                }
                let src_root = matches!(def_prefix, "src" | "lib" | "python")
                    && env.index.is_none_or(|idx| {
                        !idx.files.contains_key(&format!("{def_prefix}/__init__.py"))
                    });
                let unique_suffix = env.index.is_none_or(|idx| {
                    idx.files
                        .keys()
                        .filter(|k| {
                            let kn = k.replace('\\', "/");
                            kn == simple
                                || kn == pkg
                                || kn.ends_with(&slash_simple)
                                || kn.ends_with(&slash_pkg)
                        })
                        .count()
                        <= 1
                });
                src_root && unique_suffix
            }
        }
        Grammar::Go => {
            if let Some(exact) = env.go_import_path {
                spec == exact
            } else {
                let def_dir = Path::new(&def_norm)
                    .parent()
                    .and_then(Path::to_str)
                    .unwrap_or("");
                !def_dir.is_empty()
                    && (spec == def_dir
                        || spec
                            .strip_suffix(def_dir)
                            .is_some_and(|prefix| prefix.ends_with('/')))
            }
        }
        _ => {
            let def_stem = Path::new(&def_norm)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            !def_stem.is_empty()
                && (spec == def_norm
                    || spec.ends_with(&def_norm)
                    || Path::new(spec).file_stem().and_then(|s| s.to_str()) == Some(def_stem))
        }
    }
}

fn node_text<'a>(node: tree_sitter::Node<'_>, text: &'a str) -> &'a str {
    text.get(node.byte_range()).unwrap_or("")
}

/// Visits every node of `tree` in document order; `visit` returns whether to
/// go on into the node's children.
fn walk_nodes<'t>(
    tree: &'t tree_sitter::Tree,
    mut visit: impl FnMut(tree_sitter::Node<'t>) -> bool,
) {
    let mut cursor = tree.walk();
    loop {
        if visit(cursor.node()) && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

/// The imported and local names of a Python import item: the name for both,
/// or the two parts of `name as alias`.
fn py_import_names<'a>(item: tree_sitter::Node<'_>, text: &'a str) -> (&'a str, &'a str) {
    if item.kind() == "aliased_import" {
        (
            item.child_by_field_name("name")
                .map_or("", |n| node_text(n, text)),
            item.child_by_field_name("alias")
                .map_or("", |n| node_text(n, text)),
        )
    } else {
        let name = node_text(item, text);
        (name, name)
    }
}

fn contains_ident_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut from = 0;
    while let Some(off) = haystack[from..].find(needle) {
        let start = from + off;
        let end = start + needle.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'));
        if before_ok && after_ok {
            return true;
        }
        from = start + needle.len();
    }
    false
}

#[derive(Default)]
struct PolyglotImportStatus {
    relevant: bool,
    reexports: bool,
    direct_import: bool,
    wildcard_import: bool,
    other_wildcard_import: bool,
}

fn parse_polyglot_for_rename(
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
    grammar: Grammar,
    text: &str,
) -> Option<(Grammar, Option<String>, tree_sitter::Tree)> {
    let (parse_grammar, masked) = match grammar {
        Grammar::Vue | Grammar::Svelte | Grammar::Astro => {
            let (script_text, jsx) =
                justless_core::components::scripts(text, grammar == Grammar::Astro);
            let lang = if jsx {
                Grammar::Tsx
            } else {
                Grammar::TypeScript
            };
            (lang, Some(script_text))
        }
        _ => (grammar, None),
    };
    let parser = parser_slot.get_or_insert_with(tree_sitter::Parser::new);
    if *cached_lang != Some(parse_grammar) {
        *cached_lang = None;
        let language = parse_grammar.language()?;
        parser.set_language(&language).ok()?;
        *cached_lang = Some(parse_grammar);
    }
    let parse_input = masked.as_deref().unwrap_or(text);
    let tree = parser.parse(parse_input, None)?;
    Some((parse_grammar, masked, tree))
}

/// Inspects a polyglot file and determines whether it imports `old_name` from
/// `source_file` (explicitly or via namespace/default/wildcard import) and
/// whether it re-exports `old_name`.
#[allow(clippy::too_many_arguments)]
fn polyglot_file_import_status(
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
    file: &str,
    grammar: Grammar,
    text: &str,
    source_file: &str,
    old_name: &str,
    env: PolyglotImportEnv<'_>,
) -> PolyglotImportStatus {
    let Some((_, masked, tree)) =
        parse_polyglot_for_rename(parser_slot, cached_lang, grammar, text)
    else {
        return PolyglotImportStatus::default();
    };
    let parse_input = masked.as_deref().unwrap_or(text);
    let family = grammar.family();
    let mut status = PolyglotImportStatus::default();
    let mut js_local_reexport = false;
    // Whether an import or export statement names the definition's module.
    let from_source = |node: tree_sitter::Node<'_>| {
        node.child_by_field_name("source").is_some_and(|src| {
            import_spec_matches_def_file(
                file,
                family,
                node_text(src, parse_input),
                source_file,
                env,
            )
        })
    };
    walk_nodes(&tree, |node| {
        let kind = node.kind();
        match family {
            Grammar::JavaScript => match kind {
                "import_statement" => {
                    let matches_source = from_source(node);
                    if matches_source {
                        let mut has_ns_or_default = false;
                        let mut has_named_old = false;
                        let mut has_unaliased_old = false;
                        for i in 0..node.child_count() {
                            if let Some(child) = node.child(i as u32)
                                && child.kind() == "import_clause"
                            {
                                for j in 0..child.child_count() {
                                    if let Some(cc) = child.child(j as u32) {
                                        match cc.kind() {
                                            "namespace_import" => {
                                                has_ns_or_default = true;
                                            }
                                            "identifier" => {
                                                has_ns_or_default = true;
                                                if node_text(cc, parse_input) == old_name {
                                                    has_unaliased_old = true;
                                                }
                                            }
                                            "named_imports" => {
                                                for k in 0..cc.named_child_count() {
                                                    if let Some(spec) = cc.named_child(k as u32)
                                                        && spec.kind() == "import_specifier"
                                                        && spec
                                                            .child_by_field_name("name")
                                                            .is_some_and(|n| {
                                                                node_text(n, parse_input)
                                                                    == old_name
                                                            })
                                                    {
                                                        has_named_old = true;
                                                        if spec
                                                            .child_by_field_name("alias")
                                                            .is_none()
                                                        {
                                                            has_unaliased_old = true;
                                                        }
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                        if has_ns_or_default || has_named_old {
                            status.relevant = true;
                            if has_unaliased_old {
                                status.direct_import = true;
                            }
                        }
                    }
                }
                "export_statement" => {
                    if node.child_by_field_name("source").is_some() {
                        if from_source(node) {
                            for i in 0..node.child_count() {
                                let Some(child) = node.child(i as u32) else {
                                    continue;
                                };
                                if child.kind() == "*" {
                                    status.relevant = true;
                                    status.reexports = true;
                                } else if child.kind() == "export_clause" {
                                    for k in 0..child.named_child_count() {
                                        if let Some(spec) = child.named_child(k as u32)
                                            && spec.kind() == "export_specifier"
                                            && spec.child_by_field_name("name").is_some_and(|n| {
                                                node_text(n, parse_input) == old_name
                                            })
                                        {
                                            status.relevant = true;
                                            if spec.child_by_field_name("alias").is_none() {
                                                status.reexports = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        for i in 0..node.child_count() {
                            if let Some(child) = node.child(i as u32)
                                && child.kind() == "export_clause"
                            {
                                for k in 0..child.named_child_count() {
                                    if let Some(spec) = child.named_child(k as u32)
                                        && spec.kind() == "export_specifier"
                                        && spec
                                            .child_by_field_name("name")
                                            .is_some_and(|n| node_text(n, parse_input) == old_name)
                                        && spec.child_by_field_name("alias").is_none()
                                    {
                                        js_local_reexport = true;
                                    }
                                }
                            }
                        }
                    }
                }
                "variable_declarator" => {
                    if let Some(val) = node.child_by_field_name("value")
                        && val.kind() == "call_expression"
                        && val
                            .child_by_field_name("function")
                            .is_some_and(|f| node_text(f, parse_input) == "require")
                        && let Some(args) = val.child_by_field_name("arguments")
                        && (0..args.named_child_count()).any(|i| {
                            args.named_child(i as u32).is_some_and(|arg| {
                                import_spec_matches_def_file(
                                    file,
                                    family,
                                    node_text(arg, parse_input),
                                    source_file,
                                    env,
                                )
                            })
                        })
                        && let Some(lhs) = node.child_by_field_name("name")
                    {
                        if lhs.kind() == "identifier" {
                            status.relevant = true;
                            if node_text(lhs, parse_input) == old_name {
                                status.direct_import = true;
                            }
                        } else if lhs.kind() == "object_pattern" {
                            for k in 0..lhs.named_child_count() {
                                let Some(item) = lhs.named_child(k as u32) else {
                                    continue;
                                };
                                match item.kind() {
                                    "shorthand_property_identifier_pattern"
                                        if node_text(item, parse_input) == old_name =>
                                    {
                                        status.relevant = true;
                                        status.direct_import = true;
                                    }
                                    "object_assignment_pattern"
                                        if item.child_by_field_name("left").is_some_and(
                                            |left| {
                                                left.kind()
                                                    == "shorthand_property_identifier_pattern"
                                                    && node_text(left, parse_input) == old_name
                                            },
                                        ) =>
                                    {
                                        status.relevant = true;
                                        status.direct_import = true;
                                    }
                                    "pair_pattern"
                                        if item.child_by_field_name("key").is_some_and(|key| {
                                            node_text(key, parse_input) == old_name
                                        }) =>
                                    {
                                        status.relevant = true;
                                        if item.child_by_field_name("value").is_some_and(
                                            |val_node| node_text(val_node, parse_input) == old_name,
                                        ) {
                                            status.direct_import = true;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                _ => {}
            },
            Grammar::Python => match kind {
                "import_statement" => {
                    // Any `import alpha`, `import alpha as al`, `import pkg.alpha`, or
                    // `import pkg.alpha as al` targeting `source_file` is a namespace import.
                    for i in 0..node.named_child_count() {
                        if let Some(child) = node.named_child(i as u32) {
                            let spec = if child.kind() == "aliased_import" {
                                child
                                    .child_by_field_name("name")
                                    .map_or("", |n| node_text(n, parse_input))
                            } else {
                                node_text(child, parse_input)
                            };
                            if import_spec_matches_def_file(file, family, spec, source_file, env) {
                                status.relevant = true;
                            }
                        }
                    }
                }
                "import_from_statement" => {
                    let mod_text = node
                        .child_by_field_name("module_name")
                        .map_or("", |m| node_text(m, parse_input));
                    let mod_matches =
                        import_spec_matches_def_file(file, family, mod_text, source_file, env);
                    let mut imports_module_itself = false;
                    let mut wildcard = false;
                    let mut named_old = false;
                    let mut unaliased_old = false;
                    for i in 0..node.named_child_count() {
                        let Some(child) = node.named_child(i as u32) else {
                            continue;
                        };
                        if node.child_by_field_name("module_name") == Some(child) {
                            continue;
                        }
                        if child.kind() == "wildcard_import" {
                            wildcard = true;
                            continue;
                        }
                        let (imported_name, _alias) = py_import_names(child, parse_input);
                        if imported_name == old_name {
                            named_old = true;
                            if child.kind() != "aliased_import" {
                                unaliased_old = true;
                            }
                        }
                        let combined = if mod_text.ends_with('.') || mod_text.is_empty() {
                            format!("{mod_text}{imported_name}")
                        } else {
                            format!("{mod_text}.{imported_name}")
                        };
                        if import_spec_matches_def_file(file, family, &combined, source_file, env) {
                            imports_module_itself = true;
                        }
                    }
                    if imports_module_itself {
                        status.relevant = true;
                    }
                    if mod_matches && (wildcard || named_old) {
                        status.relevant = true;
                        if unaliased_old || wildcard {
                            status.direct_import = true;
                        }
                        if wildcard {
                            status.wildcard_import = true;
                        }
                        if (file.ends_with("__init__.py")
                            || file.ends_with("__init__.pyi")
                            || !py_all_entries(&tree, parse_input, old_name).is_empty())
                            && (unaliased_old || wildcard)
                        {
                            status.reexports = true;
                        }
                    } else if !mod_matches && wildcard {
                        status.other_wildcard_import = true;
                    }
                }
                _ => {}
            },
            Grammar::Go => {
                if kind == "import_spec"
                    && let Some(path_node) = node.child_by_field_name("path")
                {
                    let spec = strip_string_quotes(node_text(path_node, parse_input));
                    let alias = node
                        .child_by_field_name("name")
                        .map(|n| node_text(n, parse_input));
                    if import_spec_matches_def_file(file, family, spec, source_file, env) {
                        match alias {
                            Some("_") => {}
                            Some(".") => {
                                status.relevant = true;
                                status.direct_import = true;
                                status.wildcard_import = true;
                            }
                            _ => {
                                status.relevant = true;
                            }
                        }
                    } else if alias == Some(".") {
                        status.other_wildcard_import = true;
                    }
                }
            }
            _ => {
                // Other Tree-sitter languages (Dart, Swift, Ruby, PHP, Java, C/C++):
                // include unless the import explicitly uses a selective list that omits `old_name`.
                if kind.contains("import") || kind.contains("use") {
                    let stmt = node_text(node, parse_input);
                    if contains_ident_word(stmt, old_name) {
                        status.relevant = true;
                        status.direct_import = true;
                    } else if !stmt.contains(" show ") || stmt.contains(old_name) {
                        status.relevant = true;
                    }
                }
            }
        }
        true
    });
    if family == Grammar::JavaScript && js_local_reexport && status.direct_import {
        status.reexports = true;
    }
    status
}

/// Returns `true` if a JS/TS or Python file explicitly imports `old_name` as a
/// local binding from a module that is NOT in `allowed_sources` (e.g. a barrel
/// that aliased `export { other as calcTotal }`), so name-fallback call edges
/// in the index do not corrupt unrelated consumers.
#[allow(clippy::too_many_arguments)]
fn polyglot_imports_name_from_unrelated_source(
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
    workspace: &Workspace,
    index: &Index,
    file: &str,
    allowed_sources: &BTreeSet<String>,
    old_name: &str,
    env: PolyglotImportEnv<'_>,
) -> bool {
    let Ok(snap) = Snapshot::open(workspace, file) else {
        return false;
    };
    let Some(grammar) = index
        .grammar(file)
        .or_else(|| Grammar::detect(file, &snap.text))
    else {
        return false;
    };
    let family = grammar.family();
    if !matches!(family, Grammar::JavaScript | Grammar::Python) {
        return false;
    }
    let Some((_, masked, tree)) =
        parse_polyglot_for_rename(parser_slot, cached_lang, grammar, &snap.text)
    else {
        return false;
    };
    let parse_input = masked.as_deref().unwrap_or(&snap.text);
    // Whether a module an import names is one of the allowed sources.
    let from_allowed = |spec: &str| {
        allowed_sources
            .iter()
            .any(|src| import_spec_matches_def_file(file, family, spec, src, env))
    };

    let mut binds_from_other = false;
    let mut imports_allowed = false;
    walk_nodes(&tree, |node| {
        let kind = node.kind();
        match family {
            Grammar::JavaScript if kind == "import_statement" => {
                let src_text = node
                    .child_by_field_name("source")
                    .map_or("", |s| node_text(s, parse_input));
                let matches_allowed = from_allowed(src_text);
                if matches_allowed {
                    imports_allowed = true;
                } else {
                    for i in 0..node.child_count() {
                        if let Some(clause) = node.child(i as u32)
                            && clause.kind() == "import_clause"
                        {
                            for j in 0..clause.child_count() {
                                let Some(cc) = clause.child(j as u32) else {
                                    continue;
                                };
                                match cc.kind() {
                                    "identifier" if node_text(cc, parse_input) == old_name => {
                                        binds_from_other = true;
                                    }
                                    "namespace_import" => {
                                        for k in 0..cc.named_child_count() {
                                            if cc.named_child(k as u32).is_some_and(|id| {
                                                id.kind() == "identifier"
                                                    && node_text(id, parse_input) == old_name
                                            }) {
                                                binds_from_other = true;
                                            }
                                        }
                                    }
                                    "named_imports" => {
                                        for k in 0..cc.named_child_count() {
                                            if let Some(spec) = cc.named_child(k as u32)
                                                && spec.kind() == "import_specifier"
                                            {
                                                let local = spec
                                                    .child_by_field_name("alias")
                                                    .or_else(|| spec.child_by_field_name("name"));
                                                if local.is_some_and(|n| {
                                                    node_text(n, parse_input) == old_name
                                                }) {
                                                    binds_from_other = true;
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
            Grammar::JavaScript if kind == "variable_declarator" => {
                if let Some(val) = node.child_by_field_name("value")
                    && val.kind() == "call_expression"
                    && val
                        .child_by_field_name("function")
                        .is_some_and(|f| node_text(f, parse_input) == "require")
                    && let Some(arg) = val
                        .child_by_field_name("arguments")
                        .and_then(|a| a.named_child(0))
                {
                    let src_text = node_text(arg, parse_input);
                    let matches_allowed = from_allowed(src_text);
                    if matches_allowed {
                        imports_allowed = true;
                    } else if let Some(lhs) = node.child_by_field_name("name")
                        && js_pattern_binds_name(lhs, parse_input, old_name)
                    {
                        binds_from_other = true;
                    }
                }
            }
            Grammar::Python if kind == "import_statement" => {
                for i in 0..node.named_child_count() {
                    let Some(child) = node.named_child(i as u32) else {
                        continue;
                    };
                    let spec = if child.kind() == "aliased_import" {
                        child
                            .child_by_field_name("name")
                            .map_or("", |n| node_text(n, parse_input))
                    } else {
                        node_text(child, parse_input)
                    };
                    if allowed_sources
                        .iter()
                        .any(|src| import_spec_matches_def_file(file, family, spec, src, env))
                    {
                        imports_allowed = true;
                    } else if child.kind() == "aliased_import"
                        && child
                            .child_by_field_name("alias")
                            .is_some_and(|a| node_text(a, parse_input) == old_name)
                    {
                        binds_from_other = true;
                    }
                }
            }
            Grammar::Python if kind == "import_from_statement" => {
                let mod_text = node
                    .child_by_field_name("module_name")
                    .map_or("", |m| node_text(m, parse_input));
                let matches_allowed = from_allowed(mod_text);
                if matches_allowed {
                    imports_allowed = true;
                } else {
                    for i in 0..node.named_child_count() {
                        let Some(child) = node.named_child(i as u32) else {
                            continue;
                        };
                        if node.child_by_field_name("module_name") == Some(child) {
                            continue;
                        }
                        let (imported, local) = py_import_names(child, parse_input);
                        let combined = if mod_text.ends_with('.') || mod_text.is_empty() {
                            format!("{mod_text}{imported}")
                        } else {
                            format!("{mod_text}.{imported}")
                        };
                        if allowed_sources.iter().any(|src| {
                            import_spec_matches_def_file(file, family, &combined, src, env)
                        }) {
                            imports_allowed = true;
                        } else if local == old_name {
                            binds_from_other = true;
                        }
                    }
                }
            }
            _ => {}
        }
        true
    });
    binds_from_other && !imports_allowed
}

fn rust_file_module_path(file: &str) -> Vec<String> {
    let slashed = file.replace('\\', "/");
    let without_ext = slashed.strip_suffix(".rs").unwrap_or(&slashed);
    let after_src = if let Some((_, tail)) = without_ext.rsplit_once("/src/") {
        tail
    } else if let Some(tail) = without_ext.strip_prefix("src/") {
        tail
    } else {
        return Vec::new();
    };
    let parts: Vec<&str> = after_src.split('/').filter(|s| !s.is_empty()).collect();
    match parts.as_slice() {
        [] | ["lib"] | ["main"] | ["bin", _] | ["bin", _, "main"] => Vec::new(),
        [init @ .., "mod"] => init.iter().map(|s| (*s).to_owned()).collect(),
        _ => parts.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn rust_crate_root_prefix(file: &str) -> &str {
    file.rsplit_once("/src/").map_or("", |(prefix, _)| prefix)
}

/// Crate-root module prefix used when a repo has no `Cargo.toml` (where the
/// indexer emits `crate::src::alpha::load` with `crate_name == "crate"`).
fn rust_crate_root_mod(file: &str, crate_name: &str) -> Vec<String> {
    if crate_name != "crate" {
        return Vec::new();
    }
    let norm = file.replace('\\', "/");
    if let Some((prefix, _)) = norm.rsplit_once("/src/") {
        let mut out: Vec<String> = prefix
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        out.push("src".to_owned());
        out
    } else if norm.starts_with("src/") {
        vec!["src".to_owned()]
    } else {
        Vec::new()
    }
}

/// Effective module path of `file` aligned with `index.definitions` (including
/// Cargo-less layouts where `src/lib.rs` is root `["src"]` and `src/alpha.rs`
/// is `["src", "alpha"]`).
fn rust_file_mod_in_crate(file: &str, crate_name: &str) -> Vec<String> {
    if crate_name != "crate" {
        return rust_file_module_path(file);
    }
    let norm = file.replace('\\', "/");
    let without_ext = norm.strip_suffix(".rs").unwrap_or(&norm);
    let mut parts: Vec<String> = without_ext
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let len = parts.len();
    if len >= 3 && parts[len - 3] == "bin" && parts[len - 1] == "main" {
        parts.truncate(len - 3);
    } else if len >= 2 && parts[len - 2] == "bin" {
        parts.truncate(len - 2);
    } else if matches!(
        parts.last().map(String::as_str),
        Some("lib" | "main" | "mod")
    ) {
        parts.pop();
    }
    parts
}

/// Normalizes a raw module path extracted from `index.definitions` (which keeps
/// `"lib"` / `"main"` segments in Cargo-less repos) to match `rust_file_mod_in_crate`.
fn rust_normalize_index_mod(file: &str, crate_name: &str, raw_mod: &[String]) -> Vec<String> {
    if crate_name != "crate" {
        return raw_mod.to_vec();
    }
    let norm = file.replace('\\', "/");
    let without_ext = norm.strip_suffix(".rs").unwrap_or(&norm);
    let idx_file_mod: Vec<String> = without_ext
        .split('/')
        .filter(|s| !s.is_empty() && *s != "mod")
        .map(str::to_owned)
        .collect();
    if raw_mod.starts_with(&idx_file_mod) {
        let mut out = rust_file_mod_in_crate(file, crate_name);
        out.extend_from_slice(&raw_mod[idx_file_mod.len()..]);
        out
    } else {
        raw_mod.to_vec()
    }
}

fn rust_same_crate_file(
    file: &str,
    crate_name: &str,
    def_crate_prefix: &str,
    crate_root_mod: &[String],
) -> bool {
    if crate_name == "crate" {
        rust_crate_root_mod(file, crate_name) == crate_root_mod
    } else {
        rust_crate_root_prefix(file) == def_crate_prefix
    }
}

/// Canonical module identity across a Cargo workspace (or a Cargo-less repo
/// where `crate_name == "crate"` and `path` begins with `crate_root_mod`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RustModId {
    crate_name: String,
    path: Vec<String>,
}

type RustModBindings = BTreeMap<String, Option<RustModId>>;

fn collect_workspace_rust_crates(index: &Index) -> (BTreeSet<String>, BTreeMap<String, String>) {
    let mut known_crates = BTreeSet::new();
    let mut crate_by_prefix: BTreeMap<String, String> = BTreeMap::new();
    for def in &index.definitions {
        if !def.location.file.ends_with(".rs") {
            continue;
        }
        let Some(crate_name) = def.qualified.split("::").next() else {
            continue;
        };
        if crate_name.is_empty() || crate_name == "crate" {
            continue;
        }
        known_crates.insert(crate_name.to_owned());
        let norm = def.location.file.replace('\\', "/");
        if norm.starts_with("src/") || norm.contains("/src/") {
            let prefix = rust_crate_root_prefix(&def.location.file).to_owned();
            let is_bin = crate_name.ends_with("_bin")
                || norm == "src/main.rs"
                || norm.ends_with("/src/main.rs")
                || norm.starts_with("src/bin/")
                || norm.contains("/src/bin/");
            match crate_by_prefix.get(&prefix) {
                None => {
                    crate_by_prefix.insert(prefix, crate_name.to_owned());
                }
                Some(existing) if !is_bin && existing.ends_with("_bin") => {
                    crate_by_prefix.insert(prefix, crate_name.to_owned());
                }
                _ => {}
            }
        }
    }
    (known_crates, crate_by_prefix)
}

fn rust_file_crate_info(
    index: &Index,
    ast: Option<&syn::File>,
    file: &str,
    default_crate: &str,
    default_crate_root_mod: &[String],
    crate_by_prefix: &BTreeMap<String, String>,
) -> (String, String, Vec<String>, Vec<String>) {
    let file_crate_prefix = rust_crate_root_prefix(file).to_owned();
    if let Some(ast) = ast {
        let top_names: BTreeSet<String> = ast
            .items
            .iter()
            .filter_map(|item| {
                let (id, kind) = RustRenameVisitor::item_name_and_kind(item)?;
                (kind != "macro").then(|| RustRenameVisitor::clean_ident(id))
            })
            .collect();
        let best = index
            .definitions
            .iter()
            .filter(|d| d.location.file == file)
            .filter_map(|d| {
                let (short, _) = symbol_short_and_scope(&d.qualified);
                if matches!(
                    d.kind.as_str(),
                    "method" | "associated constant" | "associated type" | "field" | "variant"
                ) || !top_names.contains(short)
                {
                    return None;
                }
                let parts: Vec<&str> = d.qualified.split("::").collect();
                (parts.len() >= 2).then_some(parts)
            })
            .min_by_key(Vec::len);
        if let Some(parts) = best {
            let file_crate = parts[0].to_owned();
            let raw_mod: Vec<String> = parts[1..parts.len() - 1]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            let file_crate_root = rust_crate_root_mod(file, &file_crate);
            let file_mod = rust_normalize_index_mod(file, &file_crate, &raw_mod);
            return (file_crate, file_crate_prefix, file_crate_root, file_mod);
        }
    }
    if let Some(parts) = index
        .definitions
        .iter()
        .filter(|d| d.location.file == file)
        .filter_map(|d| {
            let parts: Vec<&str> = d.qualified.split("::").collect();
            (parts.len() >= 2).then_some(parts)
        })
        .min_by_key(Vec::len)
    {
        let file_crate = parts[0].to_owned();
        let file_crate_root = rust_crate_root_mod(file, &file_crate);
        let file_mod = rust_file_mod_in_crate(file, &file_crate);
        return (file_crate, file_crate_prefix, file_crate_root, file_mod);
    }
    if default_crate == "crate" {
        let crm = rust_crate_root_mod(file, "crate");
        if crm == default_crate_root_mod {
            let file_mod = rust_file_mod_in_crate(file, "crate");
            return ("crate".to_owned(), file_crate_prefix, crm, file_mod);
        }
    }
    let norm = file.replace('\\', "/");
    if (norm.starts_with("src/") || norm.contains("/src/"))
        && let Some(cn) = crate_by_prefix.get(&file_crate_prefix)
    {
        let file_mod = rust_file_mod_in_crate(file, cn);
        return (cn.clone(), file_crate_prefix, Vec::new(), file_mod);
    }
    (String::new(), file_crate_prefix, Vec::new(), Vec::new())
}

fn rust_mod_can_access(
    from: &RustModId,
    target: &RustModId,
    public_mods: &BTreeSet<RustModId>,
    private_mods: &BTreeSet<RustModId>,
) -> bool {
    public_mods.contains(target)
        || (!from.crate_name.is_empty()
            && from.crate_name == target.crate_name
            && private_mods.contains(target)
            && from.path.starts_with(&target.path))
}

fn resolve_rust_use_mod(
    file_crate: &str,
    current_mod: &[String],
    crate_root_mod: &[String],
    known_crates: &BTreeSet<String>,
    prefix: &[String],
) -> Option<RustModId> {
    let (first, rest) = prefix.split_first()?;
    match first.as_str() {
        "crate" => {
            if file_crate.is_empty() {
                return None;
            }
            let mut out = crate_root_mod.to_vec();
            out.extend_from_slice(rest);
            Some(RustModId {
                crate_name: file_crate.to_owned(),
                path: out,
            })
        }
        "self" => {
            if file_crate.is_empty() {
                return None;
            }
            let mut out = current_mod.to_vec();
            out.extend_from_slice(rest);
            Some(RustModId {
                crate_name: file_crate.to_owned(),
                path: out,
            })
        }
        "super" => {
            if file_crate.is_empty() {
                return None;
            }
            let mut out = current_mod.to_vec();
            if out.len() <= crate_root_mod.len() {
                return None;
            }
            out.pop()?;
            for seg in rest {
                if seg == "super" {
                    if out.len() <= crate_root_mod.len() {
                        return None;
                    }
                    out.pop()?;
                } else if seg != "self" {
                    out.push(seg.clone());
                }
            }
            Some(RustModId {
                crate_name: file_crate.to_owned(),
                path: out,
            })
        }
        name if known_crates.contains(name) => Some(RustModId {
            crate_name: name.to_owned(),
            path: rest.to_vec(),
        }),
        "std" | "core" | "alloc" => None,
        _ => {
            if file_crate.is_empty() {
                return None;
            }
            let mut out = current_mod.to_vec();
            out.extend_from_slice(prefix);
            Some(RustModId {
                crate_name: file_crate.to_owned(),
                path: out,
            })
        }
    }
}

struct RustUseEntry {
    is_pub: bool,
    is_renamed: bool,
    current_mod: Vec<String>,
    prefix: Vec<String>,
    leaf: Option<String>, // None for glob `*`
}

fn collect_rust_uses_in_items(
    items: &[syn::Item],
    current_mod: &mut Vec<String>,
    out: &mut Vec<RustUseEntry>,
) {
    fn walk_tree(
        tree: &syn::UseTree,
        is_pub: bool,
        current_mod: &[String],
        prefix: &mut Vec<String>,
        out: &mut Vec<RustUseEntry>,
    ) {
        match tree {
            syn::UseTree::Path(part) => {
                let saved = prefix.len();
                let ident = part.ident.to_string();
                let clean = ident.strip_prefix("r#").unwrap_or(&ident).to_owned();
                prefix.push(clean);
                walk_tree(&part.tree, is_pub, current_mod, prefix, out);
                prefix.truncate(saved);
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    walk_tree(item, is_pub, current_mod, prefix, out);
                }
            }
            syn::UseTree::Glob(_) => {
                out.push(RustUseEntry {
                    is_pub,
                    is_renamed: false,
                    current_mod: current_mod.to_vec(),
                    prefix: prefix.clone(),
                    leaf: None,
                });
            }
            syn::UseTree::Name(name) => {
                let ident = name.ident.to_string();
                let clean = ident.strip_prefix("r#").unwrap_or(&ident).to_owned();
                if clean == "self" {
                    if let Some((last, head)) = prefix.split_last()
                        && !matches!(last.as_str(), "self" | "super" | "crate")
                    {
                        out.push(RustUseEntry {
                            is_pub,
                            is_renamed: false,
                            current_mod: current_mod.to_vec(),
                            prefix: head.to_vec(),
                            leaf: Some(last.clone()),
                        });
                    }
                } else {
                    out.push(RustUseEntry {
                        is_pub,
                        is_renamed: false,
                        current_mod: current_mod.to_vec(),
                        prefix: prefix.clone(),
                        leaf: Some(clean),
                    });
                }
            }
            syn::UseTree::Rename(rename) => {
                let ident = rename.ident.to_string();
                let clean = ident.strip_prefix("r#").unwrap_or(&ident).to_owned();
                let alias = rename.rename.to_string();
                let alias_clean = alias.strip_prefix("r#").unwrap_or(&alias);
                if clean != "self" {
                    out.push(RustUseEntry {
                        is_pub,
                        is_renamed: alias_clean != clean,
                        current_mod: current_mod.to_vec(),
                        prefix: prefix.clone(),
                        leaf: Some(clean),
                    });
                }
            }
        }
    }

    for item in items {
        match item {
            syn::Item::Use(use_item) => {
                let is_pub = !matches!(use_item.vis, syn::Visibility::Inherited);
                let mut prefix = Vec::new();
                walk_tree(&use_item.tree, is_pub, current_mod, &mut prefix, out);
            }
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    let ident = m.ident.to_string();
                    let clean = ident.strip_prefix("r#").unwrap_or(&ident).to_owned();
                    current_mod.push(clean);
                    collect_rust_uses_in_items(inner, current_mod, out);
                    current_mod.pop();
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rust_file_has_qualified_reexport_path(
    ast: &syn::File,
    file_crate: &str,
    file_mod: &[String],
    crate_root_mod: &[String],
    known_crates: &BTreeSet<String>,
    old_name: &str,
    public_mods: &BTreeSet<RustModId>,
    private_mods: &BTreeSet<RustModId>,
) -> bool {
    fn collect_glob_mods(
        items: &[syn::Item],
        file_crate: &str,
        current_mod: &[String],
        crate_root_mod: &[String],
        known_crates: &BTreeSet<String>,
        parent_globs: &[RustModId],
    ) -> Vec<RustModId> {
        fn walk_glob(tree: &syn::UseTree, prefix: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
            match tree {
                syn::UseTree::Path(part) => {
                    let s = part.ident.to_string();
                    prefix.push(s.strip_prefix("r#").unwrap_or(&s).to_owned());
                    walk_glob(&part.tree, prefix, out);
                    prefix.pop();
                }
                syn::UseTree::Group(group) => {
                    for item in &group.items {
                        walk_glob(item, prefix, out);
                    }
                }
                syn::UseTree::Glob(_) => {
                    out.push(prefix.clone());
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for item in items {
            let syn::Item::Use(u) = item else { continue };
            let mut prefix = Vec::new();
            let mut raw = Vec::new();
            walk_glob(&u.tree, &mut prefix, &mut raw);
            for pfx in raw {
                if let Some(m) = resolve_rust_use_mod(
                    file_crate,
                    current_mod,
                    crate_root_mod,
                    known_crates,
                    &pfx,
                ) {
                    if !out.contains(&m) {
                        out.push(m);
                    }
                    if pfx.first().map(String::as_str) == Some("super") {
                        for pg in parent_globs {
                            if !out.contains(pg) {
                                out.push(pg.clone());
                            }
                        }
                    }
                }
            }
        }
        out
    }

    struct PathFinder<'a> {
        file_crate: &'a str,
        current_mod: Vec<String>,
        glob_mods_stack: Vec<Vec<RustModId>>,
        crate_root_mod: &'a [String],
        known_crates: &'a BTreeSet<String>,
        old_name: &'a str,
        public_mods: &'a BTreeSet<RustModId>,
        private_mods: &'a BTreeSet<RustModId>,
        found: bool,
    }
    impl<'ast> Visit<'ast> for PathFinder<'_> {
        fn visit_file(&mut self, node: &'ast syn::File) {
            let globs = collect_glob_mods(
                &node.items,
                self.file_crate,
                &self.current_mod,
                self.crate_root_mod,
                self.known_crates,
                &[],
            );
            self.glob_mods_stack.push(globs);
            for item in &node.items {
                if self.found {
                    break;
                }
                self.visit_item(item);
            }
            self.glob_mods_stack.pop();
        }
        fn visit_attribute(&mut self, _node: &'ast syn::Attribute) {}
        fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
            if self.found {
                return;
            }
            if let Some((_, items)) = &node.content {
                let s = node.ident.to_string();
                self.current_mod
                    .push(s.strip_prefix("r#").unwrap_or(&s).to_owned());
                let parent_globs = self
                    .glob_mods_stack
                    .last()
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let globs = collect_glob_mods(
                    items,
                    self.file_crate,
                    &self.current_mod,
                    self.crate_root_mod,
                    self.known_crates,
                    parent_globs,
                );
                self.glob_mods_stack.push(globs);
                for item in items {
                    self.visit_item(item);
                }
                self.glob_mods_stack.pop();
                self.current_mod.pop();
            }
        }
        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            if self.found {
                return;
            }
            if opaque_mention(&node.tokens, self.old_name, false).is_some() {
                fn has_path_or_use(tokens: &proc_macro2::TokenStream) -> bool {
                    let trees: Vec<proc_macro2::TokenTree> = tokens.clone().into_iter().collect();
                    for (i, tree) in trees.iter().enumerate() {
                        match tree {
                            proc_macro2::TokenTree::Punct(p)
                                if p.as_char() == ':'
                                    && p.spacing() == proc_macro2::Spacing::Joint
                                    && matches!(
                                        trees.get(i + 1),
                                        Some(proc_macro2::TokenTree::Punct(q)) if q.as_char() == ':'
                                    ) =>
                            {
                                return true;
                            }
                            proc_macro2::TokenTree::Ident(id) if id == "use" => return true,
                            proc_macro2::TokenTree::Group(g) if has_path_or_use(&g.stream()) => {
                                return true;
                            }
                            _ => {}
                        }
                    }
                    false
                }
                let from = RustModId {
                    crate_name: self.file_crate.to_owned(),
                    path: self.current_mod.clone(),
                };
                if has_path_or_use(&node.tokens)
                    || rust_mod_can_access(&from, &from, self.public_mods, self.private_mods)
                {
                    self.found = true;
                    return;
                }
            }
            visit::visit_macro(self, node);
        }
        fn visit_path(&mut self, path: &'ast syn::Path) {
            if self.found {
                return;
            }
            if path.segments.len() >= 2 {
                let last_s = path.segments.last().unwrap().ident.to_string();
                let last_clean = last_s.strip_prefix("r#").unwrap_or(&last_s);
                if last_clean == self.old_name {
                    let prefix: Vec<String> = path
                        .segments
                        .iter()
                        .take(path.segments.len() - 1)
                        .map(|seg| {
                            let s = seg.ident.to_string();
                            s.strip_prefix("r#").unwrap_or(&s).to_owned()
                        })
                        .collect();
                    let from = RustModId {
                        crate_name: self.file_crate.to_owned(),
                        path: self.current_mod.clone(),
                    };
                    if let Some(resolved) = resolve_rust_use_mod(
                        self.file_crate,
                        &self.current_mod,
                        self.crate_root_mod,
                        self.known_crates,
                        &prefix,
                    ) && rust_mod_can_access(
                        &from,
                        &resolved,
                        self.public_mods,
                        self.private_mods,
                    ) {
                        self.found = true;
                        return;
                    }
                    if path.leading_colon.is_none()
                        && !matches!(
                            prefix[0].as_str(),
                            "crate" | "self" | "super" | "std" | "core" | "alloc"
                        )
                        && !self.known_crates.contains(&prefix[0])
                        && let Some(globs) = self.glob_mods_stack.last()
                    {
                        for gmod in globs {
                            let mut cand = gmod.clone();
                            cand.path.extend_from_slice(&prefix);
                            if rust_mod_can_access(
                                &from,
                                &cand,
                                self.public_mods,
                                self.private_mods,
                            ) {
                                self.found = true;
                                return;
                            }
                        }
                    }
                }
            }
            visit::visit_path(self, path);
        }
    }
    let mut finder = PathFinder {
        file_crate,
        current_mod: file_mod.to_vec(),
        glob_mods_stack: Vec::new(),
        crate_root_mod,
        known_crates,
        old_name,
        public_mods,
        private_mods,
        found: false,
    };
    finder.visit_file(ast);
    finder.found
}

/// Discovers Rust files that transitively `pub use` re-export `target_id` or
/// bring it into scope via a parent module's private `use` (visible to child
/// modules via `super::`), plus every consumer file that imports or references
/// `old_name` through those modules. Returns `(available_mods, private_use_mods)`.
fn discover_rust_reexport_files(
    workspace: &Workspace,
    index: &Index,
    target_id: usize,
    old_name: &str,
    candidates: &mut BTreeSet<String>,
    importing_target: &mut BTreeSet<String>,
) -> (BTreeSet<RustModId>, BTreeSet<RustModId>) {
    let def = &index.definitions[target_id];
    let qualified_parts: Vec<&str> = def.qualified.split("::").collect();
    let Some(&crate_name) = qualified_parts.first() else {
        return (BTreeSet::new(), BTreeSet::new());
    };
    let crate_root_mod = rust_crate_root_mod(&def.location.file, crate_name);
    let raw_def_mod: Vec<String> = if qualified_parts.len() >= 2 {
        qualified_parts[1..qualified_parts.len() - 1]
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let def_mod = RustModId {
        crate_name: crate_name.to_owned(),
        path: rust_normalize_index_mod(&def.location.file, crate_name, &raw_def_mod),
    };
    let def_crate_prefix = rust_crate_root_prefix(&def.location.file);
    let (mut known_crates, crate_by_prefix) = collect_workspace_rust_crates(index);
    if crate_name != "crate" {
        known_crates.insert(crate_name.to_owned());
    }

    let mut available_mods: BTreeSet<RustModId> = BTreeSet::new();
    available_mods.insert(def_mod);
    let mut private_use_mods: BTreeSet<RustModId> = BTreeSet::new();

    // Parse candidate Rust files lazily (cached per path) for `use` / `pub use` analysis.
    type ParsedRustFile = (
        String,
        Vec<String>,
        Vec<String>,
        syn::File,
        Vec<RustUseEntry>,
    );
    type ParsedRustCache = BTreeMap<String, Option<ParsedRustFile>>;
    let mut parsed_cache: ParsedRustCache = BTreeMap::new();
    let load_rust = |path: &str, cache: &mut ParsedRustCache| -> bool {
        if !cache.contains_key(path) {
            let entry = Snapshot::open(workspace, path).ok().and_then(|snap| {
                if !snap.text.contains("use ") && !snap.text.contains(old_name) {
                    return None;
                }
                let ast = justless_syntax::rust_syntax::parse_file(&snap.text).ok()?;
                let (file_crate, _, file_crate_root, base_mod) = rust_file_crate_info(
                    index,
                    Some(&ast),
                    path,
                    crate_name,
                    &crate_root_mod,
                    &crate_by_prefix,
                );
                let mut fmod = base_mod.clone();
                let mut uses = Vec::new();
                collect_rust_uses_in_items(&ast.items, &mut fmod, &mut uses);
                Some((file_crate, file_crate_root, base_mod, ast, uses))
            });
            cache.insert(path.to_owned(), entry);
        }
        cache.get(path).is_some_and(Option::is_some)
    };

    // Collect all Rust files in the workspace that might contain `use` / `pub use`.
    let rs_files: Vec<String> = index
        .files
        .keys()
        .filter(|path| path.ends_with(".rs"))
        .cloned()
        .collect();

    // Pass 1: Fixed-point discovery of `pub use` re-exporters (including across
    // workspace crates) and same-crate private parent `use` bindings (visible to
    // child modules via `super::`).
    loop {
        let mut grew = false;
        for rs_file in &rs_files {
            let same_crate =
                rust_same_crate_file(rs_file, crate_name, def_crate_prefix, &crate_root_mod);
            if !same_crate && !candidates.contains(rs_file) {
                let Ok(snap) = Snapshot::open(workspace, rs_file) else {
                    continue;
                };
                if !snap.text.contains("use ")
                    || (!snap.text.contains(old_name) && !snap.text.contains("::*"))
                {
                    continue;
                }
            }
            if !load_rust(rs_file, &mut parsed_cache) {
                continue;
            }
            let Some((file_crate, file_crate_root, _, _, uses)) =
                parsed_cache.get(rs_file).and_then(Option::as_ref)
            else {
                continue;
            };
            let mut file_uses_named = false;
            let mut file_uses_unrenamed = false;
            for entry in uses {
                let entry_mod = RustModId {
                    crate_name: file_crate.clone(),
                    path: entry.current_mod.clone(),
                };
                let matches_target = entry.leaf.as_deref().is_none_or(|leaf| leaf == old_name)
                    && resolve_rust_use_mod(
                        file_crate,
                        &entry.current_mod,
                        file_crate_root,
                        &known_crates,
                        &entry.prefix,
                    )
                    .is_some_and(|m| {
                        rust_mod_can_access(&entry_mod, &m, &available_mods, &private_use_mods)
                    });
                if matches_target {
                    if entry.leaf.is_some() {
                        file_uses_named = true;
                        if !entry.is_renamed {
                            file_uses_unrenamed = true;
                        }
                    }
                    if !entry.is_renamed {
                        if entry.is_pub {
                            if available_mods.insert(entry_mod) {
                                grew = true;
                            }
                        } else if !file_crate.is_empty() && private_use_mods.insert(entry_mod) {
                            grew = true;
                        }
                    }
                }
            }
            if file_uses_named {
                candidates.insert(rs_file.clone());
                if file_uses_unrenamed {
                    importing_target.insert(rs_file.clone());
                }
            }
        }
        if !grew {
            break;
        }
    }

    // Pass 2: Find every Rust file importing or referencing `old_name` through
    // any discovered module (including re-exports, parent-private `use`s,
    // module imports like `use crate::history;`, qualified paths inside opaque
    // macros, and enum variant imports via `use ...::Enum::{...}` / `::*`).
    for rs_file in &rs_files {
        if candidates.contains(rs_file) {
            continue;
        }
        let Ok(snap) = Snapshot::open(workspace, rs_file) else {
            continue;
        };
        if !contains_ident_word(&snap.text, old_name) {
            continue;
        }
        if !load_rust(rs_file, &mut parsed_cache) {
            continue;
        }
        let Some((file_crate, file_crate_root, file_mod, ast, uses)) =
            parsed_cache.get(rs_file).and_then(Option::as_ref)
        else {
            continue;
        };
        let mut imports_via_reexport = false;
        let mut imports_unrenamed = false;
        let mut uses_reexport_glob = false;
        let mut imports_target_mod = false;
        let mut uses_enum_variants = false;
        for entry in uses {
            let entry_mod = RustModId {
                crate_name: file_crate.clone(),
                path: entry.current_mod.clone(),
            };
            if let Some(resolved) = resolve_rust_use_mod(
                file_crate,
                &entry.current_mod,
                file_crate_root,
                &known_crates,
                &entry.prefix,
            ) && rust_mod_can_access(&entry_mod, &resolved, &available_mods, &private_use_mods)
            {
                match &entry.leaf {
                    Some(leaf) if leaf == old_name => {
                        imports_via_reexport = true;
                        if !entry.is_renamed {
                            imports_unrenamed = true;
                        }
                    }
                    None => uses_reexport_glob = true,
                    _ => {}
                }
            }
            if let Some(leaf) = &entry.leaf {
                let mut full = entry.prefix.clone();
                full.push(leaf.clone());
                if let Some(imported_mod) = resolve_rust_use_mod(
                    file_crate,
                    &entry.current_mod,
                    file_crate_root,
                    &known_crates,
                    &full,
                ) && (rust_mod_can_access(
                    &entry_mod,
                    &imported_mod,
                    &available_mods,
                    &private_use_mods,
                ) || available_mods.iter().any(|m| {
                    m.crate_name == imported_mod.crate_name
                        && m.path.starts_with(&imported_mod.path)
                })) {
                    imports_target_mod = true;
                }
            }
            if def.kind == "enum" && entry.prefix.last().is_some_and(|last| last == old_name) {
                let parent_prefix = &entry.prefix[..entry.prefix.len() - 1];
                let parent_matches = if parent_prefix.is_empty() {
                    rust_mod_can_access(&entry_mod, &entry_mod, &available_mods, &private_use_mods)
                } else {
                    resolve_rust_use_mod(
                        file_crate,
                        &entry.current_mod,
                        file_crate_root,
                        &known_crates,
                        parent_prefix,
                    )
                    .is_some_and(|m| {
                        rust_mod_can_access(&entry_mod, &m, &available_mods, &private_use_mods)
                    })
                };
                if parent_matches {
                    uses_enum_variants = true;
                }
            }
        }
        if imports_via_reexport
            || uses_reexport_glob
            || imports_target_mod
            || uses_enum_variants
            || rust_file_has_qualified_reexport_path(
                ast,
                file_crate,
                file_mod,
                file_crate_root,
                &known_crates,
                old_name,
                &available_mods,
                &private_use_mods,
            )
        {
            candidates.insert(rs_file.clone());
            if imports_unrenamed {
                importing_target.insert(rs_file.clone());
            }
        }
    }
    (available_mods, private_use_mods)
}

struct RenameDiscovery {
    candidates: BTreeSet<String>,
    importing_target: BTreeSet<String>,
    rust_available_mods: BTreeSet<RustModId>,
    rust_private_use_mods: BTreeSet<RustModId>,
    polyglot_sources: BTreeSet<String>,
    polyglot_bare_allowed: BTreeSet<String>,
    go_import_path: Option<String>,
    go_package: Option<String>,
    ts_config: Option<JsTsConfig>,
    warnings: Vec<String>,
}

/// Tree-sitter language families without full cross-file import/package/overload
/// resolution in `rename.rs`: safe same-file lexical renames are allowed, while
/// cross-file references fail closed unless explicitly scoped with `--file`.
fn is_same_file_only_polyglot(family: Grammar) -> bool {
    !matches!(
        family,
        Grammar::JavaScript | Grammar::Python | Grammar::Go | Grammar::Sql
    )
}

/// Returns `true` when `text` contains at least one non-comment, non-string
/// Tree-sitter identifier leaf equal to `ident`.
fn file_has_ts_identifier(
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
    grammar: Grammar,
    text: &str,
    ident: &str,
) -> bool {
    if !contains_ident_word(text, ident) {
        return false;
    }
    let Some((parse_grammar, masked, tree)) =
        parse_polyglot_for_rename(parser_slot, cached_lang, grammar, text)
    else {
        return true;
    };
    let parse_input = masked.as_deref().unwrap_or(text);
    let mut found = false;
    walk_nodes(&tree, |node| {
        if found || node.kind().contains("comment") {
            return false;
        }
        if is_treesitter_identifier(parse_grammar, node)
            && parse_input.get(node.byte_range()) == Some(ident)
        {
            found = true;
            return false;
        }
        true
    });
    found
}

fn polyglot_source_stem(source_file: &str, family: Grammar) -> String {
    let norm = source_file.replace('\\', "/");
    let path = Path::new(&norm);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let is_dir_entry = match family {
        Grammar::Python => file_name == "__init__.py",
        Grammar::JavaScript => path.file_stem().and_then(|s| s.to_str()) == Some("index"),
        _ => false,
    };
    if is_dir_entry {
        path.parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_owned()
    } else {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned()
    }
}

#[allow(clippy::too_many_arguments)]
fn discover_rename_files(
    workspace: &Workspace,
    index: &Index,
    target_id: usize,
    old_name: &str,
    owner_name: Option<&str>,
    rust_assoc_kind: Option<RustAssocKind>,
    rust_trait_impl_types: &BTreeSet<String>,
    rust_trait_impl_files: &BTreeSet<String>,
    include_files: Option<&[String]>,
    root_given: bool,
) -> Result<RenameDiscovery> {
    let def = &index.definitions[target_id];
    let mut candidates = BTreeSet::new();
    let mut importing_target = BTreeSet::new();
    let mut rust_available_mods = BTreeSet::new();
    let mut rust_private_use_mods = BTreeSet::new();
    let mut polyglot_sources = BTreeSet::new();
    let mut polyglot_bare_allowed = BTreeSet::new();
    let mut go_import_path = None;
    let mut go_package = None;
    let mut ts_config = None;
    let mut warnings = Vec::new();
    let mut same_file_only_refs: BTreeSet<String> = BTreeSet::new();
    let mut same_file_only_lang: Option<&'static str> = None;
    candidates.insert(def.location.file.clone());
    polyglot_sources.insert(def.location.file.clone());
    polyglot_bare_allowed.insert(def.location.file.clone());

    for edge in index.incoming(target_id) {
        candidates.insert(edge.location.file.clone());
        if edge.kind == RefKind::Import {
            importing_target.insert(edge.location.file.clone());
        }
        if let Some(from_id) = edge.from {
            candidates.insert(index.definitions[from_id].location.file.clone());
        }
    }

    if def.location.file.ends_with(".rs") {
        if rust_assoc_kind == Some(RustAssocKind::Trait)
            && let Some(owner) = owner_name
        {
            let mut add_if_mentions = |file: &str| {
                if file.ends_with(".rs")
                    && !candidates.contains(file)
                    && Snapshot::open(workspace, file)
                        .is_ok_and(|snap| contains_ident_word(&snap.text, old_name))
                {
                    candidates.insert(file.to_owned());
                }
            };
            if let Some((_, trait_qual)) =
                symbol_short_and_scope(&def.qualified).1.map(|s| (owner, s))
                && let Some(trait_id) = index
                    .definitions
                    .iter()
                    .position(|d| d.kind == "trait" && d.qualified == trait_qual)
            {
                for edge in index.incoming(trait_id) {
                    add_if_mentions(&edge.location.file);
                }
            }
            for file in rust_trait_impl_files {
                add_if_mentions(file);
            }
            if !rust_trait_impl_types.is_empty() {
                for (def_id, d) in index.definitions.iter().enumerate() {
                    if d.location.file.ends_with(".rs")
                        && matches!(d.kind.as_str(), "struct" | "enum" | "union" | "type")
                        && rust_trait_impl_types.contains(symbol_short_and_scope(&d.qualified).0)
                    {
                        add_if_mentions(&d.location.file);
                        for edge in index.incoming(def_id) {
                            add_if_mentions(&edge.location.file);
                        }
                    }
                }
            }
            let crate_name = def.qualified.split("::").next().unwrap_or("");
            let def_crate_prefix = rust_crate_root_prefix(&def.location.file);
            let crate_root_mod = rust_crate_root_mod(&def.location.file, crate_name);
            for rs_file in index.files.keys() {
                if !rs_file.ends_with(".rs") || candidates.contains(rs_file) {
                    continue;
                }
                if !rust_same_crate_file(rs_file, crate_name, def_crate_prefix, &crate_root_mod) {
                    continue;
                }
                if let Ok(snap) = Snapshot::open(workspace, rs_file)
                    && contains_ident_word(&snap.text, old_name)
                    && (contains_ident_word(&snap.text, owner)
                        || rust_trait_impl_types
                            .iter()
                            .any(|ty| contains_ident_word(&snap.text, ty)))
                {
                    candidates.insert(rs_file.clone());
                }
            }
        }
        (rust_available_mods, rust_private_use_mods) = discover_rust_reexport_files(
            workspace,
            index,
            target_id,
            old_name,
            &mut candidates,
            &mut importing_target,
        );
    } else {
        let def_family = index
            .grammar(&def.location.file)
            .or_else(|| Grammar::for_file(&def.location.file))
            .map(Grammar::family);
        let is_member_def = polyglot_class_member(index, def);
        let competing_files: BTreeSet<&str> = index
            .definitions
            .iter()
            .enumerate()
            .filter(|&(id, d)| {
                id != target_id
                    && d.kind != "file"
                    && symbol_short_and_scope(&d.qualified).0 == old_name
                    && def_family.is_none_or(|fam| {
                        index
                            .grammar(&d.location.file)
                            .or_else(|| Grammar::for_file(&d.location.file))
                            .map(Grammar::family)
                            == Some(fam)
                    })
                    // JS/TS, Python and Go reach a class member through its
                    // object, so it never competes with a bare name.
                    && !(matches!(
                        def_family,
                        Some(Grammar::JavaScript | Grammar::Python | Grammar::Go)
                    ) && polyglot_class_member(index, d))
            })
            .map(|(_, d)| d.location.file.as_str())
            .collect();

        let same_family_files: Vec<(String, Grammar)> = def_family
            .map(|fam| {
                index
                    .files
                    .keys()
                    .filter_map(|path| {
                        let g = index.grammar(path).or_else(|| Grammar::for_file(path))?;
                        (g.family() == fam).then(|| (path.clone(), g))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut ts_parser: Option<tree_sitter::Parser> = None;
        let mut ts_lang: Option<Grammar> = None;
        let mut verified_importers = BTreeSet::new();
        verified_importers.insert(def.location.file.clone());

        if def_family == Some(Grammar::Go) {
            go_import_path = go_module_import_path(workspace, &def.location.file);
            go_package = Snapshot::open(workspace, &def.location.file)
                .ok()
                .and_then(|snap| go_package_name(&snap.text));
            let def_dir = Path::new(&def.location.file.replace('\\', "/"))
                .parent()
                .and_then(Path::to_str)
                .unwrap_or("")
                .to_owned();
            let is_exported = old_name.chars().next().is_some_and(char::is_uppercase);

            for (file, grammar) in &same_family_files {
                if file == &def.location.file {
                    continue;
                }
                let Ok(snap) = Snapshot::open(workspace, file) else {
                    continue;
                };
                if !contains_ident_word(&snap.text, old_name) {
                    continue;
                }
                // Any value can carry a method, imported or not: every file that
                // names it is checked, and refused where its receiver is unclear.
                if def.kind == "method"
                    && !file
                        .split('/')
                        .any(|part| matches!(part, "vendor" | "testdata"))
                {
                    candidates.insert(file.clone());
                }
                let file_norm = file.replace('\\', "/");
                let file_dir = Path::new(&file_norm)
                    .parent()
                    .and_then(Path::to_str)
                    .unwrap_or("");
                if file_dir == def_dir
                    && go_package.is_some()
                    && go_package_name(&snap.text) == go_package
                {
                    candidates.insert(file.clone());
                    verified_importers.insert(file.clone());
                    polyglot_bare_allowed.insert(file.clone());
                    continue;
                }
                if (!is_exported && !is_member_def) || !snap.text.contains("import") {
                    continue;
                }
                let env = PolyglotImportEnv {
                    go_import_path: go_import_path.as_deref(),
                    ts_config: None,
                    index: Some(index),
                };
                let status = polyglot_file_import_status(
                    &mut ts_parser,
                    &mut ts_lang,
                    file,
                    *grammar,
                    &snap.text,
                    &def.location.file,
                    old_name,
                    env,
                );
                if status.relevant {
                    if status.wildcard_import
                        && (status.other_wildcard_import || competing_files.contains(file.as_str()))
                    {
                        bail!(
                            "ambiguous dot import of `{old_name}` in {file}: replace dot imports with a named package import before renaming"
                        );
                    }
                    candidates.insert(file.clone());
                    verified_importers.insert(file.clone());
                    if status.direct_import {
                        importing_target.insert(file.clone());
                        polyglot_bare_allowed.insert(file.clone());
                    }
                }
            }
            if !is_member_def {
                candidates.retain(|file| verified_importers.contains(file.as_str()));
                importing_target.retain(|file| candidates.contains(file.as_str()));
            }
        } else if def_family.is_some_and(is_same_file_only_polyglot) {
            let def_grammar = index
                .grammar(&def.location.file)
                .or_else(|| Grammar::for_file(&def.location.file));
            same_file_only_lang = Some(def_grammar.map_or("this language", Grammar::name));
            for (file, grammar) in &same_family_files {
                if file == &def.location.file {
                    continue;
                }
                let referenced = candidates.contains(file)
                    || Snapshot::open(workspace, file).is_ok_and(|snap| {
                        file_has_ts_identifier(
                            &mut ts_parser,
                            &mut ts_lang,
                            *grammar,
                            &snap.text,
                            old_name,
                        )
                    });
                if referenced {
                    same_file_only_refs.insert(file.clone());
                }
            }
            candidates.retain(|file| file == &def.location.file);
            importing_target.retain(|file| file == &def.location.file);
        } else {
            if def_family == Some(Grammar::JavaScript) {
                ts_config = load_js_ts_config(workspace);
            }
            if is_member_def && matches!(def_family, Some(Grammar::JavaScript | Grammar::Python)) {
                // Any value can carry a class/interface member, imported or not:
                // check every same-family file that mentions the member name, and
                // fail closed where a receiver's type cannot be proved.
                for (file, _) in &same_family_files {
                    if file == &def.location.file || candidates.contains(file) {
                        continue;
                    }
                    if let Ok(snap) = Snapshot::open(workspace, file)
                        && contains_ident_word(&snap.text, old_name)
                    {
                        candidates.insert(file.clone());
                    }
                }
            } else {
                let import_env = PolyglotImportEnv {
                    go_import_path: None,
                    ts_config: ts_config.as_ref(),
                    index: Some(index),
                };
                // Include polyglot files that import the definition's file module (or a
                // transitive barrel/package re-export) — via both index edges AND direct
                // same-family import scanning (covering Python `import mod`, `import pkg.mod`,
                // `from pkg import mod`, and non-relative JS/TS imports).
                let mut queue = vec![def.location.file.clone()];
                while let Some(source_file) = queue.pop() {
                    let mut to_check: BTreeSet<String> = BTreeSet::new();
                    if let Some(file_def_id) = index
                        .definitions
                        .iter()
                        .position(|d| d.kind == "file" && d.location.file == source_file)
                    {
                        for edge in index.incoming(file_def_id) {
                            if edge.kind == RefKind::Import {
                                to_check.insert(edge.location.file.clone());
                            }
                        }
                    }
                    if let Some(fam) = def_family
                        && matches!(fam, Grammar::Python | Grammar::JavaScript)
                    {
                        let stem = polyglot_source_stem(&source_file, fam);
                        for (file, _) in &same_family_files {
                            if file == &source_file || to_check.contains(file) {
                                continue;
                            }
                            let Ok(snap) = Snapshot::open(workspace, file) else {
                                continue;
                            };
                            let maybe_imports = match fam {
                                Grammar::Python => {
                                    snap.text.contains("import")
                                        && (stem.is_empty()
                                            || snap.text.contains(&stem)
                                            || snap.text.contains("from ."))
                                }
                                Grammar::JavaScript => {
                                    (snap.text.contains("import")
                                        || snap.text.contains("export")
                                        || snap.text.contains("require"))
                                        && (ts_config.is_some()
                                            || stem.is_empty()
                                            || snap.text.contains(&stem)
                                            || snap.text.contains("\".")
                                            || snap.text.contains("'."))
                                }
                                _ => false,
                            };
                            if maybe_imports {
                                to_check.insert(file.clone());
                            }
                        }
                    }

                    for file in to_check {
                        let Ok(snap) = Snapshot::open(workspace, &file) else {
                            continue;
                        };
                        let Some(grammar) = index
                            .grammar(&file)
                            .or_else(|| Grammar::detect(&file, &snap.text))
                        else {
                            continue;
                        };
                        let status = polyglot_file_import_status(
                            &mut ts_parser,
                            &mut ts_lang,
                            &file,
                            grammar,
                            &snap.text,
                            &source_file,
                            old_name,
                            import_env,
                        );
                        if status.relevant {
                            if status.wildcard_import
                                && (status.other_wildcard_import
                                    || competing_files.contains(file.as_str()))
                            {
                                bail!(
                                    "ambiguous wildcard import of `{old_name}` in {file}: replace wildcard imports with explicit imports before renaming"
                                );
                            }
                            candidates.insert(file.clone());
                            verified_importers.insert(file.clone());
                            if status.direct_import && !competing_files.contains(file.as_str()) {
                                importing_target.insert(file.clone());
                                polyglot_bare_allowed.insert(file.clone());
                            }
                        }
                        if status.reexports && polyglot_sources.insert(file.clone()) {
                            queue.push(file);
                        }
                    }
                }

                let unverified: Vec<String> = candidates
                    .iter()
                    .filter(|file| !verified_importers.contains(file.as_str()))
                    .cloned()
                    .collect();
                for file in unverified {
                    if polyglot_imports_name_from_unrelated_source(
                        &mut ts_parser,
                        &mut ts_lang,
                        workspace,
                        index,
                        &file,
                        &polyglot_sources,
                        old_name,
                        import_env,
                    ) {
                        candidates.remove(&file);
                        importing_target.remove(&file);
                    } else {
                        polyglot_bare_allowed.insert(file);
                    }
                }
            }
        }
    }

    let mut filter_matches_other_ref = false;
    let mut filter_allows_only_def = false;
    if let Some(filters) = include_files {
        let target_lang = rename_lang_for_file(index, workspace, &def.location.file);
        let mut normalized = Vec::with_capacity(filters.len());
        for raw in filters {
            normalized.push(normalize_rename_filter(workspace, raw, root_given)?);
        }
        let whole_workspace = normalized
            .iter()
            .any(|entry| matches!(entry, RenameFilter::WholeWorkspace));
        let filter_matches = |file: &str| {
            whole_workspace
                || normalized.iter().any(|entry| match entry {
                    RenameFilter::WholeWorkspace => true,
                    RenameFilter::Path(prefix) => {
                        file == prefix
                            || file
                                .strip_prefix(prefix.as_str())
                                .is_some_and(|rest| rest.starts_with('/'))
                    }
                })
        };
        if !whole_workspace {
            candidates.retain(|file| filter_matches(file));
        }
        filter_matches_other_ref = same_file_only_refs.iter().any(|file| filter_matches(file));
        filter_allows_only_def = !whole_workspace
            && !filter_matches_other_ref
            && normalized.iter().all(|entry| match entry {
                RenameFilter::WholeWorkspace => false,
                RenameFilter::Path(p) => p == &def.location.file,
            });
        for entry in &normalized {
            let RenameFilter::Path(path_str) = entry else {
                continue;
            };
            if workspace
                .source_path(path_str)
                .is_ok_and(|path| path.is_file())
            {
                let entry_lang = rename_lang_for_file(index, workspace, path_str);
                ensure!(
                    entry_lang.is_some() && entry_lang == target_lang,
                    "--file `{path_str}` is not in the same language family as `{}` ({})",
                    def.qualified,
                    def.location.file
                );
                if same_file_only_lang.is_some() && path_str != &def.location.file {
                    filter_matches_other_ref = true;
                }
                if candidates.insert(path_str.clone()) {
                    polyglot_bare_allowed.insert(path_str.clone());
                }
            }
        }
    }

    if let Some(lang_name) = same_file_only_lang
        && !same_file_only_refs.is_empty()
    {
        let shown: Vec<&str> = same_file_only_refs
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        let more = same_file_only_refs.len().saturating_sub(shown.len());
        let listed = if more > 0 {
            format!("{} and {more} more", shown.join(", "))
        } else {
            shown.join(", ")
        };
        if include_files.is_none() || filter_matches_other_ref || !filter_allows_only_def {
            bail!(
                "cross-file rename of `{}` ({lang_name}) cannot be soundly resolved: `{old_name}` is also referenced in {listed} (cross-file package/import/overload resolution is not supported for {lang_name}); pass --file {} for a same-file rename or update cross-file callers manually",
                def.qualified,
                def.location.file
            );
        }
        warnings.push(format!(
            "other workspace file(s) also reference `{old_name}` outside --file scope: {listed}; update them manually"
        ));
    }

    Ok(RenameDiscovery {
        candidates,
        importing_target,
        rust_available_mods,
        rust_private_use_mods,
        polyglot_sources,
        polyglot_bare_allowed,
        go_import_path,
        go_package,
        ts_config,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn check_rename_collisions(
    workspace: &Workspace,
    index: &Index,
    target_id: usize,
    scope: Option<&str>,
    new_name: &str,
    candidate_files: &BTreeSet<String>,
    importing_target: &BTreeSet<String>,
    polyglot_sources: &BTreeSet<String>,
    go_package: Option<&str>,
) -> Result<()> {
    let def = &index.definitions[target_id];
    let def_go_dir = go_package.map(|_| go_dir(&def.location.file));
    let def_is_go_top_level = go_package.is_some()
        && !matches!(def.kind.as_str(), "method" | "field" | "variant")
        && scope == Some(def.location.file.as_str());
    let expected_qualified = scope.map_or_else(
        || new_name.to_owned(),
        |prefix| format!("{prefix}::{new_name}"),
    );

    for (other_id, other) in index.definitions.iter().enumerate() {
        if other_id == target_id || other.kind == "file" {
            continue;
        }
        if other.qualified == expected_qualified {
            bail!(
                "name collision: `{new_name}` already exists as `{}` at {}",
                other.qualified,
                other.location
            );
        }
        let (other_short, other_scope) = symbol_short_and_scope(&other.qualified);
        if other_short != new_name {
            continue;
        }
        if other.location.file == def.location.file && other_scope == scope {
            bail!(
                "name collision: `{new_name}` is already defined in {} at {}",
                other.location.file,
                other.location
            );
        }
        if def_is_go_top_level
            && other.location.file.ends_with(".go")
            && !matches!(other.kind.as_str(), "method" | "field" | "variant")
            && other_scope == Some(other.location.file.as_str())
            && def_go_dir.as_deref() == Some(go_dir(&other.location.file).as_str())
            && Snapshot::open(workspace, &other.location.file)
                .ok()
                .and_then(|snap| go_package_name(&snap.text))
                .as_deref()
                == go_package
        {
            bail!(
                "name collision: `{new_name}` is already defined in Go package `{}` at {}",
                go_package.unwrap_or_default(),
                other.location
            );
        }
        if candidate_files.contains(&other.location.file)
            && importing_target.contains(&other.location.file)
        {
            let file_level = if other.location.file.ends_with(".rs") {
                !matches!(other.kind.as_str(), "method" | "field" | "variant")
            } else {
                other_scope == Some(other.location.file.as_str())
            };
            let aliasable_polyglot_consumer = !other.location.file.ends_with(".rs")
                && !polyglot_sources.contains(&other.location.file)
                && matches!(
                    index
                        .grammar(&other.location.file)
                        .or_else(|| Grammar::for_file(&other.location.file))
                        .map(Grammar::family),
                    Some(Grammar::JavaScript | Grammar::Python)
                );
            if file_level && !aliasable_polyglot_consumer {
                bail!(
                    "name collision: `{new_name}` is already defined at {} and would conflict with renamed import in {}",
                    other.location,
                    other.location.file
                );
            }
        }
    }
    Ok(())
}

fn make_rename_span(
    snap: &Snapshot,
    bytes: Range<usize>,
    replacement: Option<String>,
) -> RenameSpan {
    let line = snap.line(bytes.start);
    let line_idx = line.saturating_sub(1);
    let line_start = snap.lines.get(line_idx).copied().unwrap_or(0);
    let line_end = snap
        .lines
        .get(line_idx + 1)
        .copied()
        .unwrap_or(snap.text.len());
    let column = snap
        .text
        .get(line_start..bytes.start)
        .map_or(1, |prefix| prefix.chars().count() + 1);
    let raw_line = snap
        .text
        .get(line_start..line_end)
        .unwrap_or_default()
        .trim_end_matches(['\n', '\r']);
    RenameSpan {
        bytes,
        line,
        column,
        snippet: clipped(raw_line, 120),
        replacement,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RustPathRole {
    Value,
    Type,
    Trait,
    Struct,
    Macro,
    Module,
}

#[derive(Clone)]
enum RustLocalType {
    Named(String),
    BoundToOwner,
    UnknownGenericOrWrapper,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiverMatch {
    ConfirmedMatch,
    ConfirmedOther,
    Unknown,
}

fn rust_type_tail_path(ty: &syn::Type) -> Option<&syn::Path> {
    match ty {
        syn::Type::Path(tp) if tp.qself.is_none() => Some(&tp.path),
        syn::Type::Reference(r) => rust_type_tail_path(&r.elem),
        syn::Type::Paren(p) => rust_type_tail_path(&p.elem),
        syn::Type::Group(g) => rust_type_tail_path(&g.elem),
        _ => None,
    }
}

fn rust_type_tail_ident(ty: &syn::Type) -> Option<String> {
    rust_type_tail_path(ty)?
        .segments
        .last()
        .map(|seg| RustRenameVisitor::clean_ident(&seg.ident))
}

fn rust_type_mentions_ident(ty: &syn::Type, target: &str) -> bool {
    match ty {
        syn::Type::Path(tp) => {
            tp.path.segments.iter().any(|seg| {
                RustRenameVisitor::clean_ident(&seg.ident) == target
                    || match &seg.arguments {
                        syn::PathArguments::AngleBracketed(ab) => ab.args.iter().any(|arg| {
                            matches!(arg, syn::GenericArgument::Type(inner) if rust_type_mentions_ident(inner, target))
                        }),
                        syn::PathArguments::Parenthesized(p) => {
                            p.inputs.iter().any(|inner| rust_type_mentions_ident(inner, target))
                                || matches!(&p.output, syn::ReturnType::Type(_, ret) if rust_type_mentions_ident(ret, target))
                        }
                        syn::PathArguments::None => false,
                    }
            })
        }
        syn::Type::Reference(r) => rust_type_mentions_ident(&r.elem, target),
        syn::Type::Paren(p) => rust_type_mentions_ident(&p.elem, target),
        syn::Type::Group(g) => rust_type_mentions_ident(&g.elem, target),
        syn::Type::Slice(s) => rust_type_mentions_ident(&s.elem, target),
        syn::Type::Array(a) => rust_type_mentions_ident(&a.elem, target),
        syn::Type::Tuple(t) => t
            .elems
            .iter()
            .any(|inner| rust_type_mentions_ident(inner, target)),
        _ => false,
    }
}

fn use_tree_aliases_to_name(
    tree: &syn::UseTree,
    old_name: &str,
    parent_ident: Option<&str>,
) -> bool {
    match tree {
        syn::UseTree::Path(part) => {
            let seg = RustRenameVisitor::clean_ident(&part.ident);
            use_tree_aliases_to_name(&part.tree, old_name, Some(seg.as_str()))
        }
        syn::UseTree::Group(group) => group
            .items
            .iter()
            .any(|item| use_tree_aliases_to_name(item, old_name, parent_ident)),
        syn::UseTree::Rename(rename) => {
            let orig = RustRenameVisitor::clean_ident(&rename.ident);
            let alias = RustRenameVisitor::clean_ident(&rename.rename);
            if alias != old_name {
                return false;
            }
            if orig == "self" {
                parent_ident != Some(old_name)
            } else {
                orig != old_name
            }
        }
        syn::UseTree::Name(_) | syn::UseTree::Glob(_) => false,
    }
}

fn items_have_alias_shadow(items: &[syn::Item], old_name: &str) -> bool {
    items.iter().any(|item| {
        matches!(item, syn::Item::Use(u) if use_tree_aliases_to_name(&u.tree, old_name, None))
    })
}

fn stmts_have_item_shadow(stmts: &[syn::Stmt], old_name: &str) -> (bool, bool) {
    let mut alias = false;
    let mut value_item = false;
    for stmt in stmts {
        let syn::Stmt::Item(item) = stmt else {
            continue;
        };
        match item {
            syn::Item::Use(u) if use_tree_aliases_to_name(&u.tree, old_name, None) => {
                alias = true;
            }
            syn::Item::Fn(f) if RustRenameVisitor::clean_ident(&f.sig.ident) == old_name => {
                value_item = true;
            }
            syn::Item::Const(c) if RustRenameVisitor::clean_ident(&c.ident) == old_name => {
                value_item = true;
            }
            syn::Item::Static(s) if RustRenameVisitor::clean_ident(&s.ident) == old_name => {
                value_item = true;
            }
            _ => {}
        }
    }
    (alias, value_item)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RustAssocKind {
    Inherent,
    Trait,
}

fn classify_rust_assoc_def(
    workspace: &Workspace,
    def: &justless_graph::index::Definition,
    old_name: &str,
) -> Result<Option<RustAssocKind>> {
    let Ok(snap) = Snapshot::open(workspace, &def.location.file) else {
        return Ok(None);
    };
    let Ok(ast) = justless_syntax::rust_syntax::parse_file(&snap.text) else {
        return Ok(None);
    };
    fn hit(id: Option<&syn::Ident>, old_name: &str, def_line: usize) -> bool {
        id.is_some_and(|i| {
            RustRenameVisitor::clean_ident(i) == old_name && i.span().start().line == def_line
        })
    }
    fn find_in_items(
        items: &[syn::Item],
        def_line: usize,
        def_kind: &str,
        old_name: &str,
    ) -> Result<Option<RustAssocKind>> {
        for item in items {
            match item {
                syn::Item::Trait(t)
                    if t.items.iter().any(|ti| {
                        hit(
                            match (def_kind, ti) {
                                ("method", syn::TraitItem::Fn(f)) => Some(&f.sig.ident),
                                ("associated type", syn::TraitItem::Type(ty)) => Some(&ty.ident),
                                ("associated constant", syn::TraitItem::Const(c)) => Some(&c.ident),
                                _ => None,
                            },
                            old_name,
                            def_line,
                        )
                    }) =>
                {
                    return Ok(Some(RustAssocKind::Trait));
                }
                syn::Item::Impl(imp)
                    if imp.items.iter().any(|ii| {
                        hit(
                            match (def_kind, ii) {
                                ("method", syn::ImplItem::Fn(f)) => Some(&f.sig.ident),
                                ("associated type", syn::ImplItem::Type(ty)) => Some(&ty.ident),
                                ("associated constant", syn::ImplItem::Const(c)) => Some(&c.ident),
                                _ => None,
                            },
                            old_name,
                            def_line,
                        )
                    }) =>
                {
                    if let Some((_, trait_path, _)) = &imp.trait_ {
                        let trait_name = trait_path
                            .segments
                            .last()
                            .map(|seg| RustRenameVisitor::clean_ident(&seg.ident))
                            .unwrap_or_else(|| "Trait".to_owned());
                        bail!(
                            "cannot rename trait implementation {def_kind} `{old_name}` directly; rename `{trait_name}::{old_name}` on the trait definition instead"
                        );
                    }
                    return Ok(Some(RustAssocKind::Inherent));
                }
                syn::Item::Mod(m) => {
                    if let Some((_, inner)) = &m.content
                        && let Some(found) = find_in_items(inner, def_line, def_kind, old_name)?
                    {
                        return Ok(Some(found));
                    }
                }
                _ => {}
            }
        }
        Ok(None)
    }
    find_in_items(&ast.items, def.declaration, &def.kind, old_name)
}

#[allow(clippy::too_many_arguments)]
fn collect_rust_trait_impl_items(
    items: &[syn::Item],
    owner: &str,
    old_name: &str,
    file_crate: &str,
    file_crate_root_mod: &[String],
    cur_mod: &mut Vec<String>,
    assoc_scope: Option<&RustTargetScope>,
    skip_trait_impls: bool,
    inherent: &mut BTreeSet<String>,
    trait_impls: &mut BTreeSet<String>,
) -> bool {
    let mut found_trait_impl = false;
    let defines_owner_trait = items.iter().any(
        |it| matches!(it, syn::Item::Trait(t) if RustRenameVisitor::clean_ident(&t.ident) == owner),
    );
    let competing_here = skip_trait_impls
        || assoc_scope.is_some_and(|scope| {
            let cur_id = RustModId {
                crate_name: file_crate.to_owned(),
                path: cur_mod.clone(),
            };
            scope.competing_mods.contains(&cur_id)
                || (defines_owner_trait && cur_id != scope.def_mod)
        });
    let bare_imports_competing = !competing_here
        && assoc_scope.is_some_and(|scope| {
            if !scope.has_competing() {
                return false;
            }
            let mut uses = Vec::new();
            let mut m = cur_mod.clone();
            collect_rust_uses_in_items(items, &mut m, &mut uses);
            uses.iter().any(|u| {
                u.current_mod == *cur_mod
                    && !u.is_renamed
                    && u.leaf.as_deref() == Some(owner)
                    && resolve_rust_use_mod(
                        file_crate,
                        &u.current_mod,
                        file_crate_root_mod,
                        &scope.known_crates,
                        &u.prefix,
                    )
                    .is_some_and(|resolved| scope.competing_mods.contains(&resolved))
            })
        });
    for item in items {
        match item {
            syn::Item::Impl(imp) => {
                let Some(ty_name) = rust_type_tail_ident(&imp.self_ty) else {
                    continue;
                };
                if imp
                    .generics
                    .type_params()
                    .any(|tp| RustRenameVisitor::clean_ident(&tp.ident) == ty_name)
                {
                    continue;
                }
                if let Some((_, trait_path, _)) = &imp.trait_ {
                    if !competing_here
                        && trait_path
                            .segments
                            .last()
                            .is_some_and(|seg| RustRenameVisitor::clean_ident(&seg.ident) == owner)
                    {
                        let targets_competing = if trait_path.segments.len() >= 2 {
                            assoc_scope.is_some_and(|scope| {
                                let prefix: Vec<String> = trait_path
                                    .segments
                                    .iter()
                                    .take(trait_path.segments.len() - 1)
                                    .map(|seg| RustRenameVisitor::clean_ident(&seg.ident))
                                    .collect();
                                resolve_rust_use_mod(
                                    file_crate,
                                    cur_mod,
                                    file_crate_root_mod,
                                    &scope.known_crates,
                                    &prefix,
                                )
                                .is_some_and(|resolved| scope.competing_mods.contains(&resolved))
                            })
                        } else {
                            bare_imports_competing
                        };
                        if !targets_competing {
                            trait_impls.insert(ty_name);
                            found_trait_impl = true;
                        }
                    }
                } else if imp.items.iter().any(|ii| {
                    match ii {
                        syn::ImplItem::Fn(f) => Some(&f.sig.ident),
                        syn::ImplItem::Const(c) => Some(&c.ident),
                        syn::ImplItem::Type(t) => Some(&t.ident),
                        _ => None,
                    }
                    .is_some_and(|id| RustRenameVisitor::clean_ident(id) == old_name)
                }) {
                    inherent.insert(ty_name);
                }
            }
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    cur_mod.push(RustRenameVisitor::clean_ident(&m.ident));
                    let child_skip = competing_here
                        || (assoc_scope.is_none()
                            && inner.iter().any(|it| {
                                matches!(it, syn::Item::Trait(t) if RustRenameVisitor::clean_ident(&t.ident) == owner)
                            }));
                    if collect_rust_trait_impl_items(
                        inner,
                        owner,
                        old_name,
                        file_crate,
                        file_crate_root_mod,
                        cur_mod,
                        assoc_scope,
                        child_skip,
                        inherent,
                        trait_impls,
                    ) {
                        found_trait_impl = true;
                    }
                    cur_mod.pop();
                }
            }
            _ => {}
        }
    }
    found_trait_impl
}

/// Pre-collects workspace `(trait_impl_types, trait_impl_files)` for a Rust
/// trait associated item rename (including integration tests and downstream
/// crates implementing the trait), subtracting every type with an inherent item
/// of the same name so inherent calls like `s.load()` or `S::load(s)` are
/// never silently redirected to the trait.
fn collect_workspace_rust_trait_impl_types(
    workspace: &Workspace,
    index: &Index,
    def_file: &str,
    def_qualified: &str,
    owner: &str,
    old_name: &str,
    assoc_scope: Option<&RustTargetScope>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let crate_name = assoc_scope
        .map(|s| s.crate_name.as_str())
        .unwrap_or_else(|| def_qualified.split("::").next().unwrap_or(""));
    let def_crate_prefix = assoc_scope
        .map(|s| s.def_crate_prefix.as_str())
        .unwrap_or_else(|| rust_crate_root_prefix(def_file));
    let crate_root_mod = assoc_scope
        .map(|s| s.crate_root_mod.clone())
        .unwrap_or_else(|| rust_crate_root_mod(def_file, crate_name));

    let mut inherent = BTreeSet::new();
    let mut trait_impls = BTreeSet::new();
    let mut impl_files = BTreeSet::new();

    for file in index.files.keys() {
        if !file.ends_with(".rs") {
            continue;
        }
        let same_crate = file == def_file
            || rust_same_crate_file(file, crate_name, def_crate_prefix, &crate_root_mod);
        let Ok(snap) = Snapshot::open(workspace, file) else {
            continue;
        };
        if !snap.text.contains("impl") {
            continue;
        }
        if same_crate {
            if !contains_ident_word(&snap.text, owner) && !contains_ident_word(&snap.text, old_name)
            {
                continue;
            }
        } else if !contains_ident_word(&snap.text, owner) {
            continue;
        }
        let Ok(ast) = justless_syntax::rust_syntax::parse_file(&snap.text) else {
            continue;
        };
        let (file_crate, file_crate_root_mod, mut cur_mod) = if same_crate {
            (
                crate_name.to_owned(),
                crate_root_mod.clone(),
                rust_file_mod_in_crate(file, crate_name),
            )
        } else if let Some(scope) = assoc_scope {
            let (fc, _, froot, fmod) = rust_file_crate_info(
                index,
                Some(&ast),
                file,
                &scope.crate_name,
                &scope.crate_root_mod,
                &scope.crate_by_prefix,
            );
            (fc, froot, fmod)
        } else {
            (
                crate_name.to_owned(),
                crate_root_mod.clone(),
                rust_file_mod_in_crate(file, crate_name),
            )
        };
        if collect_rust_trait_impl_items(
            &ast.items,
            owner,
            old_name,
            &file_crate,
            &file_crate_root_mod,
            &mut cur_mod,
            assoc_scope,
            false,
            &mut inherent,
            &mut trait_impls,
        ) {
            impl_files.insert(file.clone());
        }
    }

    let effective: BTreeSet<String> = trait_impls.difference(&inherent).cloned().collect();
    (effective, impl_files)
}

fn rust_kinds_compete(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let is_value = |k: &str| matches!(k, "function" | "constant" | "static" | "struct" | "type");
    let is_type = |k: &str| {
        matches!(
            k,
            "struct" | "enum" | "union" | "trait" | "trait alias" | "type" | "module" | "mod"
        )
    };
    (is_value(a) && is_value(b)) || (is_type(a) && is_type(b))
}

fn is_nested_in_rust_fn(index: &Index, def_id: usize) -> bool {
    let mut cur = index.definitions[def_id].qualified.as_str();
    while let Some((prefix, _)) = cur.rsplit_once("::") {
        if index.definitions.iter().any(|d| {
            d.qualified == prefix
                && d.location.file.ends_with(".rs")
                && matches!(d.kind.as_str(), "function" | "method")
        }) {
            return true;
        }
        cur = prefix;
    }
    false
}

struct RustTargetScope {
    item_name: String,
    item_kind: String,
    crate_name: String,
    def_crate_prefix: String,
    crate_root_mod: Vec<String>,
    def_mod: RustModId,
    available_mods: BTreeSet<RustModId>,
    private_use_mods: BTreeSet<RustModId>,
    competing_mods: BTreeSet<RustModId>,
    known_crates: BTreeSet<String>,
    crate_by_prefix: BTreeMap<String, String>,
    competing_summary: Option<String>,
}

impl RustTargetScope {
    fn has_competing(&self) -> bool {
        self.competing_summary.is_some()
    }
}

fn build_rust_target_scope(
    index: &Index,
    target_id: usize,
    old_name: &str,
    mut available_mods: BTreeSet<RustModId>,
    private_use_mods: BTreeSet<RustModId>,
) -> Option<RustTargetScope> {
    let def = &index.definitions[target_id];
    if matches!(
        def.kind.as_str(),
        "method" | "associated constant" | "associated type" | "field" | "variant"
    ) || is_nested_in_rust_fn(index, target_id)
    {
        return None;
    }
    let parts: Vec<&str> = def.qualified.split("::").collect();
    let crate_name = (*parts.first()?).to_owned();
    let crate_root_mod = rust_crate_root_mod(&def.location.file, &crate_name);
    let raw_def_mod: Vec<String> = if parts.len() >= 2 {
        parts[1..parts.len() - 1]
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let def_mod = RustModId {
        crate_name: crate_name.clone(),
        path: rust_normalize_index_mod(&def.location.file, &crate_name, &raw_def_mod),
    };
    available_mods.insert(def_mod.clone());
    let (mut known_crates, crate_by_prefix) = collect_workspace_rust_crates(index);
    if crate_name != "crate" {
        known_crates.insert(crate_name.clone());
    }

    let mut competing_mods = BTreeSet::new();
    let mut competing_labels = Vec::new();
    for (other_id, other) in index.definitions.iter().enumerate() {
        if other_id == target_id
            || !other.location.file.ends_with(".rs")
            || other.qualified == def.qualified
            || matches!(
                other.kind.as_str(),
                "method" | "associated constant" | "associated type" | "field" | "variant"
            )
            || !rust_kinds_compete(&def.kind, &other.kind)
        {
            continue;
        }
        let (other_short, _) = symbol_short_and_scope(&other.qualified);
        if other_short != old_name || is_nested_in_rust_fn(index, other_id) {
            continue;
        }
        let other_parts: Vec<&str> = other.qualified.split("::").collect();
        if let Some(&other_crate) = other_parts.first()
            && other_parts.len() >= 2
        {
            let raw_other: Vec<String> = other_parts[1..other_parts.len() - 1]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            competing_mods.insert(RustModId {
                crate_name: other_crate.to_owned(),
                path: rust_normalize_index_mod(&other.location.file, other_crate, &raw_other),
            });
        }
        if competing_labels.len() < 4 {
            competing_labels.push(format!(
                "{} at {}:{}",
                other.qualified, other.location.file, other.declaration
            ));
        }
    }
    let competing_summary = (!competing_labels.is_empty()).then(|| competing_labels.join(", "));
    Some(RustTargetScope {
        item_name: old_name.to_owned(),
        item_kind: def.kind.clone(),
        crate_name,
        def_crate_prefix: rust_crate_root_prefix(&def.location.file).to_owned(),
        crate_root_mod,
        def_mod,
        available_mods,
        private_use_mods,
        competing_mods,
        known_crates,
        crate_by_prefix,
        competing_summary,
    })
}

fn rust_normalize_rel_mod(parts: &[&str], file: &str, crate_name: &str) -> Vec<String> {
    let mut clean: Vec<String> = Vec::with_capacity(parts.len());
    for &seg in parts {
        match seg {
            "self" => {}
            "super" => {
                clean.pop();
            }
            "crate" => clean.clear(),
            other => clean.push(other.to_owned()),
        }
    }
    rust_normalize_index_mod(file, crate_name, &clean)
}

/// Builds a module-qualified scope for the owner type or trait of a Rust
/// associated item (`a::Foo::load` vs `b::Foo::load`, `a::Loader::load`).
fn build_rust_assoc_scope(
    workspace: &Workspace,
    index: &Index,
    target_id: usize,
    owner_name: &str,
    old_name: &str,
    assoc_kind: RustAssocKind,
) -> Option<RustTargetScope> {
    let def = &index.definitions[target_id];
    let parts: Vec<&str> = def.qualified.split("::").collect();
    if parts.len() < 3 {
        return None;
    }
    let crate_name = parts[0].to_owned();
    let crate_root_mod = rust_crate_root_mod(&def.location.file, &crate_name);
    let def_crate_prefix = rust_crate_root_prefix(&def.location.file).to_owned();
    let (mut known_crates, crate_by_prefix) = collect_workspace_rust_crates(index);
    if crate_name != "crate" {
        known_crates.insert(crate_name.clone());
    }
    let raw_owner_mod =
        rust_normalize_rel_mod(&parts[1..parts.len() - 2], &def.location.file, &crate_name);
    let owner_kind_matches = |k: &str| match assoc_kind {
        RustAssocKind::Trait => matches!(k, "trait" | "trait alias"),
        RustAssocKind::Inherent => matches!(k, "struct" | "enum" | "union" | "type"),
    };
    let find_owner_def = |target_mod: &RustModId| -> Option<usize> {
        index.definitions.iter().enumerate().find_map(|(id, d)| {
            if !d.location.file.ends_with(".rs") || !owner_kind_matches(&d.kind) {
                return None;
            }
            let (short, _) = symbol_short_and_scope(&d.qualified);
            if short != owner_name {
                return None;
            }
            let dp: Vec<&str> = d.qualified.split("::").collect();
            if dp.first().copied() != Some(target_mod.crate_name.as_str()) || dp.len() < 2 {
                return None;
            }
            let dmod = rust_normalize_rel_mod(
                &dp[1..dp.len() - 1],
                &d.location.file,
                &target_mod.crate_name,
            );
            (dmod == target_mod.path).then_some(id)
        })
    };

    let mut owner_mod = RustModId {
        crate_name: crate_name.clone(),
        path: raw_owner_mod.clone(),
    };
    let mut owner_def_id = find_owner_def(&owner_mod);
    if owner_def_id.is_none()
        && let Ok(snap) = Snapshot::open(workspace, &def.location.file)
        && let Ok(ast) = justless_syntax::rust_syntax::parse_file(&snap.text)
    {
        let mut fmod = rust_file_mod_in_crate(&def.location.file, &crate_name);
        let mut uses = Vec::new();
        collect_rust_uses_in_items(&ast.items, &mut fmod, &mut uses);
        for entry in uses {
            if entry.current_mod == raw_owner_mod
                && !entry.is_renamed
                && entry.leaf.as_deref() == Some(owner_name)
                && let Some(resolved) = resolve_rust_use_mod(
                    &crate_name,
                    &entry.current_mod,
                    &crate_root_mod,
                    &known_crates,
                    &entry.prefix,
                )
            {
                owner_mod = resolved;
                owner_def_id = find_owner_def(&owner_mod);
                break;
            }
        }
    }

    let (mut available_mods, private_use_mods) = if let Some(oid) = owner_def_id {
        let mut cands = BTreeSet::new();
        let mut imps = BTreeSet::new();
        discover_rust_reexport_files(workspace, index, oid, owner_name, &mut cands, &mut imps)
    } else {
        (BTreeSet::new(), BTreeSet::new())
    };
    available_mods.insert(owner_mod.clone());

    let scope_kind = match assoc_kind {
        RustAssocKind::Trait => "trait",
        RustAssocKind::Inherent => "enum",
    };
    let mut competing_mods = BTreeSet::new();
    let mut competing_labels = Vec::new();
    for (other_id, other) in index.definitions.iter().enumerate() {
        if !other.location.file.ends_with(".rs") || Some(other_id) == owner_def_id {
            continue;
        }
        let op: Vec<&str> = other.qualified.split("::").collect();
        let Some(&other_crate) = op.first() else {
            continue;
        };
        if other_crate != crate_name.as_str() {
            continue;
        }
        let (other_short, _) = symbol_short_and_scope(&other.qualified);
        let other_mod_opt = if other_short == owner_name
            && rust_kinds_compete(scope_kind, &other.kind)
            && !matches!(
                other.kind.as_str(),
                "method" | "associated constant" | "associated type" | "field" | "variant"
            )
            && op.len() >= 2
        {
            Some(RustModId {
                crate_name: other_crate.to_owned(),
                path: rust_normalize_rel_mod(
                    &op[1..op.len() - 1],
                    &other.location.file,
                    other_crate,
                ),
            })
        } else if other_id != target_id
            && other_short == old_name
            && other.kind == def.kind
            && op.len() >= 3
            && op[op.len() - 2] == owner_name
        {
            Some(RustModId {
                crate_name: other_crate.to_owned(),
                path: rust_normalize_rel_mod(
                    &op[1..op.len() - 2],
                    &other.location.file,
                    other_crate,
                ),
            })
        } else {
            None
        };
        if let Some(omod) = other_mod_opt
            && omod != owner_mod
            && !available_mods.contains(&omod)
        {
            competing_mods.insert(omod);
            if competing_labels.len() < 4 {
                competing_labels.push(format!(
                    "{} at {}:{}",
                    other.qualified, other.location.file, other.declaration
                ));
            }
        }
    }
    let competing_summary = (!competing_labels.is_empty()).then(|| competing_labels.join(", "));
    Some(RustTargetScope {
        item_name: owner_name.to_owned(),
        item_kind: scope_kind.to_owned(),
        crate_name: owner_mod.crate_name.clone(),
        def_crate_prefix,
        crate_root_mod,
        def_mod: owner_mod,
        available_mods,
        private_use_mods,
        competing_mods,
        known_crates,
        crate_by_prefix,
        competing_summary,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RustModMatch {
    Target,
    Other,
    Ambiguous,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RustBareBinding {
    Target,
    Other,
    Ambiguous,
    Unknown,
}

#[derive(Clone)]
struct RustScopeFrame {
    mod_path: Option<RustModId>,
    /// Explicit (non-glob) `mod` and `use` module bindings in this scope.
    mod_bindings: BTreeMap<String, Option<RustModId>>,
    /// Module bindings inherited through glob imports (e.g. `use super::*;`);
    /// shadowed by any explicit entry in `mod_bindings`.
    glob_mod_bindings: BTreeMap<String, Option<RustModId>>,
    /// Resolved module paths glob-imported into this scope (including transitive
    /// parent globs from inline `use super::*;`), used to resolve submodules of
    /// glob-imported modules across file boundaries.
    glob_mods: Vec<RustModId>,
    bare_binding: RustBareBinding,
    /// For `def_kind == "variant"`, whether bare `old_name` is imported in
    /// this scope from the target enum (`use Enum::Variant` or `use Enum::*`).
    bare_variant_binding: RustBareBinding,
    has_unknown_glob: bool,
}

struct RustRenameVisitor<'a> {
    file: &'a str,
    text: &'a str,
    offset: usize,
    old_name: &'a str,
    new_name: &'a str,
    def_kind: &'a str,
    owner_name: Option<&'a str>,
    assoc_kind: Option<RustAssocKind>,
    has_competing_method: bool,
    target_scope: Option<&'a RustTargetScope>,
    assoc_scope: Option<&'a RustTargetScope>,
    file_crate: String,
    file_crate_prefix: String,
    file_crate_root_mod: Vec<String>,
    current_mod: Vec<String>,
    scope_frames: Vec<RustScopeFrame>,
    require_raw: bool,
    locals: Vec<(String, Option<RustLocalType>)>,
    scope_starts: Vec<usize>,
    locals_floor: usize,
    pending_pat_type: Option<RustLocalType>,
    type_params: Vec<(String, bool)>,
    type_param_starts: Vec<usize>,
    trait_impl_types: &'a BTreeSet<String>,
    item_shadows: Vec<(bool, bool)>,
    in_block: bool,
    in_matching_owner: bool,
    in_matching_struct_expr: bool,
    in_matching_struct_pat: bool,
    assoc_owner_matches: bool,
    in_match_pat: bool,
    /// The fields of the owner struct when this file defines it once, by name
    /// or tuple index, so a method call on `self.field` knows its receiver.
    owner_fields: BTreeMap<String, syn::Type>,
    spans: Vec<(Range<usize>, Option<String>)>,
    error: Option<anyhow::Error>,
}

impl<'a> RustRenameVisitor<'a> {
    fn active_scope(&self) -> Option<&'a RustTargetScope> {
        self.target_scope.or(self.assoc_scope)
    }

    fn is_module(&self) -> bool {
        matches!(self.def_kind, "mod" | "module")
    }

    fn is_method(&self) -> bool {
        self.def_kind == "method"
    }

    fn is_field(&self) -> bool {
        self.def_kind == "field"
    }

    fn is_associated_item(&self) -> bool {
        matches!(
            self.def_kind,
            "method" | "associated constant" | "associated type"
        )
    }

    fn is_type_like(&self) -> bool {
        matches!(
            self.def_kind,
            "struct" | "enum" | "union" | "trait" | "trait alias" | "type"
        )
    }

    fn clean_ident(ident: &syn::Ident) -> String {
        let s = ident.to_string();
        s.strip_prefix("r#").unwrap_or(&s).to_owned()
    }

    fn push_scope(&mut self) {
        self.scope_starts.push(self.locals.len());
    }

    fn pop_scope(&mut self) {
        if let Some(start) = self.scope_starts.pop() {
            self.locals.truncate(start);
        }
    }

    fn bounds_match_owner(
        &self,
        bounds: &syn::punctuated::Punctuated<syn::TypeParamBound, syn::Token![+]>,
    ) -> bool {
        self.assoc_kind != Some(RustAssocKind::Inherent)
            && bounds.iter().any(|b| {
                matches!(b, syn::TypeParamBound::Trait(tb) if self.path_matches_owner(&tb.path))
            })
    }

    fn push_type_params(&mut self, generics: &syn::Generics) {
        self.type_param_starts.push(self.type_params.len());
        if self.owner_name.is_none() && !self.is_type_like() {
            return;
        }
        let start = self.type_params.len();
        for param in &generics.params {
            if let syn::GenericParam::Type(tp) = param {
                let matched = self.owner_name.is_some() && self.bounds_match_owner(&tp.bounds);
                self.type_params
                    .push((Self::clean_ident(&tp.ident), matched));
            }
        }
        if self.owner_name.is_none() {
            return;
        }
        if let Some(where_clause) = &generics.where_clause {
            for pred in &where_clause.predicates {
                if let syn::WherePredicate::Type(pt) = pred
                    && self.bounds_match_owner(&pt.bounds)
                    && let Some(name) = rust_type_tail_ident(&pt.bounded_ty)
                {
                    for (tp_name, matches) in &mut self.type_params[start..] {
                        if *tp_name == name {
                            *matches = true;
                        }
                    }
                }
            }
        }
    }

    fn pop_type_params(&mut self) {
        if let Some(start) = self.type_param_starts.pop() {
            self.type_params.truncate(start);
        }
    }

    fn bind_local(&mut self, ident: &syn::Ident, ty: Option<RustLocalType>) {
        self.locals.push((Self::clean_ident(ident), ty));
    }

    fn is_shadowed_local(&self) -> bool {
        self.locals[self.locals_floor..]
            .iter()
            .any(|(name, _)| name == self.old_name)
    }

    fn is_new_name_shadowed_local(&self) -> bool {
        self.locals[self.locals_floor..]
            .iter()
            .any(|(name, _)| name == self.new_name)
    }

    fn is_old_name_type_param(&self) -> bool {
        self.type_params
            .iter()
            .any(|(name, _)| name == self.old_name)
    }

    fn is_new_name_type_param(&self) -> bool {
        self.type_params
            .iter()
            .any(|(name, _)| name == self.new_name)
    }

    fn refuse_local_capture(&mut self, ident: &syn::Ident, kind_label: &str) {
        if self.error.is_some() {
            return;
        }
        let raw = ident.span().byte_range();
        let line = syntax_check::line_column(self.text, raw.start + self.offset).0;
        self.error = Some(anyhow::anyhow!(
            "name collision: renaming `{}` to `{}` at {}:{line} would be captured by {kind_label} `{}`",
            self.old_name,
            self.new_name,
            self.file,
            self.new_name,
        ));
    }

    fn check_rust_use_collisions(&mut self, items: &[&syn::Item]) {
        if self.error.is_some() || self.is_field() || self.is_associated_item() {
            return;
        }
        let mut target_unaliased: Option<(bool, usize)> = None;
        let mut new_name_import: Option<(bool, usize)> = None;

        for item in items {
            let syn::Item::Use(u) = item else { continue };
            let is_cfg = Self::item_has_cfg_attr(item);
            let leading_colon = u.leading_colon.is_some();
            let mut prefix = Vec::new();
            Self::visit_use_leaves(&u.tree, &mut prefix, &mut |pfx, leaf| match leaf {
                syn::UseTree::Name(name) => {
                    let clean = Self::clean_ident(&name.ident);
                    if clean == "self" {
                        if let Some((last, head)) = pfx.split_last()
                            && !matches!(last.as_str(), "self" | "super" | "crate")
                        {
                            if self.is_module() && last == self.old_name {
                                let matches = if head.is_empty() && !leading_colon {
                                    self.bare_target_allowed(&name.ident)
                                } else {
                                    self.qualified_target_allowed(leading_colon, head, &name.ident)
                                };
                                if matches {
                                    target_unaliased = Some((
                                        is_cfg,
                                        name.ident.span().byte_range().start + self.offset,
                                    ));
                                }
                            } else if last == self.new_name {
                                new_name_import = Some((
                                    is_cfg,
                                    name.ident.span().byte_range().start + self.offset,
                                ));
                            }
                        }
                    } else if clean == self.old_name {
                        let matches = if self.def_kind == "variant" {
                            self.use_prefix_matches_owner_enum(leading_colon, pfx)
                        } else if pfx.is_empty() && !leading_colon {
                            self.bare_target_allowed(&name.ident)
                        } else {
                            self.qualified_target_allowed(leading_colon, pfx, &name.ident)
                        };
                        if matches {
                            target_unaliased =
                                Some((is_cfg, name.ident.span().byte_range().start + self.offset));
                        }
                    } else if clean == self.new_name {
                        new_name_import =
                            Some((is_cfg, name.ident.span().byte_range().start + self.offset));
                    }
                }
                syn::UseTree::Rename(rename) => {
                    let orig = Self::clean_ident(&rename.ident);
                    let alias = Self::clean_ident(&rename.rename);
                    if alias == self.new_name && orig != self.old_name {
                        new_name_import = Some((
                            is_cfg,
                            rename.rename.span().byte_range().start + self.offset,
                        ));
                    }
                }
                _ => {}
            });
        }

        if let (Some((t_cfg, _)), Some((n_cfg, n_off))) = (target_unaliased, new_name_import)
            && !(t_cfg && n_cfg)
        {
            let line = syntax_check::line_column(self.text, n_off).0;
            self.error = Some(anyhow::anyhow!(
                "name collision: `{}` is already imported at {}:{line} and would conflict with renamed `use` of `{}`",
                self.new_name,
                self.file,
                self.old_name,
            ));
        }
    }

    fn is_alias_shadowed(&self) -> bool {
        self.item_shadows.last().is_some_and(|(alias, _)| *alias)
    }

    fn is_value_shadowed(&self) -> bool {
        self.is_shadowed_local()
            || self
                .item_shadows
                .last()
                .is_some_and(|(alias, value_item)| *alias || *value_item)
    }

    fn path_prefix_matches_owner(&self, path: &syn::Path, len: usize) -> bool {
        let Some(owner) = self.owner_name else {
            return true;
        };
        if len == 0 || len > path.segments.len() {
            return false;
        }
        let last_name = Self::clean_ident(&path.segments[len - 1].ident);
        let leading_colon = path.leading_colon.is_some();
        if len == 1 && !leading_colon && last_name == "Self" {
            return self.in_matching_owner;
        }
        if last_name != owner {
            return false;
        }
        let Some(scope) = self.assoc_scope else {
            return true;
        };
        if len == 1 && !leading_colon {
            return match self
                .scope_frames
                .last()
                .map_or(RustBareBinding::Unknown, |f| f.bare_binding)
            {
                RustBareBinding::Target => true,
                RustBareBinding::Other | RustBareBinding::Ambiguous => false,
                RustBareBinding::Unknown => !scope.has_competing(),
            };
        }
        let prefix: Vec<String> = path
            .segments
            .iter()
            .take(len - 1)
            .map(|seg| Self::clean_ident(&seg.ident))
            .collect();
        let empty = BTreeMap::new();
        let (bindings, glob_bindings, glob_mods, has_unknown_glob) = self
            .scope_frames
            .last()
            .map_or((&empty, &empty, &[][..], false), |f| {
                (
                    &f.mod_bindings,
                    &f.glob_mod_bindings,
                    f.glob_mods.as_slice(),
                    f.has_unknown_glob,
                )
            });
        matches!(
            self.classify_prefix_with_bindings_in(
                scope,
                leading_colon,
                &prefix,
                bindings,
                glob_bindings,
                glob_mods,
                has_unknown_glob,
                None,
            ),
            RustModMatch::Target
        )
    }

    fn path_prefix_matches_owner_or_trait_impl(&self, path: &syn::Path, len: usize) -> bool {
        self.path_prefix_matches_owner(path, len)
            || (self.assoc_kind == Some(RustAssocKind::Trait)
                && len > 0
                && len <= path.segments.len()
                && self
                    .trait_impl_types
                    .contains(&Self::clean_ident(&path.segments[len - 1].ident)))
    }

    fn path_matches_owner(&self, path: &syn::Path) -> bool {
        self.path_prefix_matches_owner(path, path.segments.len())
    }

    fn type_matches_owner(&self, ty: &syn::Type) -> bool {
        self.owner_name.is_none()
            || rust_type_tail_path(ty).is_some_and(|path| self.path_matches_owner(path))
    }

    fn qself_ty_matches_owner(&self, ty: &syn::Type) -> bool {
        self.type_matches_owner(ty)
            || (self.assoc_kind == Some(RustAssocKind::Trait)
                && rust_type_tail_ident(ty)
                    .is_some_and(|name| self.trait_impl_types.contains(&name)))
    }

    fn classify_type(&self, ty: &syn::Type) -> Option<RustLocalType> {
        let owner = self.owner_name?;
        let allow_trait_bounds = self.assoc_kind != Some(RustAssocKind::Inherent);
        match ty {
            syn::Type::Reference(r) => self.classify_type(&r.elem),
            syn::Type::Paren(p) => self.classify_type(&p.elem),
            syn::Type::Group(g) => self.classify_type(&g.elem),
            syn::Type::TraitObject(obj) => {
                let has_owner = allow_trait_bounds
                    && obj.bounds.iter().any(|b| {
                        matches!(b, syn::TypeParamBound::Trait(tb) if self.path_matches_owner(&tb.path))
                    });
                Some(if has_owner {
                    RustLocalType::BoundToOwner
                } else {
                    RustLocalType::Named("<dyn>".to_owned())
                })
            }
            syn::Type::ImplTrait(imp) => {
                let has_owner = allow_trait_bounds
                    && imp.bounds.iter().any(|b| {
                        matches!(b, syn::TypeParamBound::Trait(tb) if self.path_matches_owner(&tb.path))
                    });
                Some(if has_owner {
                    RustLocalType::BoundToOwner
                } else {
                    RustLocalType::Named("<impl>".to_owned())
                })
            }
            syn::Type::Path(tp) if tp.qself.is_none() => {
                let last = tp.path.segments.last()?;
                let name = Self::clean_ident(&last.ident);
                if let Some((_, bounded)) = self
                    .type_params
                    .iter()
                    .rev()
                    .find(|(tp_name, _)| *tp_name == name)
                {
                    return Some(if *bounded {
                        RustLocalType::BoundToOwner
                    } else {
                        RustLocalType::UnknownGenericOrWrapper
                    });
                }
                if matches!(
                    name.as_str(),
                    "Box"
                        | "Arc"
                        | "Rc"
                        | "Pin"
                        | "Cow"
                        | "MutexGuard"
                        | "RwLockReadGuard"
                        | "RwLockWriteGuard"
                        | "Ref"
                        | "RefMut"
                ) && let syn::PathArguments::AngleBracketed(ab) = &last.arguments
                    && let Some(inner) = ab.args.iter().find_map(|arg| match arg {
                        syn::GenericArgument::Type(t) => Some(t),
                        _ => None,
                    })
                {
                    return self.classify_type(inner);
                }
                if self.path_matches_owner(&tp.path)
                    || (self.assoc_kind == Some(RustAssocKind::Trait)
                        && self.trait_impl_types.contains(&name))
                {
                    return Some(RustLocalType::BoundToOwner);
                }
                if name == owner || name == "Self" {
                    return Some(RustLocalType::Named("<other-owner>".to_owned()));
                }
                if let syn::PathArguments::AngleBracketed(ab) = &last.arguments
                    && ab.args.iter().any(|arg| {
                        matches!(arg, syn::GenericArgument::Type(inner) if rust_type_mentions_ident(inner, owner))
                    })
                {
                    return Some(RustLocalType::UnknownGenericOrWrapper);
                }
                Some(RustLocalType::Named(name))
            }
            // Slices, arrays, tuples, pointers and function pointers hold no
            // inherent method a workspace type defines.
            syn::Type::Slice(_)
            | syn::Type::Array(_)
            | syn::Type::Tuple(_)
            | syn::Type::Ptr(_)
            | syn::Type::BareFn(_)
            | syn::Type::Never(_) => (self.assoc_kind == Some(RustAssocKind::Inherent))
                .then(|| RustLocalType::Named("<builtin>".to_owned())),
            _ => None,
        }
    }

    fn classify_expr(&self, expr: &syn::Expr) -> Option<RustLocalType> {
        let owner = self.owner_name?;
        match expr {
            syn::Expr::Reference(r) => self.classify_expr(&r.expr),
            syn::Expr::Paren(p) => self.classify_expr(&p.expr),
            syn::Expr::Group(g) => self.classify_expr(&g.expr),
            syn::Expr::Cast(c) => self.classify_type(&c.ty),
            syn::Expr::Struct(s) => {
                if self.path_matches_owner(&s.path) {
                    return Some(RustLocalType::BoundToOwner);
                }
                let name = s
                    .path
                    .segments
                    .last()
                    .map(|seg| Self::clean_ident(&seg.ident))?;
                if name == owner || name == "Self" {
                    Some(RustLocalType::Named("<other-owner>".to_owned()))
                } else {
                    Some(RustLocalType::Named(name))
                }
            }
            syn::Expr::Call(call) => {
                let syn::Expr::Path(ep) = call.func.as_ref() else {
                    return None;
                };
                if ep.qself.is_some() || ep.path.segments.len() < 2 {
                    return None;
                }
                let n = ep.path.segments.len();
                let fn_name = Self::clean_ident(&ep.path.segments[n - 1].ident);
                if !matches!(fn_name.as_str(), "new" | "default") {
                    return None;
                }
                if self.path_prefix_matches_owner(&ep.path, n - 1) {
                    return Some(RustLocalType::BoundToOwner);
                }
                let owner_seg = Self::clean_ident(&ep.path.segments[n - 2].ident);
                if owner_seg == owner || owner_seg == "Self" {
                    Some(RustLocalType::Named("<other-owner>".to_owned()))
                } else {
                    Some(RustLocalType::Named(owner_seg))
                }
            }
            syn::Expr::Lit(lit) => {
                let name = match &lit.lit {
                    syn::Lit::Str(_) => "str",
                    syn::Lit::Bool(_) => "bool",
                    syn::Lit::Char(_) => "char",
                    syn::Lit::Int(int) if !int.suffix().is_empty() => int.suffix(),
                    syn::Lit::Float(float) if !float.suffix().is_empty() => float.suffix(),
                    _ => return None,
                };
                Some(RustLocalType::Named(name.to_owned()))
            }
            syn::Expr::Array(_) | syn::Expr::Repeat(_) | syn::Expr::Tuple(_) => (self.assoc_kind
                == Some(RustAssocKind::Inherent))
            .then(|| RustLocalType::Named("<builtin>".to_owned())),
            syn::Expr::Macro(mac) => {
                let name = mac.mac.path.segments.last()?.ident.to_string();
                match name.as_str() {
                    "vec" => Some(RustLocalType::Named("Vec".to_owned())),
                    "format" => Some(RustLocalType::Named("String".to_owned())),
                    _ => None,
                }
            }
            // `self.items` in the owner's impl, or `s.items` for a local of the
            // owner's type: the field's declared type.
            syn::Expr::Field(field) => {
                let mut base = field.base.as_ref();
                while let syn::Expr::Paren(syn::ExprParen { expr, .. })
                | syn::Expr::Reference(syn::ExprReference { expr, .. }) = base
                {
                    base = expr;
                }
                let syn::Expr::Path(path) = base else {
                    return None;
                };
                let ident = path.path.get_ident().filter(|_| path.qself.is_none())?;
                let owned = if ident == "self" {
                    self.in_matching_owner
                } else {
                    let name = Self::clean_ident(ident);
                    self.locals[self.locals_floor..]
                        .iter()
                        .rev()
                        .find(|(local, _)| *local == name)
                        .is_some_and(|(_, ty)| matches!(ty, Some(RustLocalType::BoundToOwner)))
                };
                if !owned {
                    return None;
                }
                let key = match &field.member {
                    syn::Member::Named(name) => Self::clean_ident(name),
                    syn::Member::Unnamed(index) => index.index.to_string(),
                };
                self.classify_type(self.owner_fields.get(&key)?)
            }
            // Unit struct value (`let t = TestUser;`), qualified unit struct
            // (`let t = m::Foo;`), or local alias (`let r = &t;`).
            syn::Expr::Path(ep) if ep.qself.is_none() => {
                if let Some(ident) = ep.path.get_ident() {
                    if ident == "self" {
                        return Some(if self.in_matching_owner {
                            RustLocalType::BoundToOwner
                        } else {
                            RustLocalType::Named("<other-self>".to_owned())
                        });
                    }
                    let local = Self::clean_ident(ident);
                    if let Some((_, ty)) = self.locals[self.locals_floor..]
                        .iter()
                        .rev()
                        .find(|(n, _)| *n == local)
                    {
                        return ty.clone();
                    }
                }
                let last = ep.path.segments.last()?;
                let name = Self::clean_ident(&last.ident);
                if self.path_matches_owner(&ep.path)
                    || (self.assoc_kind == Some(RustAssocKind::Trait)
                        && self.trait_impl_types.contains(&name))
                {
                    return Some(RustLocalType::BoundToOwner);
                }
                None
            }
            _ => None,
        }
    }

    fn classify_receiver(&self, receiver: &syn::Expr) -> ReceiverMatch {
        let Some(owner) = self.owner_name else {
            return ReceiverMatch::ConfirmedMatch;
        };
        let mut expr = receiver;
        loop {
            match expr {
                syn::Expr::Paren(p) => expr = &p.expr,
                syn::Expr::Group(g) => expr = &g.expr,
                syn::Expr::Reference(r) => expr = &r.expr,
                _ => break,
            }
        }
        let local_ty = match expr {
            syn::Expr::Path(ep) if ep.qself.is_none() && ep.path.is_ident("self") => {
                return if self.in_matching_owner {
                    ReceiverMatch::ConfirmedMatch
                } else {
                    ReceiverMatch::ConfirmedOther
                };
            }
            syn::Expr::Path(ep) if ep.qself.is_none() => {
                if let Some(ident) = ep.path.get_ident() {
                    let name = Self::clean_ident(ident);
                    if let Some((_, ty)) = self.locals[self.locals_floor..]
                        .iter()
                        .rev()
                        .find(|(local, _)| *local == name)
                    {
                        ty.clone()
                    } else {
                        self.classify_expr(expr)
                    }
                } else {
                    self.classify_expr(expr)
                }
            }
            _ => self.classify_expr(expr),
        };
        match local_ty {
            Some(RustLocalType::BoundToOwner) => ReceiverMatch::ConfirmedMatch,
            Some(RustLocalType::Named(name)) => {
                if name == owner || self.trait_impl_types.contains(&name) {
                    ReceiverMatch::ConfirmedMatch
                } else {
                    ReceiverMatch::ConfirmedOther
                }
            }
            Some(RustLocalType::UnknownGenericOrWrapper) | None => ReceiverMatch::Unknown,
        }
    }

    fn record_ident_with(&mut self, ident: &syn::Ident, custom: Option<String>) {
        let ident_text = ident.to_string();
        let clean = ident_text.strip_prefix("r#").unwrap_or(&ident_text);
        if clean != self.old_name {
            return;
        }
        if self.require_raw && !ident_text.starts_with("r#") {
            return;
        }
        let raw = ident.span().byte_range();
        let start = raw.start + self.offset;
        let end = raw.end + self.offset;
        if start > 0 && self.text.as_bytes()[start - 1] == b'\'' {
            return;
        }
        if let Some(slice) = self.text.get(start..end) {
            let matches = if self.require_raw {
                slice.strip_prefix("r#") == Some(self.old_name)
            } else {
                slice == self.old_name || slice.strip_prefix("r#") == Some(self.old_name)
            };
            if matches {
                self.spans.push((start..end, custom));
            }
        }
    }

    fn record_ident(&mut self, ident: &syn::Ident) {
        self.record_ident_with(ident, None);
    }

    fn record_shorthand_field_value(&mut self, ident: &syn::Ident) {
        let ident_text = ident.to_string();
        let clean = ident_text.strip_prefix("r#").unwrap_or(&ident_text);
        if clean != self.old_name {
            return;
        }
        let raw = ident.span().byte_range();
        let start = raw.start + self.offset;
        let end = raw.end + self.offset;
        if let Some(slice) = self.text.get(start..end) {
            let replacement = format!("{slice}: {}", self.new_name);
            self.record_ident_with(ident, Some(replacement));
        }
    }

    /// Expands struct-literal field shorthand `Foo { bar }` -> `Foo { new_bar: bar }`
    /// when renaming a struct field so the local variable `bar` stays untouched.
    fn record_shorthand_field_name(&mut self, ident: &syn::Ident) {
        let ident_text = ident.to_string();
        let clean = ident_text.strip_prefix("r#").unwrap_or(&ident_text);
        if clean != self.old_name {
            return;
        }
        let raw = ident.span().byte_range();
        let start = raw.start + self.offset;
        let end = raw.end + self.offset;
        if let Some(slice) = self.text.get(start..end) {
            let replacement = format!("{}: {slice}", self.new_name);
            self.record_ident_with(ident, Some(replacement));
        }
    }

    /// Expands struct-pattern shorthand `Foo { bar }` / `Foo { ref mut bar }` ->
    /// `Foo { new_bar: bar }` / `Foo { new_bar: ref mut bar }` when renaming a
    /// struct field so the bound local `bar` stays untouched.
    fn record_shorthand_field_pat_name(&mut self, ident: &syn::Ident, pat: &syn::Pat) {
        let ident_text = ident.to_string();
        let clean = ident_text.strip_prefix("r#").unwrap_or(&ident_text);
        if clean != self.old_name {
            return;
        }
        if self.require_raw && !ident_text.starts_with("r#") {
            return;
        }
        let ident_range = ident.span().byte_range();
        let pat_start = if let syn::Pat::Ident(pi) = pat {
            pi.by_ref
                .as_ref()
                .map(|r| r.span.byte_range().start)
                .or_else(|| pi.mutability.as_ref().map(|m| m.span.byte_range().start))
                .unwrap_or(ident_range.start)
        } else {
            ident_range.start
        };
        let start = pat_start + self.offset;
        let end = ident_range.end + self.offset;
        if let Some(slice) = self.text.get(start..end)
            && is_rust_shorthand_field_pat(slice, self.old_name)
        {
            self.spans
                .push((start..end, Some(format!("{}: {slice}", self.new_name))));
        }
    }

    fn bare_variant_allowed(&mut self, ident: &syn::Ident) -> bool {
        if Self::clean_ident(ident) != self.old_name {
            return false;
        }
        if self.owner_name.is_none() {
            return true;
        }
        match self
            .scope_frames
            .last()
            .map_or(RustBareBinding::Other, |f| f.bare_variant_binding)
        {
            RustBareBinding::Target => true,
            RustBareBinding::Other | RustBareBinding::Unknown => false,
            RustBareBinding::Ambiguous => {
                if self.error.is_none() {
                    let raw = ident.span().byte_range();
                    let line = syntax_check::line_column(self.text, raw.start + self.offset).0;
                    self.error = Some(anyhow::anyhow!(
                        "ambiguous enum variant `{}` in {}:{line}: qualify with `{}::{}` before renaming",
                        self.old_name,
                        self.file,
                        self.owner_name.unwrap_or("Enum"),
                        self.old_name,
                    ));
                }
                false
            }
        }
    }

    fn use_prefix_matches_owner_enum(&self, leading_colon: bool, prefix: &[String]) -> bool {
        let Some(owner) = self.owner_name else {
            return true;
        };
        if prefix.last().map(String::as_str) != Some(owner) {
            return false;
        }
        let Some(scope) = self.assoc_scope else {
            return true;
        };
        if prefix.len() == 1 && !leading_colon {
            return match self
                .scope_frames
                .last()
                .map_or(RustBareBinding::Unknown, |f| f.bare_binding)
            {
                RustBareBinding::Target => true,
                RustBareBinding::Other | RustBareBinding::Ambiguous => false,
                RustBareBinding::Unknown => !scope.has_competing(),
            };
        }
        let empty = BTreeMap::new();
        let (bindings, glob_bindings, glob_mods, has_unknown_glob) = self
            .scope_frames
            .last()
            .map_or((&empty, &empty, &[][..], false), |f| {
                (
                    &f.mod_bindings,
                    &f.glob_mod_bindings,
                    f.glob_mods.as_slice(),
                    f.has_unknown_glob,
                )
            });
        matches!(
            self.classify_prefix_with_bindings_in(
                scope,
                leading_colon,
                &prefix[..prefix.len() - 1],
                bindings,
                glob_bindings,
                glob_mods,
                has_unknown_glob,
                None,
            ),
            RustModMatch::Target
        )
    }

    fn current_mod_id(&self) -> RustModId {
        RustModId {
            crate_name: self.file_crate.clone(),
            path: self.current_mod.clone(),
        }
    }

    fn in_scope_crate(&self, scope: &RustTargetScope) -> bool {
        self.file_crate == scope.crate_name
            && if scope.crate_name == "crate" {
                self.file_crate_root_mod == scope.crate_root_mod
            } else {
                self.file_crate_prefix == scope.def_crate_prefix
            }
    }

    fn in_target_def_mod(&self) -> bool {
        match self.target_scope {
            None => true,
            Some(scope) => {
                !self.in_block
                    && self.in_scope_crate(scope)
                    && self.current_mod == scope.def_mod.path
            }
        }
    }

    fn set_ambiguous_scope_error(&mut self, ident: &syn::Ident) {
        if self.error.is_some() {
            return;
        }
        let Some(scope) = self.target_scope else {
            return;
        };
        let Some(competing) = &scope.competing_summary else {
            return;
        };
        let raw = ident.span().byte_range();
        let line = syntax_check::line_column(self.text, raw.start + self.offset).0;
        self.error = Some(anyhow::anyhow!(
            "ambiguous reference to `{}` in {}:{line}: competing definition(s) exist ({competing}) and module scope cannot be statically resolved; qualify the path or use an explicit import before renaming",
            self.old_name,
            self.file,
        ));
    }

    fn ancestor_mod_frame(&self, target: &RustModId) -> Option<&RustScopeFrame> {
        self.scope_frames
            .iter()
            .rev()
            .find(|frame| frame.mod_path.as_ref() == Some(target))
    }

    fn ancestor_mod_binding(&self, target: &RustModId) -> Option<RustBareBinding> {
        self.ancestor_mod_frame(target)
            .map(|frame| frame.bare_binding)
    }

    fn lookup_binding_in<'b>(
        mod_bindings: &'b RustModBindings,
        glob_mod_bindings: &'b RustModBindings,
        name: &str,
    ) -> Option<&'b Option<RustModId>> {
        mod_bindings
            .get(name)
            .or_else(|| glob_mod_bindings.get(name))
    }

    fn resolve_from_mod(
        &self,
        base_mod: RustModId,
        tail: &[String],
        current_mod_bindings: Option<(&RustModBindings, &RustModBindings)>,
    ) -> Option<RustModId> {
        let Some((first, rest)) = tail.split_first() else {
            return Some(base_mod);
        };
        let bound = if base_mod.crate_name == self.file_crate
            && base_mod.path == self.current_mod
            && let Some((mb, gmb)) = current_mod_bindings
        {
            Self::lookup_binding_in(mb, gmb, first)
        } else {
            self.ancestor_mod_frame(&base_mod).and_then(|frame| {
                Self::lookup_binding_in(&frame.mod_bindings, &frame.glob_mod_bindings, first)
            })
        };
        if let Some(resolved) = bound {
            return resolved.as_ref().map(|base| {
                let mut out = base.clone();
                out.path.extend_from_slice(rest);
                out
            });
        }
        let mut out = base_mod;
        out.path.extend_from_slice(tail);
        Some(out)
    }

    fn resolve_prefix_path_with(
        &self,
        leading_colon: bool,
        prefix: &[String],
        mod_bindings: &RustModBindings,
        glob_mod_bindings: &RustModBindings,
        scope: &RustTargetScope,
        current_mod_bindings: Option<(&RustModBindings, &RustModBindings)>,
    ) -> Option<RustModId> {
        let (first, rest) = prefix.split_first()?;
        if leading_colon {
            return scope.known_crates.contains(first).then(|| RustModId {
                crate_name: first.clone(),
                path: rest.to_vec(),
            });
        }
        match first.as_str() {
            "crate" => {
                if self.file_crate.is_empty() {
                    return None;
                }
                let base = RustModId {
                    crate_name: self.file_crate.clone(),
                    path: self.file_crate_root_mod.clone(),
                };
                self.resolve_from_mod(base, rest, current_mod_bindings)
            }
            "self" => {
                if self.file_crate.is_empty() {
                    return None;
                }
                let mut idx = 0;
                while rest.get(idx).map(String::as_str) == Some("self") {
                    idx += 1;
                }
                self.resolve_from_mod(self.current_mod_id(), &rest[idx..], current_mod_bindings)
            }
            "super" => {
                if self.file_crate.is_empty() {
                    return None;
                }
                let mut out = self.current_mod.clone();
                if out.len() <= self.file_crate_root_mod.len() {
                    return None;
                }
                out.pop()?;
                let mut idx = 0;
                while let Some(seg) = rest.get(idx) {
                    if seg == "super" {
                        if out.len() <= self.file_crate_root_mod.len() {
                            return None;
                        }
                        out.pop()?;
                        idx += 1;
                    } else if seg == "self" {
                        idx += 1;
                    } else {
                        break;
                    }
                }
                let base = RustModId {
                    crate_name: self.file_crate.clone(),
                    path: out,
                };
                self.resolve_from_mod(base, &rest[idx..], current_mod_bindings)
            }
            _ => {
                if let Some(bound) = Self::lookup_binding_in(mod_bindings, glob_mod_bindings, first)
                {
                    return bound.as_ref().map(|base| {
                        let mut out = base.clone();
                        out.path.extend_from_slice(rest);
                        out
                    });
                }
                if scope.known_crates.contains(first) {
                    return Some(RustModId {
                        crate_name: first.clone(),
                        path: rest.to_vec(),
                    });
                }
                if matches!(first.as_str(), "std" | "core" | "alloc") {
                    return None;
                }
                (!self.file_crate.is_empty()).then(|| {
                    let mut out = self.current_mod.clone();
                    out.extend_from_slice(prefix);
                    RustModId {
                        crate_name: self.file_crate.clone(),
                        path: out,
                    }
                })
            }
        }
    }

    fn prefix_is_type_like(prefix: &[String]) -> bool {
        prefix.iter().any(|seg| {
            seg.starts_with(char::is_uppercase)
                || matches!(
                    seg.as_str(),
                    "bool"
                        | "char"
                        | "str"
                        | "i8"
                        | "i16"
                        | "i32"
                        | "i64"
                        | "i128"
                        | "isize"
                        | "u8"
                        | "u16"
                        | "u32"
                        | "u64"
                        | "u128"
                        | "usize"
                        | "f16"
                        | "f32"
                        | "f64"
                        | "f128"
                )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn classify_prefix_with_bindings_in(
        &self,
        scope: &RustTargetScope,
        leading_colon: bool,
        prefix: &[String],
        bindings: &RustModBindings,
        glob_bindings: &RustModBindings,
        glob_mods: &[RustModId],
        has_unknown_glob: bool,
        current_mod_bindings: Option<(&RustModBindings, &RustModBindings)>,
    ) -> RustModMatch {
        if prefix.is_empty() {
            return if leading_colon {
                RustModMatch::Other
            } else {
                RustModMatch::Target
            };
        }
        let from = self.current_mod_id();
        if let Some(m) = self.resolve_prefix_path_with(
            leading_colon,
            prefix,
            bindings,
            glob_bindings,
            scope,
            current_mod_bindings,
        ) {
            if rust_mod_can_access(&from, &m, &scope.available_mods, &scope.private_use_mods) {
                return RustModMatch::Target;
            }
            if let Some(anc) = self.ancestor_mod_binding(&m) {
                return match anc {
                    RustBareBinding::Target => RustModMatch::Target,
                    RustBareBinding::Ambiguous => RustModMatch::Ambiguous,
                    RustBareBinding::Other | RustBareBinding::Unknown => RustModMatch::Other,
                };
            }
            if scope.competing_mods.contains(&m) {
                return RustModMatch::Other;
            }
        }
        if Self::prefix_is_type_like(prefix) {
            return RustModMatch::Other;
        }
        let relative_unbound = !leading_colon
            && !matches!(
                prefix[0].as_str(),
                "crate" | "self" | "super" | "std" | "core" | "alloc"
            )
            && !scope.known_crates.contains(&prefix[0])
            && Self::lookup_binding_in(bindings, glob_bindings, &prefix[0]).is_none();
        if relative_unbound && !glob_mods.is_empty() {
            let mut hit_target = false;
            let mut hit_other = false;
            for gmod in glob_mods {
                let mut cand = gmod.clone();
                cand.path.extend_from_slice(prefix);
                if rust_mod_can_access(&from, &cand, &scope.available_mods, &scope.private_use_mods)
                {
                    hit_target = true;
                } else if scope.competing_mods.contains(&cand) {
                    hit_other = true;
                }
            }
            match (hit_target, hit_other) {
                (true, true) => return RustModMatch::Ambiguous,
                (true, false) => return RustModMatch::Target,
                (false, true) => return RustModMatch::Other,
                (false, false) => {}
            }
        }
        let glob_ambig = has_unknown_glob && scope.has_competing() && relative_unbound;
        if glob_ambig {
            RustModMatch::Ambiguous
        } else {
            RustModMatch::Other
        }
    }

    fn qualified_target_allowed(
        &mut self,
        leading_colon: bool,
        prefix: &[String],
        ident: &syn::Ident,
    ) -> bool {
        if Self::clean_ident(ident) != self.old_name {
            return true;
        }
        let Some(scope) = self.target_scope else {
            return true;
        };
        let empty = BTreeMap::new();
        let (bindings, glob_bindings, glob_mods, has_unknown_glob) = self
            .scope_frames
            .last()
            .map_or((&empty, &empty, &[][..], false), |f| {
                (
                    &f.mod_bindings,
                    &f.glob_mod_bindings,
                    f.glob_mods.as_slice(),
                    f.has_unknown_glob,
                )
            });
        match self.classify_prefix_with_bindings_in(
            scope,
            leading_colon,
            prefix,
            bindings,
            glob_bindings,
            glob_mods,
            has_unknown_glob,
            None,
        ) {
            RustModMatch::Target => true,
            RustModMatch::Other => false,
            RustModMatch::Ambiguous => {
                if scope.has_competing() {
                    self.set_ambiguous_scope_error(ident);
                    false
                } else {
                    true
                }
            }
        }
    }

    fn bare_target_allowed(&mut self, ident: &syn::Ident) -> bool {
        if Self::clean_ident(ident) != self.old_name {
            return true;
        }
        let Some(scope) = self.target_scope else {
            return true;
        };
        match self
            .scope_frames
            .last()
            .map_or(RustBareBinding::Unknown, |f| f.bare_binding)
        {
            RustBareBinding::Target => true,
            RustBareBinding::Other => false,
            RustBareBinding::Ambiguous | RustBareBinding::Unknown => {
                if scope.has_competing() {
                    self.set_ambiguous_scope_error(ident);
                    false
                } else {
                    true
                }
            }
        }
    }

    fn visit_use_leaves(
        tree: &syn::UseTree,
        prefix: &mut Vec<String>,
        on_leaf: &mut impl FnMut(&[String], &syn::UseTree),
    ) {
        match tree {
            syn::UseTree::Path(part) => {
                prefix.push(Self::clean_ident(&part.ident));
                Self::visit_use_leaves(&part.tree, prefix, on_leaf);
                prefix.pop();
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    Self::visit_use_leaves(item, prefix, on_leaf);
                }
            }
            leaf => on_leaf(prefix, leaf),
        }
    }

    fn item_name_and_kind(item: &syn::Item) -> Option<(&syn::Ident, &'static str)> {
        match item {
            syn::Item::Fn(n) => Some((&n.sig.ident, "function")),
            syn::Item::Const(n) => Some((&n.ident, "constant")),
            syn::Item::Static(n) => Some((&n.ident, "static")),
            syn::Item::Struct(n) => Some((&n.ident, "struct")),
            syn::Item::Enum(n) => Some((&n.ident, "enum")),
            syn::Item::Union(n) => Some((&n.ident, "union")),
            syn::Item::Trait(n) => Some((&n.ident, "trait")),
            syn::Item::TraitAlias(n) => Some((&n.ident, "trait alias")),
            syn::Item::Type(n) => Some((&n.ident, "type")),
            syn::Item::Mod(n) => Some((&n.ident, "module")),
            syn::Item::Macro(n) => n.ident.as_ref().map(|id| (id, "macro")),
            _ => None,
        }
    }

    fn item_has_cfg_attr(item: &syn::Item) -> bool {
        let attrs = match item {
            syn::Item::Use(n) => &n.attrs,
            syn::Item::Fn(n) => &n.attrs,
            syn::Item::Const(n) => &n.attrs,
            syn::Item::Static(n) => &n.attrs,
            syn::Item::Struct(n) => &n.attrs,
            syn::Item::Enum(n) => &n.attrs,
            syn::Item::Union(n) => &n.attrs,
            syn::Item::Trait(n) => &n.attrs,
            syn::Item::TraitAlias(n) => &n.attrs,
            syn::Item::Type(n) => &n.attrs,
            syn::Item::Mod(n) => &n.attrs,
            syn::Item::Macro(n) => &n.attrs,
            _ => return false,
        };
        attrs.iter().any(|attr| attr.path().is_ident("cfg"))
    }

    fn push_scope_frame(&mut self, items: &[&syn::Item], is_block: bool) {
        let Some(scope) = self.active_scope() else {
            return;
        };
        let tracked_name = scope.item_name.as_str();
        let tracked_kind = scope.item_kind.as_str();
        let tracked_is_mod = matches!(tracked_kind, "mod" | "module");
        let parent = is_block
            .then(|| self.scope_frames.last().cloned())
            .flatten();
        let mut direct_mods = BTreeSet::new();
        let mut mod_bindings = parent
            .as_ref()
            .map_or_else(BTreeMap::new, |p| p.mod_bindings.clone());
        let mut glob_mod_bindings = parent
            .as_ref()
            .map_or_else(BTreeMap::new, |p| p.glob_mod_bindings.clone());
        let mut glob_mods = parent
            .as_ref()
            .map_or_else(Vec::new, |p| p.glob_mods.clone());
        let mut has_unknown_glob = parent.as_ref().is_some_and(|p| p.has_unknown_glob);
        let mut seen_glob_ancestors: BTreeSet<RustModId> = BTreeSet::new();
        let mut glob_mod_conflicts: BTreeSet<String> = BTreeSet::new();

        if !is_block {
            for item in items {
                if let syn::Item::Mod(m) = item {
                    let clean = Self::clean_ident(&m.ident);
                    direct_mods.insert(clean.clone());
                    if !self.file_crate.is_empty() {
                        let mut path = self.current_mod.clone();
                        path.push(clean.clone());
                        mod_bindings.insert(
                            clean,
                            Some(RustModId {
                                crate_name: self.file_crate.clone(),
                                path,
                            }),
                        );
                    }
                }
            }
        }
        // Two passes handle order-independent `use` declarations within a scope,
        // including `use compact::Target; use super::*;`.
        for _ in 0..2 {
            for item in items {
                let syn::Item::Use(u) = item else { continue };
                let leading_colon = u.leading_colon.is_some();
                let mut prefix = Vec::new();
                Self::visit_use_leaves(&u.tree, &mut prefix, &mut |pfx, leaf| {
                    let cur_bindings = (!is_block).then_some((&mod_bindings, &glob_mod_bindings));
                    match leaf {
                        syn::UseTree::Name(name) => {
                            let clean = Self::clean_ident(&name.ident);
                            if clean == "self" {
                                if let Some(bound) = pfx.last()
                                    && !matches!(bound.as_str(), "self" | "super" | "crate")
                                    && !(!tracked_is_mod
                                        && bound == tracked_name
                                        && direct_mods.contains(bound))
                                {
                                    let resolved = self.resolve_prefix_path_with(
                                        leading_colon,
                                        pfx,
                                        &mod_bindings,
                                        &glob_mod_bindings,
                                        scope,
                                        cur_bindings,
                                    );
                                    mod_bindings.insert(bound.clone(), resolved);
                                }
                            } else if !(!tracked_is_mod
                                && clean == tracked_name
                                && direct_mods.contains(&clean))
                            {
                                let resolved = if pfx.is_empty() {
                                    (!leading_colon && !self.file_crate.is_empty()).then(|| {
                                        let mut out = self.current_mod.clone();
                                        out.push(clean.clone());
                                        RustModId {
                                            crate_name: self.file_crate.clone(),
                                            path: out,
                                        }
                                    })
                                } else {
                                    let mut full = pfx.to_vec();
                                    full.push(clean.clone());
                                    self.resolve_prefix_path_with(
                                        leading_colon,
                                        &full,
                                        &mod_bindings,
                                        &glob_mod_bindings,
                                        scope,
                                        cur_bindings,
                                    )
                                };
                                mod_bindings.insert(clean, resolved);
                            }
                        }
                        syn::UseTree::Rename(rename) => {
                            let orig = Self::clean_ident(&rename.ident);
                            let alias = Self::clean_ident(&rename.rename);
                            let resolved = if orig == "self" {
                                self.resolve_prefix_path_with(
                                    leading_colon,
                                    pfx,
                                    &mod_bindings,
                                    &glob_mod_bindings,
                                    scope,
                                    cur_bindings,
                                )
                            } else if pfx.is_empty() {
                                (!leading_colon && !self.file_crate.is_empty()).then(|| {
                                    let mut out = self.current_mod.clone();
                                    out.push(orig);
                                    RustModId {
                                        crate_name: self.file_crate.clone(),
                                        path: out,
                                    }
                                })
                            } else {
                                let mut full = pfx.to_vec();
                                full.push(orig);
                                self.resolve_prefix_path_with(
                                    leading_colon,
                                    &full,
                                    &mod_bindings,
                                    &glob_mod_bindings,
                                    scope,
                                    cur_bindings,
                                )
                            };
                            mod_bindings.insert(alias, resolved);
                        }
                        syn::UseTree::Glob(_) => {
                            if let Some(m) = self.resolve_prefix_path_with(
                                leading_colon,
                                pfx,
                                &mod_bindings,
                                &glob_mod_bindings,
                                scope,
                                cur_bindings,
                            ) {
                                if !glob_mods.contains(&m) {
                                    glob_mods.push(m.clone());
                                }
                                if seen_glob_ancestors.insert(m.clone())
                                    && let Some(anc) = self.ancestor_mod_frame(&m)
                                {
                                    let mut effective = anc.glob_mod_bindings.clone();
                                    for (k, v) in &anc.mod_bindings {
                                        effective.insert(k.clone(), v.clone());
                                    }
                                    for (k, v) in effective {
                                        if glob_mod_conflicts.contains(&k) {
                                            continue;
                                        }
                                        if let Some(existing) = glob_mod_bindings.get(&k) {
                                            if existing != &v {
                                                glob_mod_bindings.remove(&k);
                                                glob_mod_conflicts.insert(k);
                                                has_unknown_glob = true;
                                            }
                                        } else {
                                            glob_mod_bindings.insert(k, v);
                                        }
                                    }
                                    for gm in &anc.glob_mods {
                                        if !glob_mods.contains(gm) {
                                            glob_mods.push(gm.clone());
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                });
            }
        }

        let mut explicit_uncond_target = false;
        let mut explicit_uncond_other = false;
        let mut explicit_cfg_target = false;
        let mut explicit_cfg_other = false;
        let mut glob_target = false;
        let mut glob_other = false;

        fn record_explicit(
            m: RustModMatch,
            is_cfg: bool,
            uncond_t: &mut bool,
            uncond_o: &mut bool,
            cfg_t: &mut bool,
            cfg_o: &mut bool,
        ) {
            let (t, o) = if is_cfg {
                (cfg_t, cfg_o)
            } else {
                (uncond_t, uncond_o)
            };
            match m {
                RustModMatch::Target => *t = true,
                RustModMatch::Other => *o = true,
                RustModMatch::Ambiguous => {
                    *t = true;
                    *o = true;
                }
            }
        }

        let from = self.current_mod_id();
        let cur_bindings = (!is_block).then_some((&mod_bindings, &glob_mod_bindings));
        for item in items {
            let is_cfg = Self::item_has_cfg_attr(item);
            if let syn::Item::Use(u) = item {
                let leading_colon = u.leading_colon.is_some();
                let mut prefix = Vec::new();
                Self::visit_use_leaves(&u.tree, &mut prefix, &mut |pfx, leaf| match leaf {
                    syn::UseTree::Glob(_) => {
                        match self.resolve_prefix_path_with(
                            leading_colon,
                            pfx,
                            &mod_bindings,
                            &glob_mod_bindings,
                            scope,
                            cur_bindings,
                        ) {
                            Some(m)
                                if rust_mod_can_access(
                                    &from,
                                    &m,
                                    &scope.available_mods,
                                    &scope.private_use_mods,
                                ) =>
                            {
                                glob_target = true;
                                if let Some(anc) = self.ancestor_mod_frame(&m)
                                    && anc.has_unknown_glob
                                {
                                    has_unknown_glob = true;
                                }
                            }
                            Some(m) => match self.ancestor_mod_frame(&m) {
                                Some(anc) => {
                                    if anc.has_unknown_glob {
                                        has_unknown_glob = true;
                                    }
                                    match anc.bare_binding {
                                        RustBareBinding::Target => glob_target = true,
                                        RustBareBinding::Other => glob_other = true,
                                        RustBareBinding::Ambiguous => {
                                            glob_target = true;
                                            glob_other = true;
                                        }
                                        RustBareBinding::Unknown => {}
                                    }
                                }
                                None if scope.competing_mods.contains(&m) => glob_other = true,
                                None => has_unknown_glob = true,
                            },
                            None => has_unknown_glob = true,
                        }
                    }
                    syn::UseTree::Name(name) => {
                        let clean = Self::clean_ident(&name.ident);
                        if clean == "self" {
                            if tracked_is_mod
                                && pfx.last().map(String::as_str) == Some(tracked_name)
                            {
                                record_explicit(
                                    self.classify_prefix_with_bindings_in(
                                        scope,
                                        leading_colon,
                                        &pfx[..pfx.len() - 1],
                                        &mod_bindings,
                                        &glob_mod_bindings,
                                        &glob_mods,
                                        false,
                                        cur_bindings,
                                    ),
                                    is_cfg,
                                    &mut explicit_uncond_target,
                                    &mut explicit_uncond_other,
                                    &mut explicit_cfg_target,
                                    &mut explicit_cfg_other,
                                );
                            }
                        } else if clean == tracked_name {
                            record_explicit(
                                self.classify_prefix_with_bindings_in(
                                    scope,
                                    leading_colon,
                                    pfx,
                                    &mod_bindings,
                                    &glob_mod_bindings,
                                    &glob_mods,
                                    false,
                                    cur_bindings,
                                ),
                                is_cfg,
                                &mut explicit_uncond_target,
                                &mut explicit_uncond_other,
                                &mut explicit_cfg_target,
                                &mut explicit_cfg_other,
                            );
                        }
                    }
                    syn::UseTree::Rename(rename) => {
                        let orig = Self::clean_ident(&rename.ident);
                        if Self::clean_ident(&rename.rename) == tracked_name {
                            if orig == "self" {
                                if pfx.last().map(String::as_str) == Some(tracked_name) {
                                    record_explicit(
                                        self.classify_prefix_with_bindings_in(
                                            scope,
                                            leading_colon,
                                            &pfx[..pfx.len() - 1],
                                            &mod_bindings,
                                            &glob_mod_bindings,
                                            &glob_mods,
                                            false,
                                            cur_bindings,
                                        ),
                                        is_cfg,
                                        &mut explicit_uncond_target,
                                        &mut explicit_uncond_other,
                                        &mut explicit_cfg_target,
                                        &mut explicit_cfg_other,
                                    );
                                } else if is_cfg {
                                    explicit_cfg_other = true;
                                } else {
                                    explicit_uncond_other = true;
                                }
                            } else if orig == tracked_name {
                                record_explicit(
                                    self.classify_prefix_with_bindings_in(
                                        scope,
                                        leading_colon,
                                        pfx,
                                        &mod_bindings,
                                        &glob_mod_bindings,
                                        &glob_mods,
                                        false,
                                        cur_bindings,
                                    ),
                                    is_cfg,
                                    &mut explicit_uncond_target,
                                    &mut explicit_uncond_other,
                                    &mut explicit_cfg_target,
                                    &mut explicit_cfg_other,
                                );
                            } else if is_cfg {
                                explicit_cfg_other = true;
                            } else {
                                explicit_uncond_other = true;
                            }
                        }
                    }
                    _ => {}
                });
            } else if let Some((ident, item_kind)) = Self::item_name_and_kind(item)
                && Self::clean_ident(ident) == tracked_name
                && rust_kinds_compete(tracked_kind, item_kind)
            {
                let is_target_def = !is_block
                    && self.in_scope_crate(scope)
                    && self.current_mod == scope.def_mod.path;
                match (is_target_def, is_cfg) {
                    (true, false) => explicit_uncond_target = true,
                    (true, true) => explicit_cfg_target = true,
                    (false, false) => explicit_uncond_other = true,
                    (false, true) => explicit_cfg_other = true,
                }
            }
        }

        let any_explicit_target = explicit_uncond_target || explicit_cfg_target;
        let any_explicit_other = explicit_uncond_other || explicit_cfg_other;
        let bare_binding = if any_explicit_target && any_explicit_other {
            RustBareBinding::Ambiguous
        } else if explicit_uncond_target {
            RustBareBinding::Target
        } else if explicit_uncond_other {
            RustBareBinding::Other
        } else if explicit_cfg_target {
            if glob_other
                || parent.as_ref().is_some_and(|p| {
                    matches!(
                        p.bare_binding,
                        RustBareBinding::Other | RustBareBinding::Ambiguous
                    )
                })
            {
                RustBareBinding::Ambiguous
            } else {
                RustBareBinding::Target
            }
        } else if explicit_cfg_other {
            if glob_target
                || parent.as_ref().is_some_and(|p| {
                    matches!(
                        p.bare_binding,
                        RustBareBinding::Target | RustBareBinding::Ambiguous
                    )
                })
            {
                RustBareBinding::Ambiguous
            } else {
                RustBareBinding::Other
            }
        } else {
            match (glob_target, glob_other) {
                (true, true) => RustBareBinding::Ambiguous,
                (true, false) => RustBareBinding::Target,
                (false, true) => RustBareBinding::Other,
                (false, false) => {
                    if let Some(ref p) = parent {
                        p.bare_binding
                    } else if !self.file_crate.is_empty() && scope.available_mods.contains(&from) {
                        RustBareBinding::Target
                    } else {
                        RustBareBinding::Unknown
                    }
                }
            }
        };
        let bare_variant_binding = if self.def_kind == "variant"
            && let Some(owner) = self.owner_name
        {
            let mut v_exp_t = false;
            let mut v_exp_o = false;
            let mut v_glob_t = false;
            let mut v_glob_o = false;
            let classify_enum_prefix = |leading_colon: bool, pfx: &[String]| -> RustModMatch {
                if pfx.last().map(String::as_str) != Some(owner) {
                    return RustModMatch::Other;
                }
                if pfx.len() == 1 && !leading_colon {
                    return match bare_binding {
                        RustBareBinding::Target => RustModMatch::Target,
                        RustBareBinding::Other => RustModMatch::Other,
                        RustBareBinding::Ambiguous => RustModMatch::Ambiguous,
                        RustBareBinding::Unknown => {
                            if scope.has_competing() {
                                RustModMatch::Ambiguous
                            } else {
                                RustModMatch::Target
                            }
                        }
                    };
                }
                self.classify_prefix_with_bindings_in(
                    scope,
                    leading_colon,
                    &pfx[..pfx.len() - 1],
                    &mod_bindings,
                    &glob_mod_bindings,
                    &glob_mods,
                    false,
                    cur_bindings,
                )
            };
            for item in items {
                if let syn::Item::Use(u) = item {
                    let leading_colon = u.leading_colon.is_some();
                    let mut prefix = Vec::new();
                    Self::visit_use_leaves(&u.tree, &mut prefix, &mut |pfx, leaf| match leaf {
                        syn::UseTree::Name(name)
                            if Self::clean_ident(&name.ident) == self.old_name =>
                        {
                            match classify_enum_prefix(leading_colon, pfx) {
                                RustModMatch::Target => v_exp_t = true,
                                RustModMatch::Other => v_exp_o = true,
                                RustModMatch::Ambiguous => {
                                    v_exp_t = true;
                                    v_exp_o = true;
                                }
                            }
                        }
                        syn::UseTree::Rename(rename)
                            if Self::clean_ident(&rename.rename) == self.old_name =>
                        {
                            let orig = Self::clean_ident(&rename.ident);
                            if orig == self.old_name {
                                match classify_enum_prefix(leading_colon, pfx) {
                                    RustModMatch::Target => v_exp_t = true,
                                    RustModMatch::Other => v_exp_o = true,
                                    RustModMatch::Ambiguous => {
                                        v_exp_t = true;
                                        v_exp_o = true;
                                    }
                                }
                            } else {
                                v_exp_o = true;
                            }
                        }
                        syn::UseTree::Glob(_) => {
                            if pfx.last().map(String::as_str) == Some(owner) {
                                match classify_enum_prefix(leading_colon, pfx) {
                                    RustModMatch::Target => v_glob_t = true,
                                    RustModMatch::Other => v_glob_o = true,
                                    RustModMatch::Ambiguous => {
                                        v_glob_t = true;
                                        v_glob_o = true;
                                    }
                                }
                            } else if let Some(m) = self.resolve_prefix_path_with(
                                leading_colon,
                                pfx,
                                &mod_bindings,
                                &glob_mod_bindings,
                                scope,
                                cur_bindings,
                            ) && let Some(anc) = self.ancestor_mod_frame(&m)
                            {
                                match anc.bare_variant_binding {
                                    RustBareBinding::Target => v_glob_t = true,
                                    RustBareBinding::Other => {}
                                    RustBareBinding::Ambiguous => {
                                        v_glob_t = true;
                                        v_glob_o = true;
                                    }
                                    RustBareBinding::Unknown => {}
                                }
                            } else if pfx
                                .last()
                                .is_some_and(|s| s.starts_with(char::is_uppercase))
                            {
                                // Glob from another enum could bring a same-named variant.
                                v_glob_o = true;
                            }
                        }
                        _ => {}
                    });
                } else if let Some((ident, item_kind)) = Self::item_name_and_kind(item)
                    && Self::clean_ident(ident) == self.old_name
                    && matches!(item_kind, "function" | "constant" | "static" | "struct")
                {
                    v_exp_o = true;
                }
            }
            if v_exp_t && v_exp_o {
                RustBareBinding::Ambiguous
            } else if v_exp_t {
                RustBareBinding::Target
            } else if v_exp_o {
                RustBareBinding::Other
            } else {
                match (v_glob_t, v_glob_o) {
                    (true, true) => RustBareBinding::Ambiguous,
                    (true, false) => RustBareBinding::Target,
                    (false, true) => RustBareBinding::Other,
                    (false, false) => parent
                        .as_ref()
                        .map_or(RustBareBinding::Other, |p| p.bare_variant_binding),
                }
            }
        } else {
            RustBareBinding::Other
        };
        self.scope_frames.push(RustScopeFrame {
            mod_path: (!is_block).then_some(from),
            mod_bindings,
            glob_mod_bindings,
            glob_mods,
            bare_binding,
            bare_variant_binding,
            has_unknown_glob,
        });
    }

    fn push_mod_scope_frame(&mut self, items: &[syn::Item]) {
        if self.active_scope().is_some() {
            let refs: Vec<&syn::Item> = items.iter().collect();
            self.push_scope_frame(&refs, false);
        }
    }

    fn push_block_scope_frame(&mut self, stmts: &[syn::Stmt]) {
        if self.active_scope().is_some() {
            let refs: Vec<&syn::Item> = stmts
                .iter()
                .filter_map(|s| match s {
                    syn::Stmt::Item(item) => Some(item),
                    _ => None,
                })
                .collect();
            self.push_scope_frame(&refs, true);
        }
    }

    fn visit_rust_path<'ast>(
        &mut self,
        qself: Option<&'ast syn::QSelf>,
        path: &'ast syn::Path,
        role: RustPathRole,
    ) {
        if let Some(qs) = qself {
            self.visit_type(&qs.ty);
        }
        for (idx, segment) in path.segments.iter().enumerate() {
            let seg_matches = self.owner_name.is_none()
                || self.path_prefix_matches_owner_or_trait_impl(path, idx + 1);
            let prev = std::mem::replace(&mut self.assoc_owner_matches, seg_matches);
            self.visit_path_arguments(&segment.arguments);
            self.assoc_owner_matches = prev;
        }
        let n = path.segments.len();
        if n == 0 {
            return;
        }
        let leading_colon = path.leading_colon.is_some();
        let seg_prefix = |upto: usize| -> Vec<String> {
            path.segments
                .iter()
                .take(upto)
                .map(|seg| Self::clean_ident(&seg.ident))
                .collect()
        };
        if let Some(qs) = qself {
            if qs.position > 0 && qs.position <= n {
                for (idx, seg) in path.segments.iter().take(qs.position).enumerate() {
                    let want = if idx + 1 < qs.position {
                        self.is_module()
                    } else {
                        matches!(self.def_kind, "trait" | "trait alias")
                    };
                    if want {
                        let allowed = if idx == 0 && !leading_colon {
                            self.bare_target_allowed(&seg.ident)
                        } else {
                            let prefix = seg_prefix(idx);
                            self.qualified_target_allowed(leading_colon, &prefix, &seg.ident)
                        };
                        if allowed {
                            self.record_ident(&seg.ident);
                        }
                    }
                }
                if qs.position < n
                    && self.is_associated_item()
                    && self.assoc_kind != Some(RustAssocKind::Inherent)
                {
                    let owner_matches = self.path_prefix_matches_owner(path, qs.position);
                    if owner_matches && (self.def_kind == "associated type" || qs.position + 1 == n)
                    {
                        self.record_ident(&path.segments[qs.position].ident);
                    }
                }
            } else if qs.position == 0
                && self.is_associated_item()
                && self.qself_ty_matches_owner(&qs.ty)
                && (self.def_kind == "associated type" || n == 1)
            {
                self.record_ident(&path.segments[0].ident);
            }
            return;
        }

        let last = &path.segments[n - 1];
        for (idx, seg) in path.segments.iter().take(n - 1).enumerate() {
            if idx == 0 && !leading_colon && self.is_alias_shadowed() {
                continue;
            }
            let enum_or_non_value_type =
                matches!(self.def_kind, "enum" | "trait" | "trait alias" | "union");
            let match_non_terminal = self.is_module()
                || (self.is_type_like()
                    && idx + 1 == n - 1
                    && !matches!(
                        role,
                        RustPathRole::Module | RustPathRole::Macro | RustPathRole::Trait
                    )
                    && ((enum_or_non_value_type
                        && matches!(role, RustPathRole::Value | RustPathRole::Struct))
                        || !matches!(seg.arguments, syn::PathArguments::None)
                        || Self::clean_ident(&last.ident) != self.old_name))
                || (self.def_kind == "associated type"
                    && idx > 0
                    && !matches!(
                        role,
                        RustPathRole::Module | RustPathRole::Macro | RustPathRole::Trait
                    )
                    && self.path_prefix_matches_owner_or_trait_impl(path, idx));
            if match_non_terminal {
                if idx == 0
                    && !leading_colon
                    && self.is_type_like()
                    && self.is_old_name_type_param()
                {
                    continue;
                }
                let allowed = if self.def_kind == "associated type" {
                    true
                } else if idx == 0 && !leading_colon {
                    self.bare_target_allowed(&seg.ident)
                } else {
                    let prefix = seg_prefix(idx);
                    self.qualified_target_allowed(leading_colon, &prefix, &seg.ident)
                };
                if allowed {
                    if idx == 0
                        && !leading_colon
                        && self.is_type_like()
                        && Self::clean_ident(&seg.ident) == self.old_name
                        && self.is_new_name_type_param()
                    {
                        self.refuse_local_capture(&seg.ident, "type parameter");
                        return;
                    }
                    self.record_ident(&seg.ident);
                }
            }
        }

        let bare = n == 1 && !leading_colon;
        let match_terminal = match role {
            RustPathRole::Module => self.is_module() && !(bare && self.is_alias_shadowed()),
            RustPathRole::Macro => self.def_kind == "macro" && !(bare && self.is_alias_shadowed()),
            RustPathRole::Trait => {
                matches!(self.def_kind, "trait" | "trait alias")
                    && !(bare && self.is_alias_shadowed())
            }
            RustPathRole::Type => {
                (self.is_type_like()
                    && !(bare && (self.is_alias_shadowed() || self.is_old_name_type_param())))
                    || (self.def_kind == "associated type"
                        && n >= 2
                        && self.path_prefix_matches_owner_or_trait_impl(path, n - 1))
            }
            RustPathRole::Struct => {
                matches!(self.def_kind, "struct" | "type" | "variant")
                    && !(bare && (self.is_alias_shadowed() || self.is_old_name_type_param()))
            }
            RustPathRole::Value => {
                if bare && self.is_value_shadowed() {
                    false
                } else if self.is_method() || self.def_kind == "associated constant" {
                    n >= 2 && self.path_prefix_matches_owner_or_trait_impl(path, n - 1)
                } else {
                    matches!(
                        self.def_kind,
                        "function" | "constant" | "static" | "struct" | "type" | "variant"
                    )
                }
            }
        };
        if match_terminal {
            let allowed = if self.is_associated_item() {
                true
            } else if self.def_kind == "variant" {
                if bare {
                    self.bare_variant_allowed(&last.ident)
                } else {
                    self.path_prefix_matches_owner(path, n - 1)
                }
            } else if bare {
                self.bare_target_allowed(&last.ident)
            } else {
                let prefix = seg_prefix(n - 1);
                self.qualified_target_allowed(leading_colon, &prefix, &last.ident)
            };
            if allowed {
                let ident_matches = Self::clean_ident(&last.ident) == self.old_name
                    && (!self.require_raw || last.ident.to_string().starts_with("r#"));
                if bare && ident_matches {
                    if matches!(role, RustPathRole::Value)
                        && matches!(
                            self.def_kind,
                            "function" | "constant" | "static" | "struct" | "variant"
                        )
                        && self.is_new_name_shadowed_local()
                    {
                        self.refuse_local_capture(&last.ident, "local binding");
                        return;
                    }
                    if matches!(role, RustPathRole::Type | RustPathRole::Struct)
                        && self.is_type_like()
                        && self.is_new_name_type_param()
                    {
                        self.refuse_local_capture(&last.ident, "type parameter");
                        return;
                    }
                }
                self.record_ident(&last.ident);
            }
        }
    }

    fn walk_use_tree(
        &mut self,
        tree: &syn::UseTree,
        leading_colon: bool,
        prefix: &mut Vec<String>,
        matched_parent_mod: bool,
    ) {
        match tree {
            syn::UseTree::Path(part) => {
                let mut matched = matched_parent_mod;
                let clean = Self::clean_ident(&part.ident);
                let is_enum_leaf_prefix =
                    self.def_kind == "enum" && !matches!(&*part.tree, syn::UseTree::Path(_));
                if (self.is_module() || is_enum_leaf_prefix) && clean == self.old_name {
                    let allowed = if prefix.is_empty() && !leading_colon {
                        self.bare_target_allowed(&part.ident)
                    } else {
                        self.qualified_target_allowed(leading_colon, prefix, &part.ident)
                    };
                    if allowed {
                        self.record_ident(&part.ident);
                        matched = true;
                    }
                }
                prefix.push(clean);
                self.walk_use_tree(&part.tree, leading_colon, prefix, matched);
                prefix.pop();
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.walk_use_tree(item, leading_colon, prefix, matched_parent_mod);
                }
            }
            syn::UseTree::Glob(_) => {}
            syn::UseTree::Name(name) => {
                let clean = Self::clean_ident(&name.ident);
                if clean != "self"
                    && !self.is_field()
                    && !self.is_associated_item()
                    && (!(self.is_module() || self.def_kind == "enum") || !matched_parent_mod)
                {
                    let allowed = if self.def_kind == "variant" {
                        self.use_prefix_matches_owner_enum(leading_colon, prefix)
                    } else if prefix.is_empty() && !leading_colon {
                        self.bare_target_allowed(&name.ident)
                    } else {
                        self.qualified_target_allowed(leading_colon, prefix, &name.ident)
                    };
                    if allowed {
                        self.record_ident(&name.ident);
                    }
                }
            }
            syn::UseTree::Rename(rename) => {
                let orig = Self::clean_ident(&rename.ident);
                let alias = Self::clean_ident(&rename.rename);
                if orig != "self"
                    && !self.is_field()
                    && !self.is_associated_item()
                    && (!(self.is_module() || self.def_kind == "enum") || !matched_parent_mod)
                {
                    let allowed = if self.def_kind == "variant" {
                        self.use_prefix_matches_owner_enum(leading_colon, prefix)
                    } else if prefix.is_empty() && !leading_colon {
                        self.bare_target_allowed(&rename.ident)
                    } else {
                        self.qualified_target_allowed(leading_colon, prefix, &rename.ident)
                    };
                    if allowed {
                        self.record_ident(&rename.ident);
                    }
                }
                if !self.scope_starts.is_empty() && alias == self.old_name && orig != self.old_name
                {
                    self.bind_local(&rename.rename, None);
                }
            }
        }
    }

    fn visit_fn_signature(&mut self, sig: &syn::Signature) {
        self.visit_generics(&sig.generics);
        for arg in &sig.inputs {
            match arg {
                syn::FnArg::Receiver(recv) => {
                    self.visit_type(&recv.ty);
                }
                syn::FnArg::Typed(pat_type) => {
                    self.visit_type(&pat_type.ty);
                    let ty = self.classify_type(&pat_type.ty);
                    let prev_ty = std::mem::replace(&mut self.pending_pat_type, ty);
                    let prev_match = std::mem::replace(&mut self.in_match_pat, false);
                    self.visit_pat(&pat_type.pat);
                    self.in_match_pat = prev_match;
                    self.pending_pat_type = prev_ty;
                }
            }
        }
        self.visit_return_type(&sig.output);
    }
}

impl<'ast> Visit<'ast> for RustRenameVisitor<'_> {
    fn visit_file(&mut self, node: &'ast syn::File) {
        let alias_shadow = items_have_alias_shadow(&node.items, self.old_name);
        self.item_shadows.push((alias_shadow, false));
        self.push_mod_scope_frame(&node.items);
        let refs: Vec<&syn::Item> = node.items.iter().collect();
        self.check_rust_use_collisions(&refs);
        for item in &node.items {
            self.visit_item(item);
        }
        if self.active_scope().is_some() {
            self.scope_frames.pop();
        }
        self.item_shadows.pop();
    }

    fn visit_attribute(&mut self, _node: &'ast syn::Attribute) {}

    fn visit_lifetime(&mut self, _node: &'ast syn::Lifetime) {}

    fn visit_label(&mut self, _node: &'ast syn::Label) {}

    fn visit_vis_restricted(&mut self, node: &'ast syn::VisRestricted) {
        self.visit_rust_path(None, &node.path, RustPathRole::Module);
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        self.visit_visibility(&node.vis);
        let mut prefix = Vec::new();
        self.walk_use_tree(&node.tree, node.leading_colon.is_some(), &mut prefix, false);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        self.visit_visibility(&node.vis);
        let shadows_old = (self.in_block || !self.scope_starts.is_empty())
            && Self::clean_ident(&node.sig.ident) == self.old_name;
        if shadows_old {
            self.bind_local(&node.sig.ident, None);
        } else if self.def_kind == "function" && self.in_target_def_mod() {
            self.record_ident(&node.sig.ident);
        }
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        let prev_owner = std::mem::replace(&mut self.in_matching_owner, false);
        self.push_type_params(&node.sig.generics);
        self.push_scope();
        if shadows_old {
            self.bind_local(&node.sig.ident, None);
        }
        self.visit_fn_signature(&node.sig);
        self.visit_block(&node.block);
        self.pop_scope();
        self.pop_type_params();
        self.in_matching_owner = prev_owner;
        self.locals_floor = prev_floor;
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        self.visit_visibility(&node.vis);
        if self.is_module() && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        if let Some((_, items)) = &node.content {
            let alias_shadow = items_have_alias_shadow(items, self.old_name);
            self.item_shadows.push((alias_shadow, false));
            self.current_mod.push(Self::clean_ident(&node.ident));
            self.push_mod_scope_frame(items);
            let refs: Vec<&syn::Item> = items.iter().collect();
            self.check_rust_use_collisions(&refs);
            let prev_in_block = std::mem::replace(&mut self.in_block, false);
            let prev_owner = std::mem::replace(&mut self.in_matching_owner, false);
            let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
            for item in items {
                self.visit_item(item);
            }
            self.locals_floor = prev_floor;
            self.in_matching_owner = prev_owner;
            self.in_block = prev_in_block;
            if self.active_scope().is_some() {
                self.scope_frames.pop();
            }
            self.current_mod.pop();
            self.item_shadows.pop();
        }
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        self.visit_visibility(&node.vis);
        if self.def_kind == "struct" && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        let matches_owner = self.is_field()
            && self
                .owner_name
                .is_none_or(|owner| Self::clean_ident(&node.ident) == owner)
            && self.assoc_scope.is_none_or(|scope| {
                !self.in_block
                    && self.in_scope_crate(scope)
                    && self.current_mod == scope.def_mod.path
            });
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        let prev_owner = std::mem::replace(&mut self.in_matching_owner, matches_owner);
        self.visit_generics(&node.generics);
        self.visit_fields(&node.fields);
        self.in_matching_owner = prev_owner;
        self.locals_floor = prev_floor;
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        self.visit_visibility(&node.vis);
        if self.def_kind == "enum" && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        let matches_owner = self.def_kind == "variant"
            && self
                .owner_name
                .is_none_or(|owner| Self::clean_ident(&node.ident) == owner)
            && self.assoc_scope.is_none_or(|scope| {
                !self.in_block
                    && self.in_scope_crate(scope)
                    && self.current_mod == scope.def_mod.path
            });
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        let prev_owner = std::mem::replace(&mut self.in_matching_owner, matches_owner);
        self.visit_generics(&node.generics);
        for variant in &node.variants {
            self.visit_variant(variant);
        }
        self.in_matching_owner = prev_owner;
        self.locals_floor = prev_floor;
    }

    fn visit_item_union(&mut self, node: &'ast syn::ItemUnion) {
        self.visit_visibility(&node.vis);
        if self.def_kind == "union" && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        self.visit_generics(&node.generics);
        self.visit_fields_named(&node.fields);
        self.locals_floor = prev_floor;
    }

    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        self.visit_visibility(&node.vis);
        if self.def_kind == "trait" && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        let matches_owner = match self.assoc_kind {
            Some(RustAssocKind::Inherent) => false,
            Some(RustAssocKind::Trait) => {
                self.owner_name
                    .is_some_and(|owner| Self::clean_ident(&node.ident) == owner)
                    && self.assoc_scope.is_none_or(|scope| {
                        !self.in_block
                            && self.in_scope_crate(scope)
                            && self.current_mod == scope.def_mod.path
                    })
            }
            None => self
                .owner_name
                .is_none_or(|owner| Self::clean_ident(&node.ident) == owner),
        };
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        let prev_owner = std::mem::replace(&mut self.in_matching_owner, matches_owner);
        self.push_type_params(&node.generics);
        self.visit_generics(&node.generics);
        for bound in &node.supertraits {
            self.visit_type_param_bound(bound);
        }
        for item in &node.items {
            self.visit_trait_item(item);
        }
        self.pop_type_params();
        self.in_matching_owner = prev_owner;
        self.locals_floor = prev_floor;
    }

    fn visit_item_trait_alias(&mut self, node: &'ast syn::ItemTraitAlias) {
        self.visit_visibility(&node.vis);
        if self.def_kind == "trait alias" && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        self.visit_generics(&node.generics);
        for bound in &node.bounds {
            self.visit_type_param_bound(bound);
        }
        self.locals_floor = prev_floor;
    }

    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        self.visit_visibility(&node.vis);
        if self.def_kind == "type" && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        self.visit_generics(&node.generics);
        self.visit_type(&node.ty);
        self.locals_floor = prev_floor;
    }

    fn visit_item_const(&mut self, node: &'ast syn::ItemConst) {
        self.visit_visibility(&node.vis);
        let shadows_old = (self.in_block || !self.scope_starts.is_empty())
            && Self::clean_ident(&node.ident) == self.old_name;
        if shadows_old {
            self.bind_local(&node.ident, None);
        } else if self.def_kind == "constant" && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        self.visit_generics(&node.generics);
        self.visit_type(&node.ty);
        self.visit_expr(&node.expr);
        self.locals_floor = prev_floor;
    }

    fn visit_item_static(&mut self, node: &'ast syn::ItemStatic) {
        self.visit_visibility(&node.vis);
        let shadows_old = (self.in_block || !self.scope_starts.is_empty())
            && Self::clean_ident(&node.ident) == self.old_name;
        if shadows_old {
            self.bind_local(&node.ident, None);
        } else if self.def_kind == "static" && self.in_target_def_mod() {
            self.record_ident(&node.ident);
        }
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        self.visit_type(&node.ty);
        self.visit_expr(&node.expr);
        self.locals_floor = prev_floor;
    }

    fn visit_item_macro(&mut self, node: &'ast syn::ItemMacro) {
        if let Some(ident) = &node.ident
            && self.def_kind == "macro"
            && self.in_target_def_mod()
        {
            self.record_ident(ident);
        }
        match &node.ident {
            // A `macro_rules!` body is tokens whose meaning depends on each use.
            Some(ident) => self
                .refuse_opaque_tokens(&node.mac.tokens, &format!("the body of macro `{ident}!`")),
            None => self.visit_macro(&node.mac),
        }
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        let matches_owner = if self.is_field() || self.def_kind == "variant" {
            self.type_matches_owner(&node.self_ty)
        } else {
            match self.assoc_kind {
                Some(RustAssocKind::Inherent) => {
                    node.trait_.is_none() && self.type_matches_owner(&node.self_ty)
                }
                Some(RustAssocKind::Trait) => node
                    .trait_
                    .as_ref()
                    .is_some_and(|(_, path, _)| self.path_matches_owner(path)),
                None => self.owner_name.is_none_or(|owner| {
                    rust_type_tail_ident(&node.self_ty).as_deref() == Some(owner)
                        || node
                            .trait_
                            .as_ref()
                            .and_then(|(_, path, _)| path.segments.last())
                            .is_some_and(|seg| Self::clean_ident(&seg.ident) == owner)
                }),
            }
        };
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        let prev_owner = std::mem::replace(&mut self.in_matching_owner, matches_owner);
        self.push_type_params(&node.generics);
        self.visit_generics(&node.generics);
        if let Some((_, trait_path, _)) = &node.trait_ {
            self.visit_rust_path(None, trait_path, RustPathRole::Trait);
        }
        self.visit_type(&node.self_ty);
        for item in &node.items {
            self.visit_impl_item(item);
        }
        self.pop_type_params();
        self.in_matching_owner = prev_owner;
        self.locals_floor = prev_floor;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        self.visit_visibility(&node.vis);
        if self.is_method() && self.in_matching_owner {
            self.record_ident(&node.sig.ident);
        }
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        self.push_type_params(&node.sig.generics);
        self.push_scope();
        self.visit_fn_signature(&node.sig);
        self.visit_block(&node.block);
        self.pop_scope();
        self.pop_type_params();
        self.locals_floor = prev_floor;
    }

    fn visit_impl_item_type(&mut self, node: &'ast syn::ImplItemType) {
        self.visit_visibility(&node.vis);
        if self.def_kind == "associated type" && self.in_matching_owner {
            self.record_ident(&node.ident);
        }
        self.visit_generics(&node.generics);
        self.visit_type(&node.ty);
    }

    fn visit_impl_item_const(&mut self, node: &'ast syn::ImplItemConst) {
        self.visit_visibility(&node.vis);
        if self.def_kind == "associated constant" && self.in_matching_owner {
            self.record_ident(&node.ident);
        }
        self.visit_generics(&node.generics);
        self.visit_type(&node.ty);
        self.visit_expr(&node.expr);
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        if self.is_method() && self.in_matching_owner {
            self.record_ident(&node.sig.ident);
        }
        let prev_floor = std::mem::replace(&mut self.locals_floor, self.locals.len());
        self.push_type_params(&node.sig.generics);
        self.push_scope();
        self.visit_fn_signature(&node.sig);
        if let Some(block) = &node.default {
            self.visit_block(block);
        }
        self.pop_scope();
        self.pop_type_params();
        self.locals_floor = prev_floor;
    }

    fn visit_trait_item_type(&mut self, node: &'ast syn::TraitItemType) {
        if self.def_kind == "associated type" && self.in_matching_owner {
            self.record_ident(&node.ident);
        }
        self.visit_generics(&node.generics);
        for bound in &node.bounds {
            self.visit_type_param_bound(bound);
        }
        if let Some((_, ty)) = &node.default {
            self.visit_type(ty);
        }
    }

    fn visit_trait_item_const(&mut self, node: &'ast syn::TraitItemConst) {
        if self.def_kind == "associated constant" && self.in_matching_owner {
            self.record_ident(&node.ident);
        }
        self.visit_generics(&node.generics);
        self.visit_type(&node.ty);
        if let Some((_, expr)) = &node.default {
            self.visit_expr(expr);
        }
    }

    fn visit_field(&mut self, node: &'ast syn::Field) {
        self.visit_visibility(&node.vis);
        if self.is_field()
            && (self.owner_name.is_none() || self.in_matching_owner)
            && let Some(ident) = &node.ident
        {
            self.record_ident(ident);
        }
        self.visit_type(&node.ty);
    }

    fn visit_variant(&mut self, node: &'ast syn::Variant) {
        if self.def_kind == "variant" && (self.owner_name.is_none() || self.in_matching_owner) {
            self.record_ident(&node.ident);
        }
        self.visit_fields(&node.fields);
        if let Some((_, expr)) = &node.discriminant {
            self.visit_expr(expr);
        }
    }

    fn visit_field_value(&mut self, node: &'ast syn::FieldValue) {
        let struct_matches = self.owner_name.is_none() || self.in_matching_struct_expr;
        if node.colon_token.is_some() {
            if self.is_field()
                && struct_matches
                && let syn::Member::Named(ident) = &node.member
            {
                self.record_ident(ident);
            }
            self.visit_expr(&node.expr);
        } else if let syn::Member::Named(ident) = &node.member {
            if self.is_field() {
                if struct_matches {
                    self.record_shorthand_field_name(ident);
                }
            } else if matches!(
                self.def_kind,
                "constant" | "static" | "function" | "struct" | "type" | "variant" | "local"
            ) && !self.is_value_shadowed()
                && if self.def_kind == "variant" {
                    self.bare_variant_allowed(ident)
                } else {
                    self.bare_target_allowed(ident)
                }
            {
                if Self::clean_ident(ident) == self.old_name && self.is_new_name_shadowed_local() {
                    self.refuse_local_capture(ident, "local binding");
                } else {
                    self.record_shorthand_field_value(ident);
                }
            }
        }
    }

    fn visit_field_pat(&mut self, node: &'ast syn::FieldPat) {
        let struct_matches = self.owner_name.is_none() || self.in_matching_struct_pat;
        if node.colon_token.is_some() {
            if self.is_field()
                && struct_matches
                && let syn::Member::Named(ident) = &node.member
            {
                self.record_ident(ident);
            }
            self.visit_pat(&node.pat);
        } else {
            if self.is_field()
                && struct_matches
                && let syn::Member::Named(ident) = &node.member
            {
                self.record_shorthand_field_pat_name(ident, &node.pat);
            }
            let prev_match = std::mem::replace(&mut self.in_match_pat, false);
            self.visit_pat(&node.pat);
            self.in_match_pat = prev_match;
        }
    }

    fn visit_expr_field(&mut self, node: &'ast syn::ExprField) {
        self.visit_expr(&node.base);
        if self.is_field()
            && let syn::Member::Named(ident) = &node.member
            && Self::clean_ident(ident) == self.old_name
        {
            match self.classify_receiver(&node.base) {
                ReceiverMatch::ConfirmedMatch => self.record_ident(ident),
                ReceiverMatch::ConfirmedOther => {}
                ReceiverMatch::Unknown => {
                    if self.has_competing_method {
                        if self.error.is_none() {
                            let raw = ident.span().byte_range();
                            let line =
                                syntax_check::line_column(self.text, raw.start + self.offset).0;
                            let owner = self.owner_name.unwrap_or("Struct");
                            self.error = Some(anyhow::anyhow!(
                                "ambiguous field access `.{}` in {}:{line}: multiple structs define `{}` and receiver type cannot be statically confirmed; annotate the receiver type before renaming `{owner}.{}`",
                                self.old_name,
                                self.file,
                                self.old_name,
                                self.old_name,
                            ));
                        }
                    } else {
                        self.record_ident(ident);
                    }
                }
            }
        }
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        self.visit_expr(&node.receiver);
        if self.is_method() && Self::clean_ident(&node.method) == self.old_name {
            match self.classify_receiver(&node.receiver) {
                ReceiverMatch::ConfirmedMatch => self.record_ident(&node.method),
                ReceiverMatch::ConfirmedOther => {}
                ReceiverMatch::Unknown => {
                    // Methods of standard types: `v.len()` may well be `Vec::len`.
                    const STD_METHODS: &[&str] = &[
                        "abs",
                        "add",
                        "all",
                        "and_then",
                        "any",
                        "append",
                        "as_bytes",
                        "as_mut",
                        "as_path",
                        "as_ptr",
                        "as_ref",
                        "as_slice",
                        "as_str",
                        "binary_search",
                        "borrow",
                        "borrow_mut",
                        "by_ref",
                        "bytes",
                        "call",
                        "capacity",
                        "chain",
                        "chars",
                        "checked_add",
                        "checked_sub",
                        "chunks",
                        "clear",
                        "clone",
                        "clone_from",
                        "cloned",
                        "cmp",
                        "collect",
                        "compare_exchange",
                        "concat",
                        "contains",
                        "contains_key",
                        "copied",
                        "count",
                        "dedup",
                        "default",
                        "deref",
                        "deref_mut",
                        "display",
                        "div",
                        "drain",
                        "drop",
                        "ends_with",
                        "entry",
                        "enumerate",
                        "eq",
                        "err",
                        "exists",
                        "expect",
                        "extend",
                        "extension",
                        "fetch_add",
                        "fetch_sub",
                        "file_name",
                        "fill",
                        "filter",
                        "filter_map",
                        "find",
                        "first",
                        "flat_map",
                        "flatten",
                        "flush",
                        "fmt",
                        "fold",
                        "for_each",
                        "from",
                        "get",
                        "get_mut",
                        "get_or_insert_with",
                        "hash",
                        "index",
                        "index_mut",
                        "insert",
                        "inspect",
                        "into",
                        "into_iter",
                        "is_dir",
                        "is_empty",
                        "is_err",
                        "is_file",
                        "is_none",
                        "is_ok",
                        "is_some",
                        "iter",
                        "iter_mut",
                        "join",
                        "keys",
                        "last",
                        "len",
                        "lines",
                        "load",
                        "lock",
                        "map",
                        "map_err",
                        "max",
                        "max_by_key",
                        "min",
                        "min_by_key",
                        "mul",
                        "ne",
                        "neg",
                        "new",
                        "next",
                        "not",
                        "ok",
                        "ok_or",
                        "or_else",
                        "or_insert",
                        "or_insert_with",
                        "parent",
                        "parse",
                        "partial_cmp",
                        "peek",
                        "poll",
                        "pop",
                        "pop_back",
                        "pop_front",
                        "position",
                        "pow",
                        "product",
                        "push",
                        "push_back",
                        "push_front",
                        "push_str",
                        "read",
                        "recv",
                        "remove",
                        "replace",
                        "reserve",
                        "resize",
                        "retain",
                        "rev",
                        "reverse",
                        "saturating_sub",
                        "send",
                        "set",
                        "size_hint",
                        "skip",
                        "sort",
                        "sort_by",
                        "sort_by_key",
                        "sort_unstable",
                        "split",
                        "split_at",
                        "split_off",
                        "splitn",
                        "starts_with",
                        "step_by",
                        "store",
                        "sub",
                        "sum",
                        "swap",
                        "take",
                        "to_lowercase",
                        "to_owned",
                        "to_path_buf",
                        "to_str",
                        "to_string",
                        "to_uppercase",
                        "to_vec",
                        "trim",
                        "truncate",
                        "try_from",
                        "try_into",
                        "unwrap",
                        "unwrap_or",
                        "unwrap_or_default",
                        "unwrap_or_else",
                        "values",
                        "values_mut",
                        "wait",
                        "windows",
                        "wrapping_add",
                        "write",
                        "zip",
                    ];
                    let std_method = STD_METHODS.contains(&self.old_name);
                    if self.has_competing_method || std_method {
                        if self.error.is_none() {
                            let raw = node.method.span().byte_range();
                            let line =
                                syntax_check::line_column(self.text, raw.start + self.offset).0;
                            let owner = self.owner_name.unwrap_or("Type");
                            let who = if self.has_competing_method {
                                "multiple types define"
                            } else {
                                "standard library types also define"
                            };
                            self.error = Some(anyhow::anyhow!(
                                "ambiguous method call `.{}()` in {}:{line}: {who} `{}` and receiver type cannot be statically confirmed; annotate the receiver type or use UFCS `{}::{}(...)` before renaming",
                                self.old_name,
                                self.file,
                                self.old_name,
                                owner,
                                self.old_name,
                            ));
                        }
                    } else {
                        self.record_ident(&node.method);
                    }
                }
            }
        }
        if let Some(turbo) = &node.turbofish {
            self.visit_angle_bracketed_generic_arguments(turbo);
        }
        for arg in &node.args {
            self.visit_expr(arg);
        }
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        self.visit_rust_path(node.qself.as_ref(), &node.path, RustPathRole::Value);
    }

    fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
        self.visit_rust_path(node.qself.as_ref(), &node.path, RustPathRole::Struct);
        let matches = self.path_matches_owner(&node.path);
        let prev = std::mem::replace(&mut self.in_matching_struct_expr, matches);
        for field in &node.fields {
            self.visit_field_value(field);
        }
        self.in_matching_struct_expr = prev;
        if let Some(rest) = &node.rest {
            self.visit_expr(rest);
        }
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        self.visit_rust_path(node.qself.as_ref(), &node.path, RustPathRole::Type);
    }

    fn visit_trait_bound(&mut self, node: &'ast syn::TraitBound) {
        self.visit_rust_path(None, &node.path, RustPathRole::Trait);
    }

    fn visit_assoc_type(&mut self, node: &'ast syn::AssocType) {
        if self.def_kind == "associated type" && self.assoc_owner_matches {
            self.record_ident(&node.ident);
        }
        if let Some(generics) = &node.generics {
            self.visit_angle_bracketed_generic_arguments(generics);
        }
        self.visit_type(&node.ty);
    }

    fn visit_assoc_const(&mut self, node: &'ast syn::AssocConst) {
        if self.def_kind == "associated constant" && self.assoc_owner_matches {
            self.record_ident(&node.ident);
        }
        if let Some(generics) = &node.generics {
            self.visit_angle_bracketed_generic_arguments(generics);
        }
        self.visit_expr(&node.value);
    }

    fn visit_pat_struct(&mut self, node: &'ast syn::PatStruct) {
        self.visit_rust_path(node.qself.as_ref(), &node.path, RustPathRole::Struct);
        let matches = self.path_matches_owner(&node.path);
        let prev_struct = std::mem::replace(&mut self.in_matching_struct_pat, matches);
        let prev_ty = self.pending_pat_type.take();
        for field in &node.fields {
            self.visit_field_pat(field);
        }
        self.pending_pat_type = prev_ty;
        self.in_matching_struct_pat = prev_struct;
    }

    fn visit_pat_tuple_struct(&mut self, node: &'ast syn::PatTupleStruct) {
        self.visit_rust_path(node.qself.as_ref(), &node.path, RustPathRole::Struct);
        let prev_ty = self.pending_pat_type.take();
        for elem in &node.elems {
            self.visit_pat(elem);
        }
        self.pending_pat_type = prev_ty;
    }

    fn visit_pat_tuple(&mut self, node: &'ast syn::PatTuple) {
        let prev_ty = self.pending_pat_type.take();
        for elem in &node.elems {
            self.visit_pat(elem);
        }
        self.pending_pat_type = prev_ty;
    }

    fn visit_pat_slice(&mut self, node: &'ast syn::PatSlice) {
        let prev_ty = self.pending_pat_type.take();
        for elem in &node.elems {
            self.visit_pat(elem);
        }
        self.pending_pat_type = prev_ty;
    }

    fn visit_pat_ident(&mut self, node: &'ast syn::PatIdent) {
        let bare_match_pat = self.in_match_pat
            && node.by_ref.is_none()
            && node.mutability.is_none()
            && node.subpat.is_none();
        if bare_match_pat
            && !self.is_value_shadowed()
            && (self.def_kind == "constant"
                || self.def_kind == "variant"
                || (self.def_kind == "struct" && self.old_name.starts_with(char::is_uppercase)))
            && Self::clean_ident(&node.ident) == self.old_name
        {
            let allowed = if self.def_kind == "variant" {
                self.bare_variant_allowed(&node.ident)
            } else {
                self.bare_target_allowed(&node.ident)
            };
            if allowed {
                self.record_ident(&node.ident);
                return;
            }
            if self.def_kind != "variant" {
                return;
            }
        }
        let ty = self.pending_pat_type.clone();
        self.bind_local(&node.ident, ty);
        if let Some((_, subpat)) = &node.subpat {
            self.visit_pat(subpat);
        }
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        let mut inferred = None;
        let is_let_else = node.init.as_ref().is_some_and(|i| i.diverge.is_some());
        if let Some(init) = &node.init {
            self.visit_expr(&init.expr);
            inferred = self.classify_expr(&init.expr);
            if let Some((_, diverge)) = &init.diverge {
                self.visit_expr(diverge);
            }
        }
        let prev_match = std::mem::replace(&mut self.in_match_pat, is_let_else);
        match &node.pat {
            syn::Pat::Type(pt) => {
                self.visit_type(&pt.ty);
                let ty = self.classify_type(&pt.ty).or(inferred);
                let prev_ty = std::mem::replace(&mut self.pending_pat_type, ty);
                self.visit_pat(&pt.pat);
                self.pending_pat_type = prev_ty;
            }
            _ => {
                let prev_ty = std::mem::replace(&mut self.pending_pat_type, inferred);
                self.visit_pat(&node.pat);
                self.pending_pat_type = prev_ty;
            }
        }
        self.in_match_pat = prev_match;
    }

    fn visit_block(&mut self, node: &'ast syn::Block) {
        let (block_alias, block_val_item) = stmts_have_item_shadow(&node.stmts, self.old_name);
        let (prev_alias, prev_val) = self.item_shadows.last().copied().unwrap_or((false, false));
        self.item_shadows
            .push((prev_alias || block_alias, prev_val || block_val_item));
        self.push_block_scope_frame(&node.stmts);
        let block_items: Vec<&syn::Item> = node
            .stmts
            .iter()
            .filter_map(|s| match s {
                syn::Stmt::Item(item) => Some(item),
                _ => None,
            })
            .collect();
        self.check_rust_use_collisions(&block_items);
        let prev_in_block = std::mem::replace(&mut self.in_block, true);
        self.push_scope();
        for stmt in &node.stmts {
            self.visit_stmt(stmt);
        }
        self.pop_scope();
        self.in_block = prev_in_block;
        if self.active_scope().is_some() {
            self.scope_frames.pop();
        }
        self.item_shadows.pop();
    }

    fn visit_expr_let(&mut self, node: &'ast syn::ExprLet) {
        self.visit_expr(&node.expr);
        let prev_match = std::mem::replace(&mut self.in_match_pat, true);
        self.visit_pat(&node.pat);
        self.in_match_pat = prev_match;
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        self.push_scope();
        self.visit_expr(&node.cond);
        self.visit_block(&node.then_branch);
        self.pop_scope();
        if let Some((_, else_expr)) = &node.else_branch {
            self.visit_expr(else_expr);
        }
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        self.push_scope();
        self.visit_expr(&node.cond);
        self.visit_block(&node.body);
        self.pop_scope();
    }

    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        self.visit_expr(&node.expr);
        self.push_scope();
        let prev_match = std::mem::replace(&mut self.in_match_pat, false);
        self.visit_pat(&node.pat);
        self.in_match_pat = prev_match;
        self.visit_block(&node.body);
        self.pop_scope();
    }

    fn visit_arm(&mut self, node: &'ast syn::Arm) {
        self.push_scope();
        let prev_match = std::mem::replace(&mut self.in_match_pat, true);
        self.visit_pat(&node.pat);
        self.in_match_pat = prev_match;
        if let Some((_, guard)) = &node.guard {
            self.visit_expr(guard);
        }
        self.visit_expr(&node.body);
        self.pop_scope();
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.push_scope();
        let prev_match = std::mem::replace(&mut self.in_match_pat, false);
        for input in &node.inputs {
            match input {
                syn::Pat::Type(pt) => {
                    self.visit_type(&pt.ty);
                    let ty = self.classify_type(&pt.ty);
                    let prev_ty = std::mem::replace(&mut self.pending_pat_type, ty);
                    self.visit_pat(&pt.pat);
                    self.pending_pat_type = prev_ty;
                }
                _ => {
                    let prev_ty = self.pending_pat_type.take();
                    self.visit_pat(input);
                    self.pending_pat_type = prev_ty;
                }
            }
        }
        self.in_match_pat = prev_match;
        self.visit_return_type(&node.output);
        self.visit_expr(&node.body);
        self.pop_scope();
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.visit_rust_path(None, &mac.path, RustPathRole::Macro);
        let mac_name = mac
            .path
            .segments
            .last()
            .map(|seg| Self::clean_ident(&seg.ident))
            .unwrap_or_default();
        let opaque = format!("an invocation of macro `{mac_name}!`");
        if mac_name == "matches" {
            if let Ok((expr, pat, guard)) = mac.parse_body_with(
                |input: syn::parse::ParseStream<'_>| -> syn::Result<(
                    syn::Expr,
                    syn::Pat,
                    Option<syn::Expr>,
                )> {
                    let expr: syn::Expr = input.parse()?;
                    let _: syn::Token![,] = input.parse()?;
                    let pat = syn::Pat::parse_multi_with_leading_vert(input)?;
                    let guard = if input.peek(syn::Token![if]) {
                        let _: syn::Token![if] = input.parse()?;
                        Some(input.parse::<syn::Expr>()?)
                    } else {
                        None
                    };
                    let _ = input.parse::<Option<syn::Token![,]>>();
                    if !input.is_empty() {
                        return Err(input.error("unexpected trailing tokens in matches!"));
                    }
                    Ok((expr, pat, guard))
                },
            ) {
                self.visit_expr(&expr);
                self.push_scope();
                let prev_match = std::mem::replace(&mut self.in_match_pat, true);
                self.visit_pat(&pat);
                self.in_match_pat = prev_match;
                if let Some(guard) = &guard {
                    self.visit_expr(guard);
                }
                self.pop_scope();
            } else {
                self.refuse_opaque_invocation_tokens(&mac.tokens, &opaque);
            }
            return;
        }
        // The argument that holds the format string of a macro that formats.
        let format_at = match mac_name.as_str() {
            "format" | "format_args" | "print" | "println" | "eprint" | "eprintln" | "panic"
            | "unreachable" | "todo" | "unimplemented" | "anyhow" | "bail" => Some(0),
            "write" | "writeln" | "assert" | "debug_assert" | "ensure" => Some(1),
            "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" => Some(2),
            _ => None,
        };
        // `log` and `tracing` events: fields, then a format string and its arguments.
        let logging = matches!(
            mac_name.as_str(),
            "trace" | "debug" | "info" | "warn" | "error"
        );
        let standard = format_at.is_some() || logging || matches!(mac_name.as_str(), "dbg" | "vec");
        if !standard {
            self.refuse_opaque_invocation_tokens(&mac.tokens, &opaque);
            return;
        }
        if let Ok(expressions) = mac.parse_body_with(
            syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated,
        ) {
            let mut named = false;
            for expr in &expressions {
                match expr {
                    syn::Expr::Assign(assign) if matches!(assign.left.as_ref(), syn::Expr::Path(p) if p.path.segments.len() == 1) =>
                    {
                        named |= matches!(assign.left.as_ref(), syn::Expr::Path(p) if Self::clean_ident(&p.path.segments[0].ident) == self.old_name);
                        self.visit_expr(&assign.right);
                    }
                    _ => self.visit_expr(expr),
                }
            }
            let format = match format_at {
                Some(at) => expressions.iter().nth(at),
                None if logging => expressions.iter().find(|expr| {
                    matches!(
                        expr,
                        syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(_),
                            ..
                        })
                    )
                }),
                None => None,
            };
            if let Some(syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(lit),
                ..
            })) = format
            {
                // A named argument of the same name is what `{name}` means; a
                // logging field is not, so the capture is ambiguous there.
                if !named {
                    self.visit_format_captures(lit);
                } else if logging {
                    self.refuse_opaque_invocation_tokens(&mac.tokens, &opaque);
                }
            }
        } else if mac_name == "vec"
            && let Ok((elem, count)) = mac.parse_body_with(
                |input: syn::parse::ParseStream<'_>| -> syn::Result<(syn::Expr, syn::Expr)> {
                    let elem: syn::Expr = input.parse()?;
                    let _: syn::Token![;] = input.parse()?;
                    let count: syn::Expr = input.parse()?;
                    if !input.is_empty() {
                        return Err(input.error("unexpected trailing tokens in vec!"));
                    }
                    Ok((elem, count))
                },
            )
        {
            self.visit_expr(&elem);
            self.visit_expr(&count);
        } else {
            self.refuse_opaque_invocation_tokens(&mac.tokens, &opaque);
        }
    }
}

impl RustRenameVisitor<'_> {
    /// Records the format string's captures of the target, `{NAME}`, `{NAME:?}`
    /// and `NAME$` widths, which name it as a bare value would.
    fn visit_format_captures(&mut self, lit: &syn::LitStr) {
        if self.require_raw {
            return;
        }
        let raw = lit.span().byte_range();
        let start = raw.start + self.offset;
        let Some(token) = self.text.get(start..raw.end + self.offset) else {
            return;
        };
        let Some((from, to, escapes)) = string_literal_content(token) else {
            return;
        };
        let content = &token[from..to];
        let captures: Vec<Range<usize>> = format_captures(content, escapes)
            .into_iter()
            .filter(|range| &content[range.clone()] == self.old_name)
            .collect();
        // An escape such as `\u{7b}` can spell a brace the source text hides.
        let cooked = lit.value();
        let cooked_captures = format_captures(&cooked, false)
            .into_iter()
            .filter(|range| &cooked[range.clone()] == self.old_name)
            .count();
        if cooked_captures != captures.len() {
            self.refuse_at(start, "a format string whose escapes spell braces");
            return;
        }
        let value = matches!(
            self.def_kind,
            "function" | "constant" | "static" | "struct" | "type" | "variant"
        );
        if captures.is_empty() || !value || self.is_value_shadowed() {
            return;
        }
        let ident = syn::Ident::new(self.old_name, lit.span());
        if self.def_kind == "variant" || self.bare_target_allowed(&ident) {
            if self.is_new_name_shadowed_local() {
                self.refuse_local_capture(&ident, "local binding");
                return;
            }
            for range in captures {
                self.spans
                    .push((start + from + range.start..start + from + range.end, None));
            }
        }
    }

    /// Fails the rename when `tokens` in a `macro_rules!` definition body name
    /// the target (since a macro body expands in arbitrary call-site scopes).
    fn refuse_opaque_tokens(&mut self, tokens: &proc_macro2::TokenStream, what: &str) {
        if self.error.is_none()
            && let Some(span) = opaque_mention(tokens, self.old_name, self.require_raw)
        {
            self.refuse_at(span.byte_range().start + self.offset, what);
        }
    }

    /// Fails the rename when a macro invocation's opaque token stream contains a
    /// token that could plausibly resolve to the target symbol in the current
    /// lexical and module scope.
    fn refuse_opaque_invocation_tokens(&mut self, tokens: &proc_macro2::TokenStream, what: &str) {
        if self.error.is_none()
            && let Some(span) = self.opaque_invocation_mention(tokens)
        {
            self.refuse_at(span.byte_range().start + self.offset, what);
        }
    }

    fn macro_bare_could_match(&self, macro_has_use: bool) -> bool {
        if self.def_kind == "macro" {
            return true;
        }
        if self.target_scope.is_none() {
            return true;
        }
        // A local variable / parameter / closure arg shadows value-namespace items
        // (functions, constants, statics) without shadowing types or modules.
        if matches!(self.def_kind, "function" | "constant" | "static") && self.is_value_shadowed() {
            return false;
        }
        let Some(frame) = self.scope_frames.last() else {
            return true;
        };
        match frame.bare_binding {
            RustBareBinding::Target | RustBareBinding::Ambiguous => true,
            RustBareBinding::Other => false,
            RustBareBinding::Unknown => frame.has_unknown_glob || macro_has_use,
        }
    }

    fn macro_qualified_could_match(
        &self,
        leading_colon: bool,
        prefix: &[String],
        macro_has_use: bool,
    ) -> bool {
        let Some(scope) = self.target_scope else {
            return true;
        };
        if prefix.is_empty() {
            return leading_colon && self.is_module();
        }
        let empty = BTreeMap::new();
        let (bindings, glob_bindings, glob_mods, has_unknown_glob) = self
            .scope_frames
            .last()
            .map_or((&empty, &empty, &[][..], false), |f| {
                (
                    &f.mod_bindings,
                    &f.glob_mod_bindings,
                    f.glob_mods.as_slice(),
                    f.has_unknown_glob,
                )
            });
        match self.classify_prefix_with_bindings_in(
            scope,
            leading_colon,
            prefix,
            bindings,
            glob_bindings,
            glob_mods,
            has_unknown_glob,
            None,
        ) {
            RustModMatch::Target | RustModMatch::Ambiguous => true,
            RustModMatch::Other => {
                // If an unknown glob or a `use` inside the macro itself could have
                // imported the leading module segment, fail closed conservatively.
                (has_unknown_glob || macro_has_use)
                    && !leading_colon
                    && !Self::prefix_is_type_like(prefix)
                    && !matches!(
                        prefix[0].as_str(),
                        "crate" | "self" | "super" | "std" | "core" | "alloc"
                    )
                    && !scope.known_crates.contains(&prefix[0])
                    && Self::lookup_binding_in(bindings, glob_bindings, &prefix[0]).is_none()
            }
        }
    }

    fn opaque_invocation_mention(
        &self,
        tokens: &proc_macro2::TokenStream,
    ) -> Option<proc_macro2::Span> {
        #[derive(Clone)]
        enum InheritedPrefix {
            Exact(bool, Vec<String>),
            Opaque,
        }

        fn is_punct(trees: &[proc_macro2::TokenTree], idx: usize, ch: char) -> bool {
            matches!(
                trees.get(idx),
                Some(proc_macro2::TokenTree::Punct(p)) if p.as_char() == ch
            )
        }

        fn is_joint_punct(trees: &[proc_macro2::TokenTree], idx: usize, ch: char) -> bool {
            matches!(
                trees.get(idx),
                Some(proc_macro2::TokenTree::Punct(p))
                    if p.as_char() == ch && p.spacing() == proc_macro2::Spacing::Joint
            )
        }

        fn has_double_colon_before(trees: &[proc_macro2::TokenTree], idx: usize) -> bool {
            idx >= 2 && is_joint_punct(trees, idx - 2, ':') && is_punct(trees, idx - 1, ':')
        }

        fn has_single_dot_before(trees: &[proc_macro2::TokenTree], idx: usize) -> bool {
            idx >= 1
                && is_punct(trees, idx - 1, '.')
                && !(idx >= 2 && is_joint_punct(trees, idx - 2, '.'))
        }

        fn extract_prefix(
            trees: &[proc_macro2::TokenTree],
            colon_start: usize,
            inherited: Option<&InheritedPrefix>,
        ) -> InheritedPrefix {
            let mut rev_segs: Vec<String> = Vec::new();
            let mut pos = colon_start;
            let mut leading_colon = false;
            loop {
                if pos == 0 {
                    leading_colon = true;
                    break;
                }
                match &trees[pos - 1] {
                    proc_macro2::TokenTree::Ident(seg) => {
                        let raw = seg.to_string();
                        if !raw.starts_with("r#")
                            && is_language_keyword(&raw, true, None)
                            && !matches!(raw.as_str(), "crate" | "self" | "super" | "Self")
                        {
                            leading_colon = true;
                            break;
                        }
                        if pos >= 2
                            && (is_punct(trees, pos - 2, '$') || is_punct(trees, pos - 2, '.'))
                        {
                            return InheritedPrefix::Opaque;
                        }
                        rev_segs.push(RustRenameVisitor::clean_ident(seg));
                        pos -= 1;
                        if pos >= 2
                            && is_joint_punct(trees, pos - 2, ':')
                            && is_punct(trees, pos - 1, ':')
                        {
                            pos -= 2;
                        } else {
                            break;
                        }
                    }
                    proc_macro2::TokenTree::Punct(p)
                        if matches!(
                            p.as_char(),
                            ',' | ';'
                                | '='
                                | '+'
                                | '-'
                                | '*'
                                | '/'
                                | '%'
                                | '&'
                                | '|'
                                | '^'
                                | '!'
                                | '<'
                                | ':'
                                | '?'
                        ) || (p.as_char() == '>'
                            && pos >= 2
                            && (is_joint_punct(trees, pos - 2, '=')
                                || is_joint_punct(trees, pos - 2, '-')))
                            || (p.as_char() == '.'
                                && pos >= 2
                                && is_joint_punct(trees, pos - 2, '.')) =>
                    {
                        leading_colon = true;
                        break;
                    }
                    _ => return InheritedPrefix::Opaque,
                }
            }
            rev_segs.reverse();
            if !leading_colon && let Some(inh) = inherited {
                return match inh {
                    InheritedPrefix::Opaque => InheritedPrefix::Opaque,
                    InheritedPrefix::Exact(inh_lc, inh_segs) => {
                        let mut combined = inh_segs.clone();
                        combined.extend(rev_segs);
                        InheritedPrefix::Exact(*inh_lc, combined)
                    }
                };
            }
            InheritedPrefix::Exact(leading_colon, rev_segs)
        }

        fn tokens_contain_use_kw(tokens: &proc_macro2::TokenStream) -> bool {
            let trees: Vec<proc_macro2::TokenTree> = tokens.clone().into_iter().collect();
            for (i, tree) in trees.iter().enumerate() {
                match tree {
                    proc_macro2::TokenTree::Ident(ident)
                        if ident == "use"
                            && !(i >= 1
                                && (is_punct(&trees, i - 1, '$')
                                    || is_punct(&trees, i - 1, '.')))
                            && !has_double_colon_before(&trees, i) =>
                    {
                        return true;
                    }
                    proc_macro2::TokenTree::Group(group) => {
                        if tokens_contain_use_kw(&group.stream()) {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            false
        }

        fn scan(
            visitor: &RustRenameVisitor<'_>,
            tokens: &proc_macro2::TokenStream,
            inherited: Option<&InheritedPrefix>,
            macro_has_use: bool,
        ) -> Option<proc_macro2::Span> {
            let trees: Vec<proc_macro2::TokenTree> = tokens.clone().into_iter().collect();
            for (i, tree) in trees.iter().enumerate() {
                match tree {
                    proc_macro2::TokenTree::Group(group) => {
                        let child_prefix = if group.delimiter() == proc_macro2::Delimiter::Brace
                            && has_double_colon_before(&trees, i)
                        {
                            Some(extract_prefix(&trees, i - 2, inherited))
                        } else {
                            None
                        };
                        if let Some(span) = scan(
                            visitor,
                            &group.stream(),
                            child_prefix.as_ref(),
                            macro_has_use,
                        ) {
                            return Some(span);
                        }
                    }
                    proc_macro2::TokenTree::Ident(ident) => {
                        let text = ident.to_string();
                        let clean = text.strip_prefix("r#").unwrap_or(&text);
                        if clean != visitor.old_name
                            || (visitor.require_raw && !text.starts_with("r#"))
                        {
                            continue;
                        }
                        if i >= 1
                            && (is_punct(&trees, i - 1, '$') || is_joint_punct(&trees, i - 1, '\''))
                        {
                            continue;
                        }
                        if has_single_dot_before(&trees, i) {
                            if visitor.is_method() || visitor.is_field() {
                                return Some(ident.span());
                            }
                            continue;
                        }
                        if has_double_colon_before(&trees, i) {
                            match extract_prefix(&trees, i - 2, inherited) {
                                InheritedPrefix::Opaque => return Some(ident.span()),
                                InheritedPrefix::Exact(lc, prefix) => {
                                    if visitor.macro_qualified_could_match(
                                        lc,
                                        &prefix,
                                        macro_has_use,
                                    ) {
                                        return Some(ident.span());
                                    }
                                }
                            }
                        } else if let Some(inh) = inherited {
                            match inh {
                                InheritedPrefix::Opaque => return Some(ident.span()),
                                InheritedPrefix::Exact(lc, prefix) => {
                                    if visitor.macro_qualified_could_match(
                                        *lc,
                                        prefix,
                                        macro_has_use,
                                    ) {
                                        return Some(ident.span());
                                    }
                                }
                            }
                        } else if visitor.macro_bare_could_match(macro_has_use) {
                            return Some(ident.span());
                        }
                    }
                    proc_macro2::TokenTree::Literal(literal) if !visitor.require_raw => {
                        let text = literal.to_string();
                        if let Some((from, to, escapes)) = string_literal_content(&text)
                            && format_captures(&text[from..to], escapes)
                                .into_iter()
                                .any(|range| &text[from..to][range] == visitor.old_name)
                        {
                            let value_kind = matches!(
                                visitor.def_kind,
                                "function" | "constant" | "static" | "struct" | "type" | "variant"
                            );
                            if value_kind
                                && !visitor.is_value_shadowed()
                                && (visitor.def_kind == "variant"
                                    || visitor.macro_bare_could_match(macro_has_use))
                            {
                                return Some(literal.span());
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        }

        let macro_has_use = tokens_contain_use_kw(tokens);
        scan(self, tokens, None, macro_has_use)
    }

    fn refuse_at(&mut self, at: usize, what: &str) {
        if self.error.is_some() {
            return;
        }
        let line = syntax_check::line_column(self.text, at).0;
        self.error = Some(anyhow::anyhow!(
            "`{}` occurs in {what} at {}:{line}, whose tokens rename cannot resolve; edit that use by hand before renaming",
            self.old_name,
            self.file,
        ));
    }
}

/// The fields of the one struct named `owner` among `items` and their inline
/// modules, by name or tuple index, or none when there is not exactly one.
fn rust_struct_fields(items: &[syn::Item], owner: &str) -> BTreeMap<String, syn::Type> {
    fn find<'i>(items: &'i [syn::Item], owner: &str, found: &mut Vec<&'i syn::ItemStruct>) {
        for item in items {
            match item {
                syn::Item::Struct(node) if node.ident == owner => found.push(node),
                syn::Item::Mod(node) => {
                    if let Some((_, content)) = &node.content {
                        find(content, owner, found);
                    }
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    find(items, owner, &mut found);
    let [node] = found.as_slice() else {
        return BTreeMap::new();
    };
    // A field of a generic parameter's type can hold anything.
    let params: Vec<String> = node
        .generics
        .type_params()
        .map(|param| param.ident.to_string())
        .collect();
    node.fields
        .iter()
        .enumerate()
        .filter(|(_, field)| {
            !params
                .iter()
                .any(|param| rust_type_mentions_ident(&field.ty, param))
        })
        .map(|(at, field)| {
            let key = field
                .ident
                .as_ref()
                .map_or_else(|| at.to_string(), ToString::to_string);
            (key, field.ty.clone())
        })
        .collect()
}

/// The content of a string literal token as `(start, end, escapes)`: byte
/// offsets within `token`, and whether backslash escapes apply.
fn string_literal_content(token: &str) -> Option<(usize, usize, bool)> {
    if let Some(rest) = token.strip_prefix('r') {
        let hashes = rest.bytes().take_while(|&b| b == b'#').count();
        let from = hashes + 2;
        let to = token.len().checked_sub(hashes + 1)?;
        (rest.as_bytes().get(hashes) == Some(&b'"') && from <= to).then_some((from, to, false))
    } else if token.len() >= 2 && token.starts_with('"') && token.ends_with('"') {
        Some((1, token.len() - 1, true))
    } else {
        None
    }
}

/// Byte ranges in a format string of the names it captures from scope: the
/// argument of `{name}` or `{name:spec}`, and `name$` widths and precisions.
/// `escapes` skips backslash escapes, as in the source of a non-raw literal.
fn format_captures(content: &str, escapes: bool) -> Vec<Range<usize>> {
    let word_char = |c: char| c == '_' || c.is_alphanumeric();
    let named =
        |word: &str| word.starts_with(|c: char| c == '_' || c.is_alphabetic()) && word != "_";
    let word_end = |from: usize| {
        content[from..]
            .char_indices()
            .find(|&(_, c)| !word_char(c))
            .map_or(content.len(), |(at, _)| from + at)
    };
    let mut captures = Vec::new();
    let mut chars = content.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let next = chars.peek().map(|&(_, c)| c);
        match ch {
            '\\' if escapes => {
                if let Some((_, 'u')) = chars.next() {
                    for (_, c) in chars.by_ref() {
                        if c == '}' {
                            break;
                        }
                    }
                }
            }
            '{' | '}' if next == Some(ch) => {
                chars.next();
            }
            '{' => {
                let end = word_end(at + 1);
                if named(&content[at + 1..end]) {
                    captures.push(at + 1..end);
                }
                let close = content[end..].find('}').map_or(content.len(), |i| end + i);
                if content[end..close].starts_with(':') {
                    let mut i = end + 1;
                    while i < close {
                        let stop = word_end(i);
                        if stop > i {
                            if content[stop..close].starts_with('$') && named(&content[i..stop]) {
                                captures.push(i..stop);
                            }
                            i = stop;
                        } else {
                            i += content[i..].chars().next().map_or(1, char::len_utf8);
                        }
                    }
                }
                while chars.peek().is_some_and(|&(pos, _)| pos <= close) {
                    chars.next();
                }
            }
            _ => {}
        }
    }
    captures
}

/// The first token in `tokens` that names `old_name`: an identifier other than
/// a `$name` macro variable, or a string literal that captures it in a format.
fn opaque_mention(
    tokens: &proc_macro2::TokenStream,
    old_name: &str,
    require_raw: bool,
) -> Option<proc_macro2::Span> {
    let mut after_dollar = false;
    for tree in tokens.clone() {
        match &tree {
            proc_macro2::TokenTree::Ident(ident) if !after_dollar => {
                let text = ident.to_string();
                let clean = text.strip_prefix("r#").unwrap_or(&text);
                if clean == old_name && (!require_raw || text.starts_with("r#")) {
                    return Some(ident.span());
                }
            }
            proc_macro2::TokenTree::Group(group) => {
                if let Some(span) = opaque_mention(&group.stream(), old_name, require_raw) {
                    return Some(span);
                }
            }
            proc_macro2::TokenTree::Literal(literal) if !require_raw => {
                let text = literal.to_string();
                if let Some((from, to, escapes)) = string_literal_content(&text)
                    && format_captures(&text[from..to], escapes)
                        .into_iter()
                        .any(|range| &text[from..to][range] == old_name)
                {
                    return Some(literal.span());
                }
            }
            _ => {}
        }
        after_dollar = matches!(&tree, proc_macro2::TokenTree::Punct(p) if p.as_char() == '$');
    }
    None
}

/// Locates every AST-role-verified Rust identifier occurrence of `old_name`
/// using `syn::visit::Visit`, skipping attributes, comments, strings,
/// lifetimes, labels, unrelated fields/methods/owners, non-module path
/// prefixes, bare keywords when renaming raw identifiers, and shadowed
/// locals or module-level `use ... as` aliases, while isolating module scopes
/// and failing closed on ambiguous references when competing definitions exist.
#[allow(clippy::too_many_arguments)]
fn find_rust_identifier_spans(
    index: &Index,
    file_path: &str,
    text: &str,
    old_name: &str,
    new_name: &str,
    def_kind: &str,
    owner_name: Option<&str>,
    assoc_kind: Option<RustAssocKind>,
    has_competing_method: bool,
    target_scope: Option<&RustTargetScope>,
    assoc_scope: Option<&RustTargetScope>,
    trait_impl_types: &BTreeSet<String>,
) -> Result<Vec<(Range<usize>, Option<String>)>> {
    let file = justless_syntax::rust_syntax::parse_file(text)
        .map_err(|err| anyhow::anyhow!("failed to parse Rust AST in {file_path}: {err}"))?;
    let offset = usize::from(text.starts_with('\u{feff}')) * '\u{feff}'.len_utf8()
        + file.shebang.as_ref().map_or(0, String::len);
    let (file_crate, file_crate_prefix, file_crate_root_mod, file_mod) =
        target_scope.or(assoc_scope).map_or_else(
            || (String::new(), String::new(), Vec::new(), Vec::new()),
            |scope| {
                rust_file_crate_info(
                    index,
                    Some(&file),
                    file_path,
                    &scope.crate_name,
                    &scope.crate_root_mod,
                    &scope.crate_by_prefix,
                )
            },
        );
    let mut visitor = RustRenameVisitor {
        file: file_path,
        text,
        offset,
        old_name,
        new_name,
        def_kind,
        owner_name,
        assoc_kind,
        has_competing_method,
        target_scope,
        assoc_scope,
        file_crate,
        file_crate_prefix,
        file_crate_root_mod,
        current_mod: file_mod,
        scope_frames: Vec::with_capacity(8),
        require_raw: is_language_keyword(old_name, true, None),
        locals: Vec::with_capacity(32),
        scope_starts: Vec::with_capacity(16),
        locals_floor: 0,
        pending_pat_type: None,
        type_params: Vec::with_capacity(8),
        type_param_starts: Vec::with_capacity(8),
        trait_impl_types,
        item_shadows: Vec::with_capacity(8),
        in_block: false,
        in_matching_owner: false,
        in_matching_struct_expr: owner_name.is_none(),
        in_matching_struct_pat: owner_name.is_none(),
        assoc_owner_matches: false,
        in_match_pat: false,
        // Only when this file holds the workspace's one struct of that name.
        owner_fields: owner_name
            .filter(|owner| {
                let mut structs = index.definitions.iter().filter(|d| {
                    d.kind == "struct"
                        && d.location.file.ends_with(".rs")
                        && symbol_short_and_scope(&d.qualified).0 == *owner
                });
                assoc_kind == Some(RustAssocKind::Inherent)
                    && structs.next().is_some_and(|d| d.location.file == file_path)
                    && structs.next().is_none()
            })
            .map(|owner| rust_struct_fields(&file.items, owner))
            .unwrap_or_default(),
        spans: Vec::new(),
        error: None,
    };
    visitor.visit_file(&file);
    if let Some(err) = visitor.error {
        return Err(err);
    }
    visitor
        .spans
        .sort_by_key(|(range, _)| (range.start, range.end));
    visitor.spans.dedup_by(|a, b| a.0 == b.0);
    Ok(visitor.spans)
}

fn is_treesitter_identifier(grammar: Grammar, node: tree_sitter::Node<'_>) -> bool {
    if !node.is_named() || node.child_count() != 0 || node.is_missing() || node.is_error() {
        return false;
    }
    match node.kind() {
        "identifier"
        | "type_identifier"
        | "property_identifier"
        | "field_identifier"
        | "shorthand_property_identifier"
        | "shorthand_property_identifier_pattern"
        | "namespace_identifier"
        | "package_identifier"
        | "simple_identifier" => true,
        "constant" if grammar == Grammar::Ruby => true,
        "name" if grammar == Grammar::Php => true,
        "alias" if grammar == Grammar::Elixir => true,
        "simple_name" if grammar == Grammar::PowerShell => true,
        _ => false,
    }
}

fn component_template_mentions_ident(raw: &str, masked: &str, ident: &str) -> bool {
    if raw.len() != masked.len() || ident.is_empty() {
        return false;
    }
    let raw_bytes = raw.as_bytes();
    let masked_bytes = masked.as_bytes();
    let mut scan = 0;
    let mut in_comment = false;
    let mut from = 0;
    while let Some(off) = raw[from..].find(ident) {
        let start = from + off;
        let end = start + ident.len();
        from = end;
        if !masked_bytes[start..end].iter().all(|&b| b == b' ') {
            continue;
        }
        let before_ok = raw[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'));
        let after_ok = raw[end..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'));
        if !before_ok || !after_ok {
            continue;
        }
        // Track HTML comments ONLY outside `<script>` regions (where `masked`
        // holds blanked spaces) so `const marker = "<!--"` inside `<script>`
        // never suppresses template checks.
        while scan < start {
            if !in_comment {
                if raw_bytes[scan..].starts_with(b"<!--")
                    && masked_bytes.get(scan..scan + 4) == Some(b"    ")
                {
                    in_comment = true;
                    scan += 4;
                    continue;
                }
            } else if raw_bytes[scan..].starts_with(b"-->")
                && masked_bytes.get(scan..scan + 3) == Some(b"   ")
            {
                in_comment = false;
                scan += 3;
                continue;
            }
            scan += 1;
        }
        if in_comment {
            continue;
        }
        return true;
    }
    false
}

struct PolyglotRenameCtx<'a> {
    file: &'a str,
    def_file: &'a str,
    def_kind: &'a str,
    def_qualified: &'a str,
    old_name: &'a str,
    new_name: &'a str,
    allowed_sources: &'a BTreeSet<String>,
    allow_bare: bool,
    go_import_path: Option<&'a str>,
    go_package: Option<&'a str>,
    ts_config: Option<&'a JsTsConfig>,
    index: Option<&'a Index>,
    /// For a Go method, the workspace's types the rename checks receivers against.
    go_method: Option<&'a GoMethodFacts>,
    /// For a JS/TS class or interface member, workspace facts for receiver checks.
    js_member: Option<&'a JsMemberFacts>,
    /// For a Python class member, workspace facts for receiver checks.
    py_member: Option<&'a PyMemberFacts>,
}

impl PolyglotRenameCtx<'_> {
    fn spec_matches_allowed(&self, family: Grammar, raw_spec: &str) -> bool {
        let env = PolyglotImportEnv {
            go_import_path: self.go_import_path,
            ts_config: self.ts_config,
            index: self.index,
        };
        self.allowed_sources
            .iter()
            .any(|src| import_spec_matches_def_file(self.file, family, raw_spec, src, env))
    }
}

fn collect_treesitter_namespace_imports(
    tree: &tree_sitter::Tree,
    text: &str,
    grammar: Grammar,
    ctx: &PolyglotRenameCtx<'_>,
) -> BTreeSet<String> {
    let mut namespaces = BTreeSet::new();
    let family = grammar.family();
    walk_nodes(tree, |node| {
        let kind = node.kind();
        match family {
            Grammar::JavaScript => match kind {
                "import_statement" => {
                    let matches = node
                        .child_by_field_name("source")
                        .is_some_and(|src| ctx.spec_matches_allowed(family, node_text(src, text)));
                    if matches {
                        for i in 0..node.child_count() {
                            if let Some(clause) = node.child(i as u32)
                                && clause.kind() == "import_clause"
                            {
                                for j in 0..clause.child_count() {
                                    let Some(cc) = clause.child(j as u32) else {
                                        continue;
                                    };
                                    if cc.kind() == "identifier" {
                                        namespaces.insert(node_text(cc, text).to_owned());
                                    } else if cc.kind() == "namespace_import" {
                                        for k in 0..cc.named_child_count() {
                                            if let Some(id) = cc.named_child(k as u32)
                                                && id.kind() == "identifier"
                                            {
                                                namespaces.insert(node_text(id, text).to_owned());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                "variable_declarator" => {
                    if let Some(lhs) = node.child_by_field_name("name")
                        && lhs.kind() == "identifier"
                        && let Some(val) = node.child_by_field_name("value")
                        && val.kind() == "call_expression"
                        && val
                            .child_by_field_name("function")
                            .is_some_and(|f| node_text(f, text) == "require")
                        && let Some(args) = val.child_by_field_name("arguments")
                        && (0..args.named_child_count()).any(|i| {
                            args.named_child(i as u32).is_some_and(|arg| {
                                ctx.spec_matches_allowed(family, node_text(arg, text))
                            })
                        })
                    {
                        namespaces.insert(node_text(lhs, text).to_owned());
                    }
                }
                _ => {}
            },
            Grammar::Python => match kind {
                "import_statement" => {
                    for i in 0..node.named_child_count() {
                        let Some(child) = node.named_child(i as u32) else {
                            continue;
                        };
                        if child.kind() == "aliased_import" {
                            let spec = child
                                .child_by_field_name("name")
                                .map_or("", |n| node_text(n, text));
                            if ctx.spec_matches_allowed(family, spec)
                                && let Some(alias) = child.child_by_field_name("alias")
                            {
                                namespaces.insert(node_text(alias, text).to_owned());
                            }
                        } else {
                            let spec = node_text(child, text);
                            if ctx.spec_matches_allowed(family, spec) {
                                namespaces.insert(spec.to_owned());
                            }
                        }
                    }
                }
                "import_from_statement" => {
                    let mod_text = node
                        .child_by_field_name("module_name")
                        .map_or("", |m| node_text(m, text));
                    for i in 0..node.named_child_count() {
                        let Some(child) = node.named_child(i as u32) else {
                            continue;
                        };
                        if node.child_by_field_name("module_name") == Some(child) {
                            continue;
                        }
                        let (imported_name, binding) = py_import_names(child, text);
                        let combined = if mod_text.ends_with('.') || mod_text.is_empty() {
                            format!("{mod_text}{imported_name}")
                        } else {
                            format!("{mod_text}.{imported_name}")
                        };
                        if ctx.spec_matches_allowed(family, &combined) && !binding.is_empty() {
                            namespaces.insert(binding.to_owned());
                        }
                    }
                }
                _ => {}
            },
            Grammar::Go => {
                if kind == "import_spec"
                    && let Some(path_node) = node.child_by_field_name("path")
                {
                    let spec = strip_string_quotes(node_text(path_node, text));
                    if ctx.spec_matches_allowed(family, spec) {
                        if let Some(alias) = node.child_by_field_name("name") {
                            let name = node_text(alias, text);
                            if !matches!(name, "." | "_" | "") {
                                namespaces.insert(name.to_owned());
                            }
                        } else if let Some(pkg) = ctx
                            .go_package
                            .filter(|p| !p.is_empty())
                            .or_else(|| spec.rsplit('/').next().filter(|s| !s.is_empty()))
                        {
                            namespaces.insert(pkg.to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
        true
    });
    namespaces
}

fn js_import_export_source<'a>(node: tree_sitter::Node<'_>, text: &'a str) -> Option<&'a str> {
    let parent = node.parent()?;
    match parent.kind() {
        "import_specifier" | "export_specifier"
            if parent.child_by_field_name("name") == Some(node) =>
        {
            let mut cur = parent.parent();
            while let Some(anc) = cur {
                if matches!(anc.kind(), "import_statement" | "export_statement") {
                    return anc
                        .child_by_field_name("source")
                        .map(|src| node_text(src, text));
                }
                cur = anc.parent();
            }
            None
        }
        "pair_pattern" if parent.child_by_field_name("key") == Some(node) => {
            let mut cur = parent.parent();
            while let Some(anc) = cur {
                if anc.kind() == "variable_declarator" {
                    let val = anc.child_by_field_name("value")?;
                    if val.kind() == "call_expression"
                        && val
                            .child_by_field_name("function")
                            .is_some_and(|f| node_text(f, text) == "require")
                    {
                        return val
                            .child_by_field_name("arguments")?
                            .named_child(0)
                            .map(|arg| node_text(arg, text));
                    }
                    return None;
                }
                cur = anc.parent();
            }
            None
        }
        _ => None,
    }
}

fn python_import_from_source<'a>(node: tree_sitter::Node<'_>, text: &'a str) -> Option<&'a str> {
    let parent = node.parent()?;
    if parent.kind() != "dotted_name" || parent.named_child_count() != 1 {
        return None;
    }
    let gp = parent.parent()?;
    if gp.kind() == "import_from_statement" && gp.child_by_field_name("module_name") != Some(parent)
    {
        return gp
            .child_by_field_name("module_name")
            .map(|m| node_text(m, text));
    }
    if gp.kind() == "aliased_import" && gp.child_by_field_name("name") == Some(parent) {
        let ggp = gp.parent()?;
        if ggp.kind() == "import_from_statement" {
            return ggp
                .child_by_field_name("module_name")
                .map(|m| node_text(m, text));
        }
    }
    None
}

fn collect_js_pattern_idents<'a>(
    node: tree_sitter::Node<'_>,
    text: &'a str,
    out: &mut Vec<&'a str>,
) {
    match node.kind() {
        "identifier" | "shorthand_property_identifier_pattern" => out.push(node_text(node, text)),
        "required_parameter" | "optional_parameter" => {
            if let Some(p) = node
                .child_by_field_name("pattern")
                .or_else(|| node.child_by_field_name("name"))
            {
                collect_js_pattern_idents(p, text, out);
            }
        }
        "assignment_pattern" | "object_assignment_pattern" => {
            if let Some(p) = node.child_by_field_name("left") {
                collect_js_pattern_idents(p, text, out);
            }
        }
        "rest_pattern" => {
            if let Some(p) = node.named_child(0) {
                collect_js_pattern_idents(p, text, out);
            }
        }
        "pair_pattern" => {
            if let Some(p) = node.child_by_field_name("value") {
                collect_js_pattern_idents(p, text, out);
            }
        }
        "object_pattern" | "array_pattern" | "formal_parameters" => {
            for i in 0..node.named_child_count() {
                if let Some(c) = node.named_child(i as u32) {
                    collect_js_pattern_idents(c, text, out);
                }
            }
        }
        _ => {}
    }
}

fn js_pattern_binds_name(node: tree_sitter::Node<'_>, text: &str, name: &str) -> bool {
    let mut idents = Vec::new();
    collect_js_pattern_idents(node, text, &mut idents);
    idents.contains(&name)
}

fn collect_py_pattern_idents<'a>(
    node: tree_sitter::Node<'_>,
    text: &'a str,
    out: &mut Vec<&'a str>,
) {
    match node.kind() {
        "identifier" => out.push(node_text(node, text)),
        "default_parameter" | "typed_default_parameter" => {
            if let Some(n) = node.child_by_field_name("name") {
                collect_py_pattern_idents(n, text, out);
            }
        }
        "typed_parameter"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "as_pattern_target" => {
            if let Some(n) = node.named_child(0) {
                collect_py_pattern_idents(n, text, out);
            }
        }
        "parameters" | "lambda_parameters" | "pattern_list" | "tuple_pattern" | "list_pattern" => {
            for i in 0..node.named_child_count() {
                if let Some(c) = node.named_child(i as u32) {
                    collect_py_pattern_idents(c, text, out);
                }
            }
        }
        _ => {}
    }
}

fn js_enclosing_scope_range(
    node: tree_sitter::Node<'_>,
    is_var: bool,
    total_len: usize,
) -> Range<usize> {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        let kind = anc.kind();
        if is_var {
            if matches!(
                kind,
                "function_declaration"
                    | "function_expression"
                    | "arrow_function"
                    | "method_definition"
                    | "generator_function_declaration"
                    | "generator_function"
            ) {
                return anc
                    .child_by_field_name("body")
                    .map_or_else(|| anc.byte_range(), |b| b.byte_range());
            }
            if kind == "program" {
                return 0..total_len;
            }
        } else if matches!(
            kind,
            "statement_block"
                | "switch_body"
                | "switch_case"
                | "switch_default"
                | "for_statement"
                | "for_in_statement"
        ) {
            return anc.byte_range();
        } else if kind == "program" {
            return 0..total_len;
        }
        cur = anc.parent();
    }
    0..total_len
}

fn py_enclosing_scope_range(node: tree_sitter::Node<'_>, total_len: usize) -> Range<usize> {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        if matches!(anc.kind(), "function_definition" | "class_definition") {
            return anc
                .child_by_field_name("body")
                .map_or_else(|| anc.byte_range(), |b| b.byte_range());
        }
        cur = anc.parent();
    }
    0..total_len
}

fn py_enclosing_fn_body(node: tree_sitter::Node<'_>) -> Option<Range<usize>> {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        if anc.kind() == "function_definition" {
            return Some(
                anc.child_by_field_name("body")
                    .map_or_else(|| anc.byte_range(), |b| b.byte_range()),
            );
        }
        if anc.kind() == "class_definition" {
            return None;
        }
        cur = anc.parent();
    }
    None
}

fn go_enclosing_scope_end(node: tree_sitter::Node<'_>, total_len: usize) -> (usize, bool) {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        match anc.kind() {
            "block"
            | "if_statement"
            | "for_statement"
            | "expression_switch_statement"
            | "type_switch_statement"
            | "expression_case"
            | "default_case"
            | "type_case"
            | "communication_case" => return (anc.end_byte(), false),
            "source_file" => return (total_len, true),
            _ => cur = anc.parent(),
        }
    }
    (total_len, true)
}

fn go_param_list_bind_shadows(
    list: tree_sitter::Node<'_>,
    text: &str,
    body_range: &Range<usize>,
    tracked: &BTreeSet<&str>,
    shadows: &mut BTreeMap<String, Vec<Range<usize>>>,
) {
    for i in 0..list.named_child_count() {
        let Some(param) = list.named_child(i as u32) else {
            continue;
        };
        if !matches!(
            param.kind(),
            "parameter_declaration" | "variadic_parameter_declaration"
        ) {
            continue;
        }
        let mut pc = param.walk();
        for name_node in param.children_by_field_name("name", &mut pc) {
            let name = node_text(name_node, text);
            if tracked.contains(name) {
                let entry = shadows.entry(name.to_owned()).or_default();
                entry.push(name_node.byte_range());
                entry.push(body_range.clone());
            }
        }
    }
}

fn go_bind_ident_list(
    list: tree_sitter::Node<'_>,
    text: &str,
    after_end: usize,
    scope_end: usize,
    tracked: &BTreeSet<&str>,
    shadows: &mut BTreeMap<String, Vec<Range<usize>>>,
) {
    for i in 0..list.named_child_count() {
        if let Some(id) = list.named_child(i as u32)
            && id.kind() == "identifier"
        {
            let name = node_text(id, text);
            if tracked.contains(name) {
                let entry = shadows.entry(name.to_owned()).or_default();
                entry.push(id.byte_range());
                entry.push(after_end..scope_end);
            }
        }
    }
}

/// Whether a JS/TS declaration sits at the top of its module, exported or not.
fn js_top_level(node: tree_sitter::Node<'_>) -> bool {
    node.parent().is_some_and(|p| {
        p.kind() == "program"
            || (p.kind() == "export_statement"
                && p.parent().is_some_and(|gp| gp.kind() == "program"))
    })
}

type ShadowMap = BTreeMap<String, Vec<Range<usize>>>;

/// Records `range` as a scope where `name` is shadowed.
fn add_shadow(map: &mut ShadowMap, name: &str, range: Range<usize>) {
    map.entry(name.to_owned()).or_default().push(range);
}

fn collect_treesitter_shadow_map(
    tree: &tree_sitter::Tree,
    text: &str,
    grammar: Grammar,
    ctx: &PolyglotRenameCtx<'_>,
    namespaces: &BTreeSet<String>,
) -> (ShadowMap, ShadowMap) {
    let family = grammar.family();
    let mut shadows: ShadowMap = BTreeMap::new();
    let mut type_shadows: ShadowMap = BTreeMap::new();
    let mut tracked: BTreeSet<&str> = BTreeSet::new();
    if ctx.def_kind != "local" {
        tracked.insert(ctx.old_name);
    }
    for ns in namespaces {
        if let Some(root) = ns.split('.').next().filter(|s| !s.is_empty()) {
            tracked.insert(root);
        }
    }
    if tracked.is_empty() {
        return (shadows, type_shadows);
    }

    let mut names: Vec<&str> = Vec::new();
    let push_many = |names: &[&str],
                     range: Range<usize>,
                     tracked: &BTreeSet<&str>,
                     shadows: &mut BTreeMap<String, Vec<Range<usize>>>| {
        for &name in names {
            if tracked.contains(name) {
                add_shadow(shadows, name, range.clone());
            }
        }
    };
    walk_nodes(tree, |node| {
        let kind = node.kind();
        let skip_subtree = kind.contains("comment");

        if !skip_subtree {
            match family {
                Grammar::JavaScript => match kind {
                    "function_declaration"
                    | "function_expression"
                    | "arrow_function"
                    | "method_definition"
                    | "generator_function_declaration"
                    | "generator_function" => {
                        if let Some(body) = node.child_by_field_name("body")
                            && let Some(params) = node
                                .child_by_field_name("parameters")
                                .or_else(|| node.child_by_field_name("parameter"))
                        {
                            names.clear();
                            collect_js_pattern_idents(params, text, &mut names);
                            push_many(
                                &names,
                                params.start_byte()..body.end_byte(),
                                &tracked,
                                &mut shadows,
                            );
                        }
                        if kind == "function_declaration"
                            && let Some(fn_name) =
                                node.child_by_field_name("name").map(|n| node_text(n, text))
                            && tracked.contains(fn_name)
                        {
                            let top = js_top_level(node);
                            if !(top && ctx.file == ctx.def_file && fn_name == ctx.old_name) {
                                shadows
                                    .entry(fn_name.to_owned())
                                    .or_default()
                                    .push(js_enclosing_scope_range(node, false, text.len()));
                            }
                        }
                    }
                    "class_declaration" | "abstract_class_declaration" | "enum_declaration" => {
                        if let Some(cls_name) =
                            node.child_by_field_name("name").map(|n| node_text(n, text))
                            && tracked.contains(cls_name)
                        {
                            let top = js_top_level(node);
                            if !(top && ctx.file == ctx.def_file && cls_name == ctx.old_name) {
                                let scope = js_enclosing_scope_range(node, false, text.len());
                                add_shadow(&mut shadows, cls_name, scope.clone());
                                type_shadows
                                    .entry(cls_name.to_owned())
                                    .or_default()
                                    .push(scope);
                            }
                        }
                    }
                    "class" => {
                        if let Some(cls_name) =
                            node.child_by_field_name("name").map(|n| node_text(n, text))
                            && tracked.contains(cls_name)
                        {
                            let scope = node.byte_range();
                            add_shadow(&mut shadows, cls_name, scope.clone());
                            type_shadows
                                .entry(cls_name.to_owned())
                                .or_default()
                                .push(scope);
                        }
                    }
                    "type_alias_declaration" | "interface_declaration" => {
                        if let Some(ty_name) =
                            node.child_by_field_name("name").map(|n| node_text(n, text))
                            && tracked.contains(ty_name)
                        {
                            let top = js_top_level(node);
                            if !(top && ctx.file == ctx.def_file && ty_name == ctx.old_name) {
                                type_shadows
                                    .entry(ty_name.to_owned())
                                    .or_default()
                                    .push(js_enclosing_scope_range(node, false, text.len()));
                            }
                        }
                    }
                    "type_parameter" => {
                        if let Some(tp_name) = node
                            .child_by_field_name("name")
                            .or_else(|| {
                                node.named_child(0)
                                    .filter(|c| c.kind() == "type_identifier")
                            })
                            .map(|n| node_text(n, text))
                            && tracked.contains(tp_name)
                        {
                            let scope = node
                                .parent()
                                .and_then(|p| {
                                    if p.kind() == "type_parameters" {
                                        p.parent()
                                    } else {
                                        Some(p)
                                    }
                                })
                                .map_or_else(|| node.byte_range(), |anc| anc.byte_range());
                            add_shadow(&mut type_shadows, tp_name, scope);
                        }
                    }
                    "import_specifier" => {
                        if let Some(alias) = node
                            .child_by_field_name("alias")
                            .map(|a| node_text(a, text))
                            && tracked.contains(alias)
                            && node
                                .child_by_field_name("name")
                                .is_none_or(|n| node_text(n, text) != alias)
                        {
                            add_shadow(&mut shadows, alias, 0..text.len());
                            type_shadows
                                .entry(alias.to_owned())
                                .or_default()
                                .push(0..text.len());
                        }
                    }
                    "variable_declarator" => {
                        if let Some(lhs) = node.child_by_field_name("name") {
                            let decl = node.parent();
                            let is_var = decl.is_some_and(|d| d.kind() == "variable_declaration");
                            let is_top = decl.and_then(|d| d.parent()).is_some_and(|p| {
                                p.kind() == "program"
                                    || (p.kind() == "export_statement"
                                        && p.parent().is_some_and(|gp| gp.kind() == "program"))
                            });
                            let is_matching_req = is_top
                                && lhs.kind() == "identifier"
                                && node.child_by_field_name("value").is_some_and(|val| {
                                    val.kind() == "call_expression"
                                        && val
                                            .child_by_field_name("function")
                                            .is_some_and(|f| node_text(f, text) == "require")
                                        && val
                                            .child_by_field_name("arguments")
                                            .and_then(|a| a.named_child(0))
                                            .is_some_and(|arg| {
                                                ctx.spec_matches_allowed(
                                                    family,
                                                    node_text(arg, text),
                                                )
                                            })
                                });
                            if !is_matching_req {
                                let scope = js_enclosing_scope_range(node, is_var, text.len());
                                names.clear();
                                collect_js_pattern_idents(lhs, text, &mut names);
                                for &name in &names {
                                    let is_def = is_top
                                        && ctx.file == ctx.def_file
                                        && name == ctx.old_name
                                        && lhs.kind() == "identifier"
                                        && matches!(
                                            ctx.def_kind,
                                            "variable" | "constant" | "function"
                                        );
                                    if tracked.contains(name) && !is_def {
                                        add_shadow(&mut shadows, name, scope.clone());
                                    }
                                }
                            }
                        }
                    }
                    "for_in_statement" | "catch_clause" => {
                        let field = if kind == "for_in_statement" {
                            "left"
                        } else {
                            "parameter"
                        };
                        if let Some(pat) = node.child_by_field_name(field) {
                            names.clear();
                            collect_js_pattern_idents(pat, text, &mut names);
                            push_many(&names, node.byte_range(), &tracked, &mut shadows);
                        }
                    }
                    _ => {}
                },
                Grammar::Python => match kind {
                    "function_definition" | "lambda" | "class_definition" => {
                        if matches!(kind, "function_definition" | "lambda")
                            && let Some(body) = node.child_by_field_name("body")
                            && let Some(params) = node.child_by_field_name("parameters")
                        {
                            names.clear();
                            collect_py_pattern_idents(params, text, &mut names);
                            push_many(&names, body.byte_range(), &tracked, &mut shadows);
                        }
                        if matches!(kind, "function_definition" | "class_definition")
                            && let Some(name_node) = node.child_by_field_name("name")
                            && let name = node_text(name_node, text)
                            && tracked.contains(name)
                        {
                            if let Some(enclosing) = py_enclosing_fn_body(node) {
                                shadows.entry(name.to_owned()).or_default().push(enclosing);
                            } else if let Some(class_body) = py_enclosing_class_body(node) {
                                // A method binds a class attribute once defined, which
                                // the class body sees from then on and its methods do not.
                                add_shadow(&mut shadows, name, name_node.byte_range());
                                for range in py_class_scope_ranges(class_body, node.end_byte()) {
                                    add_shadow(&mut shadows, name, range);
                                }
                            }
                        }
                    }
                    "aliased_import" => {
                        if let Some(alias) = node
                            .child_by_field_name("alias")
                            .map(|a| node_text(a, text))
                            && tracked.contains(alias)
                            && node
                                .child_by_field_name("name")
                                .is_none_or(|n| node_text(n, text) != alias)
                        {
                            let is_matching_ns = alias != ctx.old_name
                                && node.parent().is_some_and(|p| match p.kind() {
                                    "import_statement" => {
                                        node.child_by_field_name("name").is_some_and(|n| {
                                            ctx.spec_matches_allowed(family, node_text(n, text))
                                        })
                                    }
                                    "import_from_statement" => {
                                        let m = p
                                            .child_by_field_name("module_name")
                                            .map_or("", |mn| node_text(mn, text));
                                        let n = node
                                            .child_by_field_name("name")
                                            .map_or("", |nn| node_text(nn, text));
                                        let spec = if m.ends_with('.') || m.is_empty() {
                                            format!("{m}{n}")
                                        } else {
                                            format!("{m}.{n}")
                                        };
                                        ctx.spec_matches_allowed(family, &spec)
                                    }
                                    _ => false,
                                });
                            if !is_matching_ns {
                                shadows
                                    .entry(alias.to_owned())
                                    .or_default()
                                    .push(py_enclosing_scope_range(node, text.len()));
                            }
                        }
                    }
                    "named_expression" => {
                        if let Some(target) = node.child_by_field_name("name") {
                            let name = node_text(target, text);
                            if tracked.contains(name) {
                                let entry = shadows.entry(name.to_owned()).or_default();
                                if let Some(body_range) = py_enclosing_fn_body(node) {
                                    entry.push(body_range);
                                } else if name != ctx.old_name || ctx.file != ctx.def_file {
                                    entry.push(target.byte_range());
                                    entry.push(node.end_byte()..text.len());
                                    let mut cur = node.parent();
                                    while let Some(anc) = cur {
                                        if matches!(
                                            anc.kind(),
                                            "list_comprehension"
                                                | "set_comprehension"
                                                | "dictionary_comprehension"
                                                | "generator_expression"
                                        ) {
                                            entry.push(anc.byte_range());
                                        }
                                        cur = anc.parent();
                                    }
                                }
                            }
                        }
                    }
                    "assignment" | "augmented_assignment" => {
                        if let Some(left) = node.child_by_field_name("left") {
                            let fn_body_node = py_enclosing_fn_body_node(node);
                            let fn_body = fn_body_node.map(|b| b.byte_range());
                            // A target in a class body is a class attribute, bound
                            // once its value is computed.
                            let class_scope = fn_body
                                .is_none()
                                .then(|| py_enclosing_class_body(node))
                                .flatten()
                                .map(|body| {
                                    let mut ranges = vec![left.byte_range()];
                                    ranges.extend(py_class_scope_ranges(body, node.end_byte()));
                                    ranges
                                });
                            names.clear();
                            collect_py_pattern_idents(left, text, &mut names);
                            for &name in &names {
                                if !tracked.contains(name) {
                                    continue;
                                }
                                if let Some(body_node) = fn_body_node {
                                    if !py_body_declares_global(body_node, text, name) {
                                        add_shadow(&mut shadows, name, body_node.byte_range());
                                    }
                                } else if let Some(ranges) = &class_scope {
                                    for range in ranges {
                                        add_shadow(&mut shadows, name, range.clone());
                                    }
                                } else if name != ctx.old_name {
                                    add_shadow(&mut shadows, name, node.end_byte()..text.len());
                                }
                            }
                        }
                    }
                    "for_statement" | "for_in_clause" | "as_pattern" => {
                        let field = if kind == "as_pattern" {
                            "alias"
                        } else {
                            "left"
                        };
                        let scope = match kind {
                            "for_in_clause" => node.parent().map(|c| c.byte_range()),
                            "as_pattern" => Some(py_enclosing_fn_body(node).unwrap_or_else(|| {
                                node.parent()
                                    .and_then(|p| p.parent())
                                    .map_or_else(|| node.byte_range(), |gp| gp.byte_range())
                            })),
                            _ => Some(
                                py_enclosing_fn_body(node).unwrap_or_else(|| node.byte_range()),
                            ),
                        };
                        if let (Some(pat), Some(scope)) = (node.child_by_field_name(field), scope) {
                            names.clear();
                            collect_py_pattern_idents(pat, text, &mut names);
                            push_many(&names, scope, &tracked, &mut shadows);
                        }
                    }
                    _ => {}
                },
                Grammar::Go => match kind {
                    "function_declaration" | "method_declaration" | "func_literal" => {
                        if let Some(body) = node.child_by_field_name("body") {
                            let body_range = body.byte_range();
                            for field in ["parameters", "receiver", "result"] {
                                if let Some(list) = node.child_by_field_name(field)
                                    && list.kind() == "parameter_list"
                                {
                                    go_param_list_bind_shadows(
                                        list,
                                        text,
                                        &body_range,
                                        &tracked,
                                        &mut shadows,
                                    );
                                }
                            }
                        }
                    }
                    "short_var_declaration" | "range_clause" | "receive_statement" => {
                        let declares = kind == "short_var_declaration"
                            || (0..node.child_count())
                                .any(|i| node.child(i as u32).is_some_and(|c| c.kind() == ":="));
                        if declares && let Some(left) = node.child_by_field_name("left") {
                            let (scope_end, _) = go_enclosing_scope_end(node, text.len());
                            go_bind_ident_list(
                                left,
                                text,
                                node.end_byte(),
                                scope_end,
                                &tracked,
                                &mut shadows,
                            );
                        }
                    }
                    "var_spec" | "const_spec" => {
                        let (scope_end, is_top) = go_enclosing_scope_end(node, text.len());
                        let mut vc = node.walk();
                        for id in node.children_by_field_name("name", &mut vc) {
                            let name = node_text(id, text);
                            let is_def = is_top
                                && ctx.file == ctx.def_file
                                && name == ctx.old_name
                                && matches!(ctx.def_kind, "variable" | "constant");
                            if tracked.contains(name) && !is_def {
                                let entry = shadows.entry(name.to_owned()).or_default();
                                entry.push(id.byte_range());
                                entry.push(node.end_byte()..scope_end);
                            }
                        }
                    }
                    "type_parameter_declaration" => {
                        let scope = node
                            .parent()
                            .and_then(|p| {
                                if p.kind() == "type_parameter_list" {
                                    p.parent()
                                } else {
                                    Some(p)
                                }
                            })
                            .map_or_else(|| node.byte_range(), |anc| anc.byte_range());
                        let mut tc = node.walk();
                        for id in node.children_by_field_name("name", &mut tc) {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(&mut shadows, name, scope.clone());
                            }
                        }
                    }
                    "type_spec" | "type_alias" => {
                        let (scope_end, is_top) = go_enclosing_scope_end(node, text.len());
                        if !is_top && let Some(id) = node.child_by_field_name("name") {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(&mut shadows, name, id.start_byte()..scope_end);
                            }
                        }
                    }
                    "type_switch_guard" => {
                        if let Some(alias) = node.child_by_field_name("alias")
                            && alias.kind() == "identifier"
                        {
                            let name = node_text(alias, text);
                            if tracked.contains(name) {
                                let (scope_end, _) = go_enclosing_scope_end(node, text.len());
                                let entry = shadows.entry(name.to_owned()).or_default();
                                entry.push(alias.byte_range());
                                entry.push(node.end_byte()..scope_end);
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
            collect_other_lang_shadows(
                grammar,
                node,
                text,
                ctx,
                &tracked,
                &mut shadows,
                &mut type_shadows,
            );
        }

        !skip_subtree
    });
    (shadows, type_shadows)
}

fn enclosing_kind_end(node: tree_sitter::Node<'_>, kinds: &[&str], total_len: usize) -> usize {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        if kinds.contains(&anc.kind()) {
            return anc.end_byte();
        }
        cur = anc.parent();
    }
    total_len
}

fn enclosing_kind_node<'a>(
    node: tree_sitter::Node<'a>,
    kinds: &[&str],
) -> Option<tree_sitter::Node<'a>> {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        if kinds.contains(&anc.kind()) {
            return Some(anc);
        }
        cur = anc.parent();
    }
    None
}

/// Extracts the declared identifier node from a C/C++ declarator subtree
/// (unwrapping pointers, references, arrays, parenthesized and init declarators).
fn cpp_declarator_ident<'a>(mut node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    for _ in 0..16 {
        match node.kind() {
            "identifier" => return Some(node),
            "init_declarator"
            | "pointer_declarator"
            | "reference_declarator"
            | "array_declarator"
            | "parenthesized_declarator"
            | "function_declarator" => {
                node = node
                    .child_by_field_name("declarator")
                    .or_else(|| node.named_child(0))?;
            }
            _ => return None,
        }
    }
    None
}

/// Collects lexical-scope shadows for Tree-sitter languages beyond JS/TS,
/// Python, and Go (Kotlin, Swift, Dart, Java, C#, C/C++, Ruby, PHP, Zig).
fn collect_other_lang_shadows(
    grammar: Grammar,
    node: tree_sitter::Node<'_>,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
    tracked: &BTreeSet<&str>,
    shadows: &mut ShadowMap,
    type_shadows: &mut ShadowMap,
) {
    let kind = node.kind();
    let def_owner = symbol_short_and_scope(ctx.def_qualified)
        .1
        .and_then(|s| s.rsplit("::").next())
        .filter(|s| *s != ctx.def_file);
    let is_member_def =
        matches!(ctx.def_kind, "method" | "field" | "property") && def_owner.is_some();

    match grammar {
        Grammar::Kotlin => match kind {
            "function_declaration" | "secondary_constructor" => {
                let body = (0..node.named_child_count())
                    .filter_map(|i| node.named_child(i as u32))
                    .find(|c| matches!(c.kind(), "function_body" | "block"));
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "function_value_parameters" {
                        let mut pcur = ch.walk();
                        for param in ch.named_children(&mut pcur) {
                            if param.kind() == "parameter" {
                                let mut icur = param.walk();
                                if let Some(id) = param.named_children(&mut icur).find(|c| {
                                    matches!(c.kind(), "identifier" | "simple_identifier")
                                }) {
                                    let name = node_text(id, text);
                                    if tracked.contains(name) {
                                        add_shadow(shadows, name, id.byte_range());
                                        if let Some(b) = body {
                                            add_shadow(shadows, name, b.byte_range());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "class_parameter" => {
                let mut cur = node.walk();
                if let Some(id) = node
                    .named_children(&mut cur)
                    .find(|c| matches!(c.kind(), "identifier" | "simple_identifier"))
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) && !is_member_def {
                        add_shadow(shadows, name, id.byte_range());
                        if let Some(cls) =
                            enclosing_kind_node(node, &["class_declaration", "object_declaration"])
                        {
                            let mut ccur = cls.walk();
                            if let Some(body) = cls
                                .named_children(&mut ccur)
                                .find(|c| matches!(c.kind(), "class_body" | "enum_class_body"))
                            {
                                add_shadow(shadows, name, body.byte_range());
                            }
                        }
                    }
                }
            }
            "property_declaration" => {
                let parent_kind = node.parent().map_or("", |p| p.kind());
                let in_block = matches!(
                    parent_kind,
                    "block"
                        | "statements"
                        | "function_body"
                        | "lambda_literal"
                        | "control_structure_body"
                );
                let in_class = matches!(parent_kind, "class_body" | "enum_class_body");
                if in_block || (in_class && !is_member_def) {
                    let scope_end = if in_block {
                        enclosing_kind_end(
                            node,
                            &[
                                "block",
                                "statements",
                                "function_body",
                                "lambda_literal",
                                "control_structure_body",
                            ],
                            text.len(),
                        )
                    } else {
                        node.parent().map_or(text.len(), |p| p.end_byte())
                    };
                    let mut cur = node.walk();
                    for ch in node.named_children(&mut cur) {
                        if ch.kind() == "variable_declaration" {
                            let mut vcur = ch.walk();
                            if let Some(id) = ch
                                .named_children(&mut vcur)
                                .find(|c| matches!(c.kind(), "identifier" | "simple_identifier"))
                            {
                                let name = node_text(id, text);
                                if tracked.contains(name) {
                                    add_shadow(shadows, name, id.byte_range());
                                    if in_block {
                                        add_shadow(shadows, name, node.end_byte()..scope_end);
                                    } else if let Some(p) = node.parent() {
                                        add_shadow(shadows, name, p.byte_range());
                                    }
                                }
                            }
                        } else if ch.kind() == "multi_variable_declaration" {
                            let mut mcur = ch.walk();
                            for vd in ch.named_children(&mut mcur) {
                                let mut vcur = vd.walk();
                                if let Some(id) = vd.named_children(&mut vcur).find(|c| {
                                    matches!(c.kind(), "identifier" | "simple_identifier")
                                }) {
                                    let name = node_text(id, text);
                                    if tracked.contains(name) {
                                        add_shadow(shadows, name, id.byte_range());
                                        add_shadow(shadows, name, node.end_byte()..scope_end);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "lambda_literal" => {
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "lambda_parameters" {
                        let mut pcur = ch.walk();
                        for p in ch.named_children(&mut pcur) {
                            let mut icur = p.walk();
                            for id in p.named_children(&mut icur) {
                                if matches!(id.kind(), "identifier" | "simple_identifier") {
                                    let name = node_text(id, text);
                                    if tracked.contains(name) {
                                        add_shadow(shadows, name, node.byte_range());
                                    }
                                }
                            }
                            if matches!(p.kind(), "identifier" | "simple_identifier") {
                                let name = node_text(p, text);
                                if tracked.contains(name) {
                                    add_shadow(shadows, name, node.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "for_statement" => {
                let mut cur = node.walk();
                let children: Vec<_> = node.named_children(&mut cur).collect();
                if let Some(body) = children.last().copied() {
                    for ch in &children[..children.len().saturating_sub(1)] {
                        if ch.kind() == "variable_declaration" {
                            let mut vcur = ch.walk();
                            if let Some(id) = ch
                                .named_children(&mut vcur)
                                .find(|c| matches!(c.kind(), "identifier" | "simple_identifier"))
                            {
                                let name = node_text(id, text);
                                if tracked.contains(name) {
                                    add_shadow(shadows, name, id.byte_range());
                                    add_shadow(shadows, name, body.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "catch_block" => {
                let mut cur = node.walk();
                if let Some(id) = node
                    .named_children(&mut cur)
                    .find(|c| matches!(c.kind(), "identifier" | "simple_identifier"))
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, node.byte_range());
                    }
                }
            }
            "type_parameter" => {
                let mut cur = node.walk();
                if let Some(id) = node
                    .named_children(&mut cur)
                    .find(|c| matches!(c.kind(), "identifier" | "simple_identifier"))
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        let scope = node
                            .parent()
                            .and_then(|p| p.parent())
                            .map_or_else(|| node.byte_range(), |gp| gp.byte_range());
                        add_shadow(type_shadows, name, scope.clone());
                        add_shadow(shadows, name, scope);
                    }
                }
            }
            "import_alias" => {
                let mut cur = node.walk();
                if let Some(id) = node
                    .named_children(&mut cur)
                    .find(|c| matches!(c.kind(), "identifier" | "simple_identifier"))
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, 0..text.len());
                        add_shadow(type_shadows, name, 0..text.len());
                    }
                }
            }
            _ => {}
        },
        Grammar::Swift => match kind {
            "function_declaration" | "init_declaration" | "subscript_declaration" => {
                let body = node.child_by_field_name("body").or_else(|| {
                    (0..node.named_child_count())
                        .filter_map(|i| node.named_child(i as u32))
                        .find(|c| matches!(c.kind(), "function_body" | "statements"))
                });
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "parameter" {
                        let name_node = ch.child_by_field_name("name").or_else(|| {
                            let mut icur = ch.walk();
                            ch.named_children(&mut icur)
                                .filter(|c| c.kind() == "simple_identifier")
                                .last()
                        });
                        if let Some(id) = name_node {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, id.byte_range());
                                if let Some(b) = body {
                                    add_shadow(shadows, name, b.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "property_declaration" => {
                let parent_kind = node.parent().map_or("", |p| p.kind());
                let in_block = matches!(
                    parent_kind,
                    "function_body" | "statements" | "block" | "lambda_literal" | "switch_entry"
                );
                let in_type = matches!(
                    parent_kind,
                    "class_body" | "enum_class_body" | "protocol_body"
                );
                if in_block || (in_type && !is_member_def) {
                    let scope_end = enclosing_kind_end(
                        node,
                        &["function_body", "statements", "block", "lambda_literal"],
                        text.len(),
                    );
                    if let Some(pat) = node.child_by_field_name("name") {
                        let id = pat
                            .child_by_field_name("bound_identifier")
                            .or_else(|| (pat.kind() == "simple_identifier").then_some(pat));
                        if let Some(id) = id {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, id.byte_range());
                                if in_block {
                                    add_shadow(shadows, name, node.end_byte()..scope_end);
                                } else if let Some(p) = node.parent() {
                                    add_shadow(shadows, name, p.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "if_statement" | "while_statement" => {
                let mut cur = node.walk();
                let mut bound_idents = Vec::new();
                let mut body_range = None;
                for ch in node.named_children(&mut cur) {
                    match ch.kind() {
                        "value_binding_pattern" => {
                            let mut pcur = ch.walk();
                            for inner in ch.named_children(&mut pcur) {
                                let id =
                                    inner.child_by_field_name("bound_identifier").or_else(|| {
                                        (inner.kind() == "simple_identifier").then_some(inner)
                                    });
                                if let Some(id) = id {
                                    bound_idents.push(id);
                                }
                            }
                        }
                        "pattern" => {
                            if let Some(id) = ch.child_by_field_name("bound_identifier") {
                                bound_idents.push(id);
                            }
                        }
                        "statements" | "block" if body_range.is_none() => {
                            body_range = Some(ch.byte_range());
                        }
                        _ => {}
                    }
                }
                for id in bound_idents {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, id.byte_range());
                        if let Some(ref br) = body_range {
                            add_shadow(shadows, name, br.clone());
                        }
                    }
                }
            }
            "guard_statement" => {
                let scope_end = enclosing_kind_end(
                    node,
                    &["function_body", "statements", "block", "lambda_literal"],
                    text.len(),
                );
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "value_binding_pattern" {
                        let mut pcur = ch.walk();
                        for inner in ch.named_children(&mut pcur) {
                            let id = inner
                                .child_by_field_name("bound_identifier")
                                .or_else(|| (inner.kind() == "simple_identifier").then_some(inner));
                            if let Some(id) = id {
                                let name = node_text(id, text);
                                if tracked.contains(name) {
                                    add_shadow(shadows, name, id.byte_range());
                                    add_shadow(shadows, name, node.end_byte()..scope_end);
                                }
                            }
                        }
                    } else if ch.kind() == "pattern"
                        && let Some(id) = ch.child_by_field_name("bound_identifier")
                    {
                        let name = node_text(id, text);
                        if tracked.contains(name) {
                            add_shadow(shadows, name, id.byte_range());
                            add_shadow(shadows, name, node.end_byte()..scope_end);
                        }
                    }
                }
            }
            "for_statement" => {
                let item = node.child_by_field_name("item").and_then(|p| {
                    p.child_by_field_name("bound_identifier")
                        .or_else(|| (p.kind() == "simple_identifier").then_some(p))
                });
                let body = (0..node.named_child_count())
                    .filter_map(|i| node.named_child(i as u32))
                    .find(|c| matches!(c.kind(), "statements" | "block"));
                if let Some(id) = item {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, id.byte_range());
                        if let Some(b) = body {
                            add_shadow(shadows, name, b.byte_range());
                        }
                    }
                }
            }
            "lambda_literal" => {
                let mut stack = vec![node];
                let mut lambda_params = Vec::new();
                while let Some(cur) = stack.pop() {
                    if cur.kind() == "lambda_parameter" {
                        let mut pcur = cur.walk();
                        for ch in cur.named_children(&mut pcur) {
                            if ch.kind() == "simple_identifier" {
                                lambda_params.push(ch);
                            }
                        }
                    } else if cur == node
                        || matches!(
                            cur.kind(),
                            "lambda_function_type" | "lambda_function_type_parameters"
                        )
                    {
                        let mut ccur = cur.walk();
                        stack.extend(cur.named_children(&mut ccur));
                    }
                }
                for id in lambda_params {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, node.byte_range());
                    }
                }
            }
            "type_parameter" => {
                let mut cur = node.walk();
                if let Some(id) = node
                    .named_children(&mut cur)
                    .find(|c| matches!(c.kind(), "type_identifier" | "simple_identifier"))
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        let scope = node
                            .parent()
                            .and_then(|p| p.parent())
                            .map_or_else(|| node.byte_range(), |gp| gp.byte_range());
                        add_shadow(type_shadows, name, scope.clone());
                        add_shadow(shadows, name, scope);
                    }
                }
            }
            _ => {}
        },
        Grammar::Dart => match kind {
            "function_declaration" | "method_declaration" | "function_expression" => {
                if kind == "method_declaration"
                    && !is_member_def
                    && let Some(body) = node.parent()
                    && let Some(sig) = node.child_by_field_name("signature")
                {
                    let inner = if sig.kind() == "method_signature" {
                        sig.named_child(0)
                    } else {
                        Some(sig)
                    };
                    if let Some(id) = inner.and_then(|s| s.child_by_field_name("name")) {
                        let name = node_text(id, text);
                        if tracked.contains(name) {
                            add_shadow(shadows, name, id.byte_range());
                            add_shadow(shadows, name, body.byte_range());
                        }
                    }
                }
                let body = node.child_by_field_name("body").or_else(|| {
                    (0..node.named_child_count())
                        .filter_map(|i| node.named_child(i as u32))
                        .find(|c| matches!(c.kind(), "function_body" | "block"))
                });
                let params = node
                    .child_by_field_name("parameters")
                    .or_else(|| {
                        let sig = node.child_by_field_name("signature")?;
                        let inner = if sig.kind() == "method_signature" {
                            sig.named_child(0)?
                        } else {
                            sig
                        };
                        inner.child_by_field_name("parameters")
                    })
                    .or_else(|| {
                        (0..node.named_child_count())
                            .filter_map(|i| node.named_child(i as u32))
                            .find(|c| c.kind() == "formal_parameter_list")
                    });
                if let Some(params) = params {
                    let mut stack = vec![params];
                    while let Some(cur) = stack.pop() {
                        if matches!(
                            cur.kind(),
                            "formal_parameter"
                                | "default_formal_parameter"
                                | "default_named_parameter"
                        ) {
                            let param_node = if cur.kind() == "formal_parameter" {
                                Some(cur)
                            } else {
                                (0..cur.named_child_count())
                                    .filter_map(|i| cur.named_child(i as u32))
                                    .find(|c| c.kind() == "formal_parameter")
                            };
                            if let Some(p) = param_node {
                                let name_node = p.child_by_field_name("name").or_else(|| {
                                    let mut pcur = p.walk();
                                    p.named_children(&mut pcur)
                                        .find(|c| c.kind() == "identifier")
                                });
                                if let Some(id) = name_node {
                                    let name = node_text(id, text);
                                    if tracked.contains(name) {
                                        add_shadow(shadows, name, id.byte_range());
                                        if let Some(b) = body {
                                            add_shadow(shadows, name, b.byte_range());
                                        }
                                    }
                                }
                            }
                        } else {
                            let mut ccur = cur.walk();
                            stack.extend(cur.named_children(&mut ccur));
                        }
                    }
                }
            }
            "local_variable_declaration" => {
                let scope_end = enclosing_kind_end(node, &["block", "for_statement"], text.len());
                let mut stack = vec![node];
                while let Some(cur) = stack.pop() {
                    if matches!(
                        cur.kind(),
                        "initialized_variable_declaration" | "initialized_identifier"
                    ) && let Some(id) = cur.child_by_field_name("name")
                    {
                        let name = node_text(id, text);
                        if tracked.contains(name) {
                            add_shadow(shadows, name, id.byte_range());
                            add_shadow(shadows, name, node.end_byte()..scope_end);
                        }
                    }
                    if matches!(
                        cur.kind(),
                        "local_variable_declaration" | "initialized_variable_declaration"
                    ) {
                        let mut ccur = cur.walk();
                        stack.extend(cur.named_children(&mut ccur));
                    }
                }
            }
            "for_statement" | "for_element" => {
                if let Some(id) = node.child_by_field_name("name") {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, id.byte_range());
                        if let Some(body) = node.child_by_field_name("body") {
                            add_shadow(shadows, name, body.byte_range());
                        }
                    }
                }
            }
            "catch_clause" => {
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "catch_parameters" {
                        let mut pcur = ch.walk();
                        for id in ch.named_children(&mut pcur) {
                            if id.kind() == "identifier" {
                                let name = node_text(id, text);
                                if tracked.contains(name) {
                                    add_shadow(shadows, name, node.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "member_declaration" | "class_member_definition" if !is_member_def => {
                if let Some(body) = node.parent() {
                    let mut stack = vec![node];
                    while let Some(cur) = stack.pop() {
                        match cur.kind() {
                            "initialized_identifier"
                            | "static_final_declaration"
                            | "function_signature"
                            | "getter_signature"
                            | "setter_signature" => {
                                if let Some(id) = cur.child_by_field_name("name") {
                                    let name = node_text(id, text);
                                    if tracked.contains(name) {
                                        add_shadow(shadows, name, id.byte_range());
                                        add_shadow(shadows, name, body.byte_range());
                                    }
                                }
                            }
                            "member_declaration"
                            | "class_member_definition"
                            | "declaration"
                            | "initialized_identifier_list"
                            | "static_final_declaration_list" => {
                                let mut ccur = cur.walk();
                                stack.extend(cur.named_children(&mut ccur));
                            }
                            _ => {}
                        }
                    }
                }
            }
            "type_parameter" => {
                if let Some(id) = node
                    .child_by_field_name("name")
                    .or_else(|| node.named_child(0))
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        let scope = node
                            .parent()
                            .and_then(|p| p.parent())
                            .map_or_else(|| node.byte_range(), |gp| gp.byte_range());
                        add_shadow(type_shadows, name, scope.clone());
                        add_shadow(shadows, name, scope);
                    }
                }
            }
            _ => {}
        },
        Grammar::Java => match kind {
            "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration" => {
                let body = node.child_by_field_name("body");
                if let Some(params) = node.child_by_field_name("parameters") {
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        let id = match param.kind() {
                            "formal_parameter" => param.child_by_field_name("name"),
                            "spread_parameter" => {
                                let mut scur = param.walk();
                                param
                                    .named_children(&mut scur)
                                    .find(|c| c.kind() == "variable_declarator")
                                    .and_then(|vd| vd.child_by_field_name("name"))
                            }
                            _ => None,
                        };
                        if let Some(id) = id {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, id.byte_range());
                                if let Some(b) = body {
                                    add_shadow(shadows, name, b.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "lambda_expression" => {
                let body = node.child_by_field_name("body");
                if let Some(params) = node.child_by_field_name("parameters") {
                    let mut ids = Vec::new();
                    match params.kind() {
                        "identifier" => ids.push(params),
                        "inferred_parameters" | "formal_parameters" => {
                            let mut pcur = params.walk();
                            for ch in params.named_children(&mut pcur) {
                                if ch.kind() == "identifier" {
                                    ids.push(ch);
                                } else if let Some(id) = ch.child_by_field_name("name") {
                                    ids.push(id);
                                }
                            }
                        }
                        _ => {}
                    }
                    for id in ids {
                        let name = node_text(id, text);
                        if tracked.contains(name) {
                            add_shadow(shadows, name, id.byte_range());
                            if let Some(b) = body {
                                add_shadow(shadows, name, b.byte_range());
                            }
                        }
                    }
                }
            }
            "local_variable_declaration" => {
                let scope_end = enclosing_kind_end(
                    node,
                    &["block", "switch_block_statement_group", "for_statement"],
                    text.len(),
                );
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "variable_declarator"
                        && let Some(id) = ch.child_by_field_name("name")
                    {
                        let name = node_text(id, text);
                        if tracked.contains(name) {
                            add_shadow(shadows, name, id.byte_range());
                            add_shadow(shadows, name, node.end_byte()..scope_end);
                        }
                    }
                }
            }
            "enhanced_for_statement" => {
                if let Some(id) = node.child_by_field_name("name") {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, id.byte_range());
                        if let Some(b) = node.child_by_field_name("body") {
                            add_shadow(shadows, name, b.byte_range());
                        }
                    }
                }
            }
            "catch_clause" => {
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "catch_formal_parameter"
                        && let Some(id) = ch.child_by_field_name("name")
                    {
                        let name = node_text(id, text);
                        if tracked.contains(name) {
                            add_shadow(shadows, name, node.byte_range());
                        }
                    }
                }
            }
            "resource" => {
                if let Some(id) = node.child_by_field_name("name") {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        let scope_end =
                            enclosing_kind_end(node, &["try_with_resources_statement"], text.len());
                        add_shadow(shadows, name, id.byte_range());
                        add_shadow(shadows, name, node.end_byte()..scope_end);
                    }
                }
            }
            "type_parameter" => {
                if let Some(id) = node.named_child(0) {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        let scope = node
                            .parent()
                            .and_then(|p| p.parent())
                            .map_or_else(|| node.byte_range(), |gp| gp.byte_range());
                        add_shadow(type_shadows, name, scope.clone());
                        add_shadow(shadows, name, scope);
                    }
                }
            }
            _ => {}
        },
        Grammar::CSharp => match kind {
            "method_declaration"
            | "constructor_declaration"
            | "local_function_statement"
            | "lambda_expression"
            | "anonymous_method_expression" => {
                let body = node.child_by_field_name("body");
                if let Some(params) = node.child_by_field_name("parameters") {
                    match params.kind() {
                        "implicit_parameter" => {
                            let name = node_text(params, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, params.byte_range());
                                if let Some(b) = body {
                                    add_shadow(shadows, name, b.byte_range());
                                }
                            }
                        }
                        "parameter_list" => {
                            let mut pcur = params.walk();
                            for param in params.named_children(&mut pcur) {
                                if param.kind() == "parameter"
                                    && let Some(id) = param.child_by_field_name("name")
                                {
                                    let name = node_text(id, text);
                                    if tracked.contains(name) {
                                        add_shadow(shadows, name, id.byte_range());
                                        if let Some(b) = body {
                                            add_shadow(shadows, name, b.byte_range());
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "local_declaration_statement" => {
                let scope_end = enclosing_kind_end(
                    node,
                    &[
                        "block",
                        "switch_section",
                        "for_statement",
                        "using_statement",
                    ],
                    text.len(),
                );
                let mut cur = node.walk();
                for inner in node.named_children(&mut cur) {
                    if inner.kind() == "variable_declaration" {
                        let mut vcur = inner.walk();
                        for decl in inner.named_children(&mut vcur) {
                            if decl.kind() == "variable_declarator"
                                && let Some(id) = decl.child_by_field_name("name").or_else(|| {
                                    let mut icur = decl.walk();
                                    decl.named_children(&mut icur)
                                        .find(|c| c.kind() == "identifier")
                                })
                            {
                                let name = node_text(id, text);
                                if tracked.contains(name) {
                                    add_shadow(shadows, name, id.byte_range());
                                    add_shadow(shadows, name, node.end_byte()..scope_end);
                                }
                            }
                        }
                    }
                }
            }
            "foreach_statement" => {
                if let Some(id) = node
                    .child_by_field_name("left")
                    .filter(|l| l.kind() == "identifier")
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, id.byte_range());
                        if let Some(b) = node.child_by_field_name("body") {
                            add_shadow(shadows, name, b.byte_range());
                        }
                    }
                }
            }
            "catch_clause" => {
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "catch_declaration"
                        && let Some(id) = ch.child_by_field_name("name")
                    {
                        let name = node_text(id, text);
                        if tracked.contains(name) {
                            add_shadow(shadows, name, node.byte_range());
                        }
                    }
                }
            }
            "type_parameter" => {
                if let Some(id) = node
                    .child_by_field_name("name")
                    .or_else(|| node.named_child(0))
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        let scope = node
                            .parent()
                            .and_then(|p| p.parent())
                            .map_or_else(|| node.byte_range(), |gp| gp.byte_range());
                        add_shadow(type_shadows, name, scope.clone());
                        add_shadow(shadows, name, scope);
                    }
                }
            }
            _ => {}
        },
        Grammar::C | Grammar::Cpp | Grammar::ObjectiveC => match kind {
            "function_definition" | "lambda_expression" => {
                // A function declared inside a named `namespace OtherNs { ... }`
                // is distinct from a global (or different-namespace) target.
                if kind == "function_definition"
                    && let Some(ns) = enclosing_kind_node(node, &["namespace_definition"])
                    && let Some(ns_name) =
                        ns.child_by_field_name("name").map(|n| node_text(n, text))
                    && def_owner != Some(ns_name)
                    && let Some(decl) = node.child_by_field_name("declarator")
                    && let Some(id) = cpp_declarator_ident(decl)
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, id.byte_range());
                        if let Some(ns_body) = ns.child_by_field_name("body") {
                            add_shadow(shadows, name, ns_body.byte_range());
                        }
                    }
                }
                let body = node.child_by_field_name("body");
                let mut params = None;
                let mut stack = vec![node];
                while let Some(cur) = stack.pop() {
                    if cur.kind() == "parameter_list" {
                        params = Some(cur);
                        break;
                    }
                    if matches!(
                        cur.kind(),
                        "function_definition"
                            | "lambda_expression"
                            | "function_declarator"
                            | "pointer_declarator"
                            | "reference_declarator"
                            | "abstract_function_declarator"
                            | "lambda_declarator"
                    ) {
                        let mut ccur = cur.walk();
                        for ch in cur.named_children(&mut ccur) {
                            if Some(ch) != body {
                                stack.push(ch);
                            }
                        }
                    }
                }
                if let Some(params) = params {
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        if matches!(
                            param.kind(),
                            "parameter_declaration" | "optional_parameter_declaration"
                        ) && let Some(decl) = param.child_by_field_name("declarator")
                            && let Some(id) = cpp_declarator_ident(decl)
                        {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, id.byte_range());
                                if let Some(b) = body {
                                    add_shadow(shadows, name, b.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "declaration" => {
                let parent_kind = node.parent().map_or("", |p| p.kind());
                let is_local = matches!(
                    parent_kind,
                    "compound_statement" | "for_statement" | "condition_clause"
                );
                if is_local {
                    let scope_end = enclosing_kind_end(
                        node,
                        &[
                            "compound_statement",
                            "for_statement",
                            "if_statement",
                            "while_statement",
                            "switch_statement",
                        ],
                        text.len(),
                    );
                    let mut dcur = node.walk();
                    for decl in node.children_by_field_name("declarator", &mut dcur) {
                        if let Some(id) = cpp_declarator_ident(decl) {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, id.byte_range());
                                add_shadow(shadows, name, node.end_byte()..scope_end);
                            }
                        }
                    }
                }
            }
            "for_range_loop" => {
                if let Some(decl) = node.child_by_field_name("declarator")
                    && let Some(id) = cpp_declarator_ident(decl)
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, id.byte_range());
                        if let Some(b) = node.child_by_field_name("body") {
                            add_shadow(shadows, name, b.byte_range());
                        }
                    }
                }
            }
            "catch_clause" => {
                if let Some(params) = node.child_by_field_name("parameters") {
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        if let Some(decl) = param.child_by_field_name("declarator")
                            && let Some(id) = cpp_declarator_ident(decl)
                        {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, id.byte_range());
                                if let Some(b) = node.child_by_field_name("body") {
                                    add_shadow(shadows, name, b.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "type_parameter_declaration" => {
                let mut cur = node.walk();
                if let Some(id) = node
                    .named_children(&mut cur)
                    .find(|c| matches!(c.kind(), "type_identifier" | "identifier"))
                {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        let scope = enclosing_kind_node(node, &["template_declaration"])
                            .map_or_else(|| node.byte_range(), |t| t.byte_range());
                        add_shadow(type_shadows, name, scope.clone());
                        add_shadow(shadows, name, scope);
                    }
                }
            }
            _ => {}
        },
        Grammar::Ruby => match kind {
            "method" | "singleton_method" | "lambda" | "do_block" | "block" => {
                let body = node.child_by_field_name("body");
                let params = node.child_by_field_name("parameters");
                if let Some(params) = params {
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        let id = match param.kind() {
                            "identifier" => Some(param),
                            "optional_parameter" | "keyword_parameter" => {
                                param.child_by_field_name("name")
                            }
                            "splat_parameter" | "hash_splat_parameter" | "block_parameter" => {
                                param.child_by_field_name("name").or_else(|| {
                                    let mut icur = param.walk();
                                    param
                                        .named_children(&mut icur)
                                        .find(|c| c.kind() == "identifier")
                                })
                            }
                            _ => None,
                        };
                        if let Some(id) = id {
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, id.byte_range());
                                if let Some(b) = body {
                                    add_shadow(shadows, name, b.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            "assignment" | "operator_assignment" => {
                let in_body =
                    enclosing_kind_node(node, &["body_statement", "do_block", "block"]).is_some();
                if in_body
                    && let Some(lhs) = node.child_by_field_name("left")
                    && lhs.kind() == "identifier"
                {
                    let name = node_text(lhs, text);
                    if tracked.contains(name) {
                        let scope_end = enclosing_kind_end(
                            node,
                            &["body_statement", "do_block", "block"],
                            text.len(),
                        );
                        add_shadow(shadows, name, lhs.byte_range());
                        add_shadow(shadows, name, node.end_byte()..scope_end);
                    }
                }
            }
            _ => {}
        },
        Grammar::Php => match kind {
            "namespace_aliasing_clause" => {
                let mut cur = node.walk();
                if let Some(id) = node.named_children(&mut cur).find(|c| c.kind() == "name") {
                    let name = node_text(id, text);
                    if tracked.contains(name) {
                        add_shadow(shadows, name, 0..text.len());
                    }
                }
            }
            "function_definition"
            | "method_declaration"
            | "anonymous_function_creation_expression"
            | "arrow_function" => {
                if matches!(ctx.def_kind, "variable" | "local")
                    && let Some(params) = node.child_by_field_name("parameters")
                {
                    let body = node.child_by_field_name("body");
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        if let Some(var) = param.child_by_field_name("name") {
                            let id = var.named_child(0).unwrap_or(var);
                            let name = node_text(id, text);
                            if tracked.contains(name) {
                                add_shadow(shadows, name, id.byte_range());
                                if let Some(b) = body {
                                    add_shadow(shadows, name, b.byte_range());
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        },
        Grammar::Zig => match kind {
            "function_declaration" => {
                let mut cur = node.walk();
                let mut params = None;
                let mut body = None;
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "parameters" {
                        params = Some(ch);
                    } else if ch.kind() == "block" {
                        body = Some(ch);
                    }
                }
                if let Some(params) = params {
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        if param.kind() == "parameter" {
                            let mut icur = param.walk();
                            if let Some(id) = param
                                .named_children(&mut icur)
                                .find(|c| c.kind() == "identifier")
                            {
                                let name = node_text(id, text);
                                if tracked.contains(name) {
                                    add_shadow(shadows, name, id.byte_range());
                                    if let Some(b) = body {
                                        add_shadow(shadows, name, b.byte_range());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            "variable_declaration" => {
                if node.parent().is_some_and(|p| p.kind() == "block") {
                    let mut cur = node.walk();
                    if let Some(id) = node
                        .named_children(&mut cur)
                        .find(|c| c.kind() == "identifier")
                    {
                        let name = node_text(id, text);
                        if tracked.contains(name) {
                            let scope_end = enclosing_kind_end(node, &["block"], text.len());
                            add_shadow(shadows, name, id.byte_range());
                            add_shadow(shadows, name, node.end_byte()..scope_end);
                        }
                    }
                }
            }
            "payload" => {
                let mut cur = node.walk();
                for ch in node.named_children(&mut cur) {
                    if ch.kind() == "identifier" {
                        let name = node_text(ch, text);
                        if tracked.contains(name) {
                            add_shadow(shadows, name, ch.byte_range());
                            if let Some(parent) = node.parent() {
                                add_shadow(shadows, name, node.end_byte()..parent.end_byte());
                            }
                        }
                    }
                }
            }
            _ => {}
        },
        _ => {}
    }

    // In class/struct/enum-bearing languages, when renaming a top-level symbol,
    // a member declaration of the same name inside a type body shadows it inside
    // that type body (except in the target owner itself when renaming a member).
    if !is_member_def
        && matches!(
            grammar,
            Grammar::Java | Grammar::CSharp | Grammar::C | Grammar::Cpp | Grammar::Zig
        )
    {
        let member_name_and_body: Option<(tree_sitter::Node<'_>, tree_sitter::Node<'_>)> =
            match (grammar, kind) {
                (Grammar::Java, "field_declaration") => {
                    let body = node.parent().filter(|p| {
                        matches!(
                            p.kind(),
                            "class_body" | "enum_body_declarations" | "interface_body"
                        )
                    });
                    let mut cur = node.walk();
                    let name = node
                        .named_children(&mut cur)
                        .find(|c| c.kind() == "variable_declarator")
                        .and_then(|vd| vd.child_by_field_name("name"));
                    name.zip(body)
                }
                (Grammar::Java, "method_declaration") => {
                    let body = node.parent().filter(|p| {
                        matches!(
                            p.kind(),
                            "class_body" | "enum_body_declarations" | "interface_body"
                        )
                    });
                    node.child_by_field_name("name").zip(body)
                }
                (Grammar::CSharp, "field_declaration") => {
                    let body = node.parent().filter(|p| p.kind() == "declaration_list");
                    let mut cur = node.walk();
                    let name = node
                        .named_children(&mut cur)
                        .find(|c| c.kind() == "variable_declaration")
                        .and_then(|vd| {
                            let mut vcur = vd.walk();
                            vd.named_children(&mut vcur)
                                .find(|c| c.kind() == "variable_declarator")
                        })
                        .and_then(|vd| {
                            vd.child_by_field_name("name").or_else(|| vd.named_child(0))
                        });
                    name.zip(body)
                }
                (Grammar::CSharp, "method_declaration" | "property_declaration") => {
                    let body = node.parent().filter(|p| p.kind() == "declaration_list");
                    node.child_by_field_name("name").zip(body)
                }
                _ => None,
            };
        if let Some((id, body)) = member_name_and_body {
            let name = node_text(id, text);
            let same_owner = def_owner.is_some_and(|o| o == name);
            if tracked.contains(name) && !same_owner {
                add_shadow(shadows, name, id.byte_range());
                add_shadow(shadows, name, body.byte_range());
            }
        }
    }
}

/// Checks whether `node` appears strictly before an unnamed punctuation token
/// `punct` (e.g. `"="` or `":"`) among direct children of `parent`.
fn is_before_sibling_punct(
    parent: tree_sitter::Node<'_>,
    node: tree_sitter::Node<'_>,
    punct: &str,
) -> bool {
    (0..parent.child_count())
        .filter_map(|i| parent.child(i as u32))
        .find(|c| c.kind() == punct)
        .is_some_and(|tok| node.end_byte() <= tok.start_byte())
}

/// Evaluates AST-role safety for Tree-sitter languages beyond JS/TS, Python,
/// and Go. Returns `Ok(true)` if `node` must be EXCLUDED from the rename,
/// `Ok(false)` if it is safe to rename, or `Err` to fail closed on an unproven
/// member receiver.
#[allow(clippy::too_many_arguments)]
fn other_lang_exclude_or_fail(
    grammar: Grammar,
    node: tree_sitter::Node<'_>,
    parent: Option<tree_sitter::Node<'_>>,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
    is_member_def: bool,
    is_var_def: bool,
    is_shadowed: bool,
    is_type_shadowed: bool,
) -> Result<bool> {
    let pkind = parent.map_or("", |p| p.kind());
    let def_owner = symbol_short_and_scope(ctx.def_qualified)
        .1
        .and_then(|s| s.rsplit("::").next())
        .filter(|s| *s != ctx.def_file);
    let is_member_def = is_member_def && def_owner.is_some();
    let check_member_receiver = |recv_node: Option<tree_sitter::Node<'_>>| -> Result<bool> {
        if !is_member_def {
            return Ok(true);
        }
        let recv_text = recv_node.map_or("", |r| node_text(r, text));
        if matches!(recv_text, "this" | "self" | "Self" | "$this")
            || def_owner.is_some_and(|owner| recv_text == owner)
        {
            return Ok(false);
        }
        let line = syntax_check::line_column(text, node.start_byte()).0;
        bail!(
            "cannot prove receiver type for `{recv_text}.{}` at {}:{line}; rename member references manually",
            ctx.old_name,
            ctx.file
        );
    };

    // Helper: exclude bare / member-declaration occurrences that sit inside a
    // different type declaration when renaming a type member (`Owner::member`).
    let in_different_owner_type = || -> bool {
        if !is_member_def {
            return false;
        }
        let Some(owner) = def_owner else {
            return false;
        };
        let enclosing_type = std::iter::successors(parent, tree_sitter::Node::parent).find(|anc| {
            matches!(
                anc.kind(),
                "class_declaration"
                    | "interface_declaration"
                    | "annotation_type_declaration"
                    | "struct_declaration"
                    | "enum_declaration"
                    | "object_declaration"
                    | "record_declaration"
                    | "protocol_declaration"
                    | "mixin_declaration"
                    | "class_specifier"
                    | "struct_specifier"
                    | "class"
                    | "module"
            )
        });
        enclosing_type
            .and_then(|ty| ty.child_by_field_name("name"))
            .is_some_and(|ty_name| node_text(ty_name, text) != owner)
    };

    match grammar {
        Grammar::Kotlin => {
            // Named argument label: `fn(foo = foo)` -> exclude `foo` before `=`.
            let is_named_arg_label = pkind == "value_argument"
                && parent.is_some_and(|p| {
                    p.child_by_field_name("name") == Some(node)
                        || is_before_sibling_punct(p, node, "=")
                });
            // Member navigation `obj.foo` / `obj?.foo`.
            let nav_recv = if pkind == "navigation_suffix" {
                Some(
                    parent
                        .and_then(|p| p.parent())
                        .and_then(|gp| gp.named_child(0)),
                )
            } else if pkind == "navigation_expression"
                && parent.is_some_and(|p| p.named_child(0) != Some(node))
            {
                Some(parent.and_then(|p| p.named_child(0)))
            } else {
                None
            };
            if let Some(recv) = nav_recv {
                return check_member_receiver(recv);
            }
            // Callable reference `Obj::foo` (keep bare `::foo`).
            let is_member_ref = pkind == "callable_reference"
                && parent
                    .is_some_and(|p| p.named_child_count() >= 2 && p.named_child(0) != Some(node));
            if is_member_ref {
                return check_member_receiver(parent.and_then(|p| p.named_child(0)));
            }
            let is_label_or_pkg = pkind == "label"
                || pkind == "import_alias"
                || enclosing_kind_node(node, &["package_header"]).is_some();
            if is_named_arg_label || is_label_or_pkg {
                return Ok(true);
            }
        }
        Grammar::Swift => {
            // Named argument label: `fn(foo: foo)` -> exclude label before `:`.
            let is_named_arg_label = pkind == "value_argument_label"
                || (pkind == "value_argument"
                    && parent.is_some_and(|p| {
                        p.child_by_field_name("label") == Some(node)
                            || p.child_by_field_name("name") == Some(node)
                            || is_before_sibling_punct(p, node, ":")
                    }));
            // Tuple label: `(foo: foo)` -> exclude label immediately followed by `:`.
            let is_tuple_label = matches!(pkind, "tuple_expression" | "tuple_type_item")
                && node.next_sibling().is_some_and(|s| s.kind() == ":");
            // Function parameter external/internal labels `func g(foo x: Int)`.
            let is_param_label = pkind == "parameter"
                && parent.is_some_and(|p| {
                    p.child_by_field_name("external_name") == Some(node)
                        || p.child_by_field_name("name") == Some(node)
                        || is_before_sibling_punct(p, node, ":")
                });
            // Member navigation `obj.foo` and implicit member `.foo`.
            if pkind == "navigation_suffix" {
                let recv = parent
                    .and_then(|p| p.parent())
                    .filter(|gp| gp.kind() == "navigation_expression")
                    .and_then(|gp| {
                        gp.child_by_field_name("target")
                            .or_else(|| gp.named_child(0))
                    });
                return check_member_receiver(recv);
            }
            let is_implicit_member = pkind == "prefix_expression"
                && parent.is_some_and(|p| p.child(0).is_some_and(|c| c.kind() == "."));
            let is_label_or_keypath = matches!(
                pkind,
                "statement_label" | "control_transfer_statement" | "key_path_expression"
            );
            if is_named_arg_label
                || is_tuple_label
                || is_param_label
                || is_implicit_member
                || is_label_or_keypath
            {
                return Ok(true);
            }
        }
        Grammar::Dart => {
            // Named argument label (`fn(foo: foo)`) parses as `(named_argument (label (identifier) ":") expr)`.
            let is_label = pkind == "label"
                || (pkind == "named_argument"
                    && parent.is_some_and(|p| is_before_sibling_punct(p, node, ":")));
            // Member / cascade selectors `obj.foo`, `obj?.foo`, `obj..foo`.
            if matches!(
                pkind,
                "unconditional_assignable_selector"
                    | "conditional_assignable_selector"
                    | "cascade_selector"
            ) {
                let recv = parent
                    .and_then(|p| p.parent())
                    .and_then(|gp| gp.prev_named_sibling());
                return check_member_receiver(recv);
            }
            if matches!(
                pkind,
                "member_expression" | "null_aware_member_expression" | "cascade_call_expression"
            ) && parent.is_some_and(|p| p.child_by_field_name("property") == Some(node))
            {
                let recv = parent
                    .and_then(|p| p.child_by_field_name("object").or_else(|| p.named_child(0)));
                return check_member_receiver(recv);
            }
            let is_ctor_formal = matches!(
                pkind,
                "initializing_formal_parameter" | "super_formal_parameter" | "library_name"
            );
            if is_label || is_ctor_formal {
                return Ok(true);
            }
        }
        Grammar::Java => {
            // Annotation element pair `@Ann(foo = foo)` -> exclude key before `=`.
            let is_ann_key = pkind == "element_value_pair"
                && parent.is_some_and(|p| {
                    p.child_by_field_name("key") == Some(node)
                        || p.child_by_field_name("name") == Some(node)
                        || is_before_sibling_punct(p, node, "=")
                });
            if pkind == "field_access"
                && parent.is_some_and(|p| p.child_by_field_name("field") == Some(node))
            {
                return check_member_receiver(parent.and_then(|p| p.child_by_field_name("object")));
            }
            if pkind == "method_invocation"
                && parent.is_some_and(|p| {
                    p.child_by_field_name("name") == Some(node)
                        && p.child_by_field_name("object").is_some()
                })
            {
                return check_member_receiver(parent.and_then(|p| p.child_by_field_name("object")));
            }
            if pkind == "method_reference" && parent.is_some_and(|p| p.named_child(0) != Some(node))
            {
                return check_member_receiver(parent.and_then(|p| p.named_child(0)));
            }
            let is_label_or_pkg = (pkind == "labeled_statement"
                && parent.is_some_and(|p| p.named_child(0) == Some(node)))
                || matches!(pkind, "break_statement" | "continue_statement")
                || enclosing_kind_node(node, &["package_declaration"]).is_some();
            if is_ann_key || is_label_or_pkg {
                return Ok(true);
            }
        }
        Grammar::CSharp => {
            // Named arguments `Fn(foo: foo)` -> `name_colon` or `argument` `name`/`:`,
            // `[Attr(foo = foo)]` -> `name_equals` or `attribute_argument`.
            let is_named_label = matches!(pkind, "name_colon" | "name_equals")
                || (matches!(pkind, "argument" | "attribute_argument")
                    && parent.is_some_and(|p| {
                        p.child_by_field_name("name") == Some(node)
                            || is_before_sibling_punct(p, node, ":")
                            || is_before_sibling_punct(p, node, "=")
                    }));
            // Object initializer property keys `new S { foo = foo }`.
            let is_init_key = pkind == "assignment_expression"
                && parent.is_some_and(|p| {
                    p.child_by_field_name("left") == Some(node)
                        && p.parent()
                            .is_some_and(|gp| gp.kind() == "initializer_expression")
                });
            if pkind == "member_access_expression"
                && parent.is_some_and(|p| p.child_by_field_name("name") == Some(node))
            {
                return check_member_receiver(
                    parent.and_then(|p| p.child_by_field_name("expression")),
                );
            }
            if pkind == "member_binding_expression"
                && parent.is_some_and(|p| p.child_by_field_name("name") == Some(node))
            {
                let recv = parent
                    .and_then(|p| p.parent())
                    .and_then(|gp| gp.child_by_field_name("condition"));
                return check_member_receiver(recv);
            }
            let is_label_or_ns = (pkind == "labeled_statement"
                && parent.is_some_and(|p| p.named_child(0) == Some(node)))
                || pkind == "goto_statement"
                || enclosing_kind_node(
                    node,
                    &["namespace_declaration", "file_scoped_namespace_declaration"],
                )
                .is_some_and(|ns| {
                    ns.child_by_field_name("name").is_some_and(|n| {
                        node.start_byte() >= n.start_byte() && node.end_byte() <= n.end_byte()
                    })
                });
            if is_named_label || is_init_key || is_label_or_ns {
                return Ok(true);
            }
        }
        Grammar::C | Grammar::Cpp | Grammar::ObjectiveC => {
            // Designated initializer `.foo = foo` and member initializers `: foo(foo)`.
            let is_designator = pkind == "field_designator"
                || (pkind == "field_initializer"
                    && parent.is_some_and(|p| p.named_child(0) == Some(node))
                    && !is_member_def);
            if pkind == "field_expression"
                && parent.is_some_and(|p| p.child_by_field_name("field") == Some(node))
            {
                return check_member_receiver(
                    parent.and_then(|p| p.child_by_field_name("argument")),
                );
            }
            let is_other_ns = pkind == "qualified_identifier"
                && parent.is_some_and(|p| {
                    p.child_by_field_name("name") == Some(node)
                        && p.child_by_field_name("scope").is_some_and(|sc| {
                            let sc_text = node_text(sc, text);
                            !sc_text.is_empty() && def_owner != Some(sc_text)
                        })
                });
            let is_field_decl = !is_member_def
                && enclosing_kind_node(node, &["field_declaration"]).is_some_and(|fd| {
                    fd.child_by_field_name("declarator").is_some_and(|d| {
                        node.start_byte() >= d.start_byte() && node.end_byte() <= d.end_byte()
                    })
                });
            let is_label = pkind == "labeled_statement"
                && parent.is_some_and(|p| p.named_child(0) == Some(node));
            if is_designator || is_other_ns || is_field_decl || is_label {
                return Ok(true);
            }
        }
        Grammar::Ruby => {
            // Keyword args / hash keys `fn(foo: foo)` / `{ foo: foo }` / `def g(foo: foo)`.
            let is_kw_or_key = (pkind == "pair"
                && parent.is_some_and(|p| p.child_by_field_name("key") == Some(node)))
                || (pkind == "keyword_parameter"
                    && parent.is_some_and(|p| p.child_by_field_name("name") == Some(node)));
            if pkind == "call"
                && parent.is_some_and(|p| {
                    p.child_by_field_name("method") == Some(node)
                        && p.child_by_field_name("receiver").is_some()
                })
            {
                return check_member_receiver(
                    parent.and_then(|p| p.child_by_field_name("receiver")),
                );
            }
            let is_other_scope = pkind == "scope_resolution"
                && parent.is_some_and(|p| {
                    p.child_by_field_name("name") == Some(node)
                        && p.child_by_field_name("scope").is_some_and(|sc| {
                            let sc_text = node_text(sc, text);
                            !sc_text.is_empty() && def_owner != Some(sc_text)
                        })
                });
            if is_kw_or_key || is_other_scope {
                return Ok(true);
            }
        }
        Grammar::Php => {
            // PHP 8 named arguments `fn(foo: $x)`.
            let is_named_arg = pkind == "argument"
                && parent.is_some_and(|p| p.child_by_field_name("name") == Some(node));
            let is_php_var = pkind == "variable_name" && !is_var_def;
            let is_php_alias = pkind == "namespace_aliasing_clause"
                || (pkind == "namespace_name"
                    && parent
                        .and_then(|p| p.parent())
                        .is_some_and(|gp| gp.kind() == "namespace_definition"));
            if matches!(
                pkind,
                "member_access_expression"
                    | "member_call_expression"
                    | "nullsafe_member_access_expression"
                    | "nullsafe_member_call_expression"
            ) && parent.is_some_and(|p| p.child_by_field_name("name") == Some(node))
            {
                return check_member_receiver(parent.and_then(|p| p.child_by_field_name("object")));
            }
            if matches!(
                pkind,
                "scoped_call_expression"
                    | "scoped_property_access_expression"
                    | "class_constant_access_expression"
            ) && parent.is_some_and(|p| p.child_by_field_name("name") == Some(node))
            {
                return check_member_receiver(parent.and_then(|p| p.child_by_field_name("scope")));
            }
            if is_named_arg || is_php_var || is_php_alias {
                return Ok(true);
            }
        }
        Grammar::Zig => {
            // Struct literal field initializer `.{ .foo = foo }`.
            let is_field_init = pkind == "field_initializer"
                && parent.is_some_and(|p| {
                    p.named_child(0) == Some(node) || is_before_sibling_punct(p, node, "=")
                });
            // Field access `obj.foo`.
            if pkind == "field_expression"
                && parent.is_some_and(|p| p.child_by_field_name("member") == Some(node))
            {
                return check_member_receiver(parent.and_then(|p| p.child_by_field_name("object")));
            }
            // Enum literal `.foo`, struct/enum/union field declarations, labels.
            let is_other_role = pkind == "enum_literal"
                || matches!(pkind, "block_label" | "break_label")
                || (pkind == "container_field"
                    && parent.is_some_and(|p| p.named_child(0) == Some(node))
                    && !is_member_def);
            if is_field_init || is_other_role {
                return Ok(true);
            }
        }
        _ => {}
    }

    if in_different_owner_type()
        || is_shadowed
        || (node.kind() == "type_identifier" && is_type_shadowed)
    {
        return Ok(true);
    }
    Ok(false)
}

fn py_enclosing_fn_body_node(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        if anc.kind() == "function_definition" {
            return anc.child_by_field_name("body");
        }
        cur = anc.parent();
    }
    None
}

fn py_body_declares_global(body: tree_sitter::Node<'_>, text: &str, name: &str) -> bool {
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "function_definition" | "class_definition" | "lambda" => {}
                "global_statement" => {
                    let mut gc = child.walk();
                    if child
                        .named_children(&mut gc)
                        .any(|id| id.kind() == "identifier" && node_text(id, text) == name)
                    {
                        return true;
                    }
                }
                _ => stack.push(child),
            }
        }
    }
    false
}

fn go_composite_type_is_non_struct(ty: tree_sitter::Node<'_>) -> bool {
    matches!(
        ty.kind(),
        "map_type" | "slice_type" | "array_type" | "implicit_length_array_type"
    )
}

fn go_strip_pointer_type(mut ty: tree_sitter::Node<'_>) -> tree_sitter::Node<'_> {
    while ty.kind() == "pointer_type" {
        if let Some(inner) = ty.named_child(0) {
            ty = inner;
        } else {
            break;
        }
    }
    ty
}

fn is_go_struct_literal_field_key(node: tree_sitter::Node<'_>) -> bool {
    if node.kind() != "identifier" {
        return false;
    }
    let Some(lit_elem) = node.parent().filter(|p| p.kind() == "literal_element") else {
        return false;
    };
    let Some(keyed) = lit_elem.parent().filter(|p| p.kind() == "keyed_element") else {
        return false;
    };
    let is_key = keyed
        .child_by_field_name("key")
        .or_else(|| keyed.named_child(0))
        == Some(lit_elem);
    if !is_key {
        return false;
    }
    let Some(lit_val) = keyed.parent().filter(|p| p.kind() == "literal_value") else {
        return false;
    };
    let Some(parent) = lit_val.parent() else {
        return false;
    };
    if parent.kind() == "composite_literal" {
        return parent
            .child_by_field_name("type")
            .is_some_and(|ty| !go_composite_type_is_non_struct(go_strip_pointer_type(ty)));
    }
    // Elided composite literal(s) nested inside a slice/array/map literal, e.g.
    // `[]Box{{Calc: Calc(1)}}`, `map[string][]Box{"a": {{Calc: Calc(1)}}}`,
    // `map[KeyStruct]map[int]int{{Calc: Calc(1)}: {K: V}}`.
    if parent.kind() == "literal_element" {
        // Record each nesting hop from inner `literal_value` outward: `true` if
        // this hop entered through a `keyed_element`'s `key` (for map key types),
        // `false` if through an element or `keyed_element`'s `value`.
        let mut hops: Vec<bool> = Vec::new();
        let mut child = lit_val;
        let mut cur = Some(parent);
        while let Some(anc) = cur {
            match anc.kind() {
                "literal_element" => {
                    if let Some(gp) = anc.parent() {
                        if gp.kind() == "keyed_element" {
                            let via_key =
                                gp.child_by_field_name("key").or_else(|| gp.named_child(0))
                                    == Some(anc);
                            hops.push(via_key);
                            child = gp;
                            cur = gp.parent();
                            continue;
                        } else {
                            hops.push(false);
                        }
                    }
                    child = anc;
                    cur = anc.parent();
                }
                "literal_value" => {
                    child = anc;
                    cur = anc.parent();
                }
                "composite_literal" => {
                    let Some(mut ty) = anc.child_by_field_name("type") else {
                        return true;
                    };
                    let _ = child;
                    for &via_key in hops.iter().rev() {
                        ty = go_strip_pointer_type(ty);
                        let next = match ty.kind() {
                            "slice_type" | "array_type" | "implicit_length_array_type" => {
                                ty.child_by_field_name("element")
                            }
                            "map_type" => {
                                if via_key {
                                    ty.child_by_field_name("key")
                                } else {
                                    ty.child_by_field_name("value")
                                }
                            }
                            _ => None,
                        };
                        match next {
                            Some(inner) => ty = inner,
                            None => return true,
                        }
                    }
                    return !go_composite_type_is_non_struct(go_strip_pointer_type(ty));
                }
                _ => break,
            }
        }
    }
    false
}

/// Checks whether a JS/TS consumer file (`ctx.file != ctx.def_file`) that
/// directly imports `ctx.old_name` via an unaliased named `import_specifier`
/// would collide with or be shadowed by `ctx.new_name`, and therefore should
/// rewrite `import { old }` -> `import { newName as old }` instead of renaming
/// local references.
fn js_named_import_needs_alias(
    tree: &tree_sitter::Tree,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
    old_shadows: &ShadowMap,
    old_type_shadows: &ShadowMap,
) -> Result<bool> {
    if ctx.file == ctx.def_file || !ctx.allow_bare || ctx.allowed_sources.contains(ctx.file) {
        return Ok(false);
    }
    let mut has_unaliased_named = false;
    let mut has_non_aliasable_direct = false;
    let mut top_binds_new = false;
    let new_name = ctx.new_name;
    walk_nodes(tree, |node| {
        let kind = node.kind();
        if kind.contains("comment") {
            return false;
        }
        match kind {
            "import_statement" => {
                let from_allowed = node.child_by_field_name("source").is_some_and(|src| {
                    ctx.spec_matches_allowed(Grammar::JavaScript, node_text(src, text))
                });
                for i in 0..node.child_count() {
                    if let Some(clause) = node.child(i as u32)
                        && clause.kind() == "import_clause"
                    {
                        for j in 0..clause.child_count() {
                            let Some(cc) = clause.child(j as u32) else {
                                continue;
                            };
                            match cc.kind() {
                                "identifier" => {
                                    let id = node_text(cc, text);
                                    if id == new_name {
                                        top_binds_new = true;
                                    }
                                    if from_allowed && id == ctx.old_name {
                                        has_non_aliasable_direct = true;
                                    }
                                }
                                "namespace_import" => {
                                    for k in 0..cc.named_child_count() {
                                        if let Some(id) = cc.named_child(k as u32)
                                            && id.kind() == "identifier"
                                            && node_text(id, text) == new_name
                                        {
                                            top_binds_new = true;
                                        }
                                    }
                                }
                                "named_imports" => {
                                    for k in 0..cc.named_child_count() {
                                        if let Some(spec) = cc.named_child(k as u32)
                                            && spec.kind() == "import_specifier"
                                        {
                                            let bound = spec
                                                .child_by_field_name("alias")
                                                .or_else(|| spec.child_by_field_name("name"))
                                                .map(|n| node_text(n, text));
                                            if bound == Some(new_name) {
                                                top_binds_new = true;
                                            }
                                            if from_allowed
                                                && spec.child_by_field_name("alias").is_none()
                                                && spec.child_by_field_name("name").is_some_and(
                                                    |n| node_text(n, text) == ctx.old_name,
                                                )
                                            {
                                                has_unaliased_named = true;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "function_declaration"
            | "class_declaration"
            | "abstract_class_declaration"
            | "enum_declaration"
            | "type_alias_declaration"
            | "interface_declaration"
                if js_top_level(node) =>
            {
                if node
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, text) == new_name)
                {
                    top_binds_new = true;
                }
            }
            "variable_declarator" => {
                let is_top = node.parent().and_then(|d| d.parent()).is_some_and(|p| {
                    p.kind() == "program"
                        || (p.kind() == "export_statement"
                            && p.parent().is_some_and(|gp| gp.kind() == "program"))
                });
                if is_top && let Some(lhs) = node.child_by_field_name("name") {
                    let mut names = Vec::new();
                    collect_js_pattern_idents(lhs, text, &mut names);
                    if names.contains(&new_name) {
                        top_binds_new = true;
                    }
                }
            }
            _ => {}
        }
        true
    });

    let mut local_capture = false;
    if !top_binds_new && (has_unaliased_named || has_non_aliasable_direct) {
        let probe_ctx = PolyglotRenameCtx {
            old_name: new_name,
            ..*ctx
        };
        let empty_ns = BTreeSet::new();
        let (new_shadows, new_type_shadows) =
            collect_treesitter_shadow_map(tree, text, Grammar::JavaScript, &probe_ctx, &empty_ns);
        let new_val_ranges = new_shadows.get(new_name).map(Vec::as_slice).unwrap_or(&[]);
        let new_ty_ranges = new_type_shadows
            .get(new_name)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if !new_val_ranges.is_empty() || !new_ty_ranges.is_empty() {
            let old_val_ranges = old_shadows
                .get(ctx.old_name)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let old_ty_ranges = old_type_shadows
                .get(ctx.old_name)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            walk_nodes(tree, |node| {
                if local_capture || node.kind().contains("comment") {
                    return false;
                }
                let kind = node.kind();
                if !matches!(
                    kind,
                    "identifier" | "type_identifier" | "shorthand_property_identifier"
                ) || node_text(node, text) != ctx.old_name
                {
                    return true;
                }
                if js_import_export_source(node, text).is_some() {
                    return true;
                }
                let range = node.byte_range();
                let is_type = kind == "type_identifier";
                let old_sh = if is_type {
                    old_ty_ranges
                } else {
                    old_val_ranges
                };
                if old_sh
                    .iter()
                    .any(|r| r.start <= range.start && range.end <= r.end)
                {
                    return true;
                }
                let new_sh = if is_type {
                    new_ty_ranges
                } else {
                    new_val_ranges
                };
                if new_sh
                    .iter()
                    .any(|r| r.start <= range.start && range.end <= r.end)
                {
                    local_capture = true;
                }
                true
            });
        }
    }

    if top_binds_new || local_capture {
        if has_unaliased_named && !has_non_aliasable_direct {
            return Ok(true);
        }
        if has_non_aliasable_direct {
            bail!(
                "name collision: `{new_name}` is already bound in {} and would conflict with renamed import",
                ctx.file
            );
        }
    }
    Ok(false)
}

/// Checks whether a Python consumer file (`ctx.file != ctx.def_file`) that
/// imports `ctx.old_name` via an unaliased `from ... import old` would collide
/// with or be captured by `ctx.new_name`, and therefore should rewrite to
/// `from ... import new_name as old`.
fn py_from_import_needs_alias(
    tree: &tree_sitter::Tree,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
    old_shadows: &ShadowMap,
) -> Result<bool> {
    if ctx.file == ctx.def_file || !ctx.allow_bare || ctx.allowed_sources.contains(ctx.file) {
        return Ok(false);
    }
    let mut has_unaliased_from = false;
    let mut has_wildcard = false;
    let mut top_binds_new = false;
    let new_name = ctx.new_name;
    walk_nodes(tree, |node| {
        let kind = node.kind();
        if kind.contains("comment") {
            return false;
        }
        let in_fn_or_cls =
            py_enclosing_fn_body_node(node).is_some() || py_enclosing_class_body(node).is_some();
        match kind {
            "import_from_statement" if !in_fn_or_cls => {
                let mod_text = node
                    .child_by_field_name("module_name")
                    .map_or("", |m| node_text(m, text));
                let mod_matches = ctx.spec_matches_allowed(Grammar::Python, mod_text);
                for i in 0..node.named_child_count() {
                    let Some(child) = node.named_child(i as u32) else {
                        continue;
                    };
                    if node.child_by_field_name("module_name") == Some(child) {
                        continue;
                    }
                    if child.kind() == "wildcard_import" {
                        if mod_matches {
                            has_wildcard = true;
                        }
                        continue;
                    }
                    let (imported, bound) = py_import_names(child, text);
                    if bound == new_name {
                        top_binds_new = true;
                    }
                    if mod_matches && imported == ctx.old_name && child.kind() != "aliased_import" {
                        has_unaliased_from = true;
                    }
                }
            }
            "import_statement" if !in_fn_or_cls => {
                for i in 0..node.named_child_count() {
                    if let Some(child) = node.named_child(i as u32) {
                        let (_, bound) = py_import_names(child, text);
                        let top = bound.split('.').next().unwrap_or(bound);
                        if top == new_name {
                            top_binds_new = true;
                        }
                    }
                }
            }
            "function_definition" | "class_definition" if !in_fn_or_cls => {
                if node
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, text) == new_name)
                {
                    top_binds_new = true;
                }
            }
            "assignment" if !in_fn_or_cls => {
                if let Some(left) = node.child_by_field_name("left") {
                    let mut names = Vec::new();
                    collect_py_pattern_idents(left, text, &mut names);
                    if names.contains(&new_name) {
                        top_binds_new = true;
                    }
                }
            }
            _ => {}
        }
        true
    });

    let mut local_capture = false;
    if !top_binds_new && (has_unaliased_from || has_wildcard) {
        let probe_ctx = PolyglotRenameCtx {
            old_name: new_name,
            ..*ctx
        };
        let empty_ns = BTreeSet::new();
        let (new_shadows, _) =
            collect_treesitter_shadow_map(tree, text, Grammar::Python, &probe_ctx, &empty_ns);
        let new_ranges = new_shadows.get(new_name).map(Vec::as_slice).unwrap_or(&[]);
        if !new_ranges.is_empty() {
            let old_ranges = old_shadows
                .get(ctx.old_name)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            walk_nodes(tree, |node| {
                if local_capture || node.kind().contains("comment") {
                    return false;
                }
                if node.kind() != "identifier" || node_text(node, text) != ctx.old_name {
                    return true;
                }
                if python_import_from_source(node, text).is_some() {
                    return true;
                }
                let range = node.byte_range();
                if old_ranges
                    .iter()
                    .any(|r| r.start <= range.start && range.end <= r.end)
                {
                    return true;
                }
                if new_ranges
                    .iter()
                    .any(|r| r.start <= range.start && range.end <= r.end)
                {
                    local_capture = true;
                }
                true
            });
        }
    }

    if top_binds_new || local_capture {
        if has_unaliased_from && !has_wildcard {
            return Ok(true);
        }
        if has_wildcard {
            bail!(
                "name collision: `{new_name}` is already bound in {} and would conflict with wildcard import",
                ctx.file
            );
        }
    }
    Ok(false)
}

fn js_check_export_source_collisions(
    tree: &tree_sitter::Tree,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
) -> Result<()> {
    let is_def = ctx.file == ctx.def_file;
    let is_barrel = !is_def && ctx.allowed_sources.contains(ctx.file);
    if !is_def && !is_barrel {
        return Ok(());
    }
    let new_name = ctx.new_name;
    let mut exports_new = false;
    let mut top_binds_new = false;
    let mut barrel_unaliased_reexport = false;
    let mut barrel_unaliased_import = false;

    walk_nodes(tree, |node| {
        let kind = node.kind();
        if kind.contains("comment") {
            return false;
        }
        match kind {
            "export_statement" => {
                let has_source = node.child_by_field_name("source").is_some();
                let from_allowed = node.child_by_field_name("source").is_some_and(|src| {
                    ctx.spec_matches_allowed(Grammar::JavaScript, node_text(src, text))
                });
                for i in 0..node.child_count() {
                    let Some(child) = node.child(i as u32) else {
                        continue;
                    };
                    if child.kind() == "export_clause" {
                        for k in 0..child.named_child_count() {
                            if let Some(spec) = child.named_child(k as u32)
                                && spec.kind() == "export_specifier"
                            {
                                let orig =
                                    spec.child_by_field_name("name").map(|n| node_text(n, text));
                                let alias = spec
                                    .child_by_field_name("alias")
                                    .map(|n| node_text(n, text));
                                let exported = alias.or(orig);
                                if exported == Some(new_name) {
                                    // `export { old as newName }` does not collide with itself.
                                    if !(orig == Some(ctx.old_name) && alias == Some(new_name)) {
                                        exports_new = true;
                                    }
                                }
                                if is_barrel
                                    && orig == Some(ctx.old_name)
                                    && alias.is_none()
                                    && (!has_source || from_allowed)
                                {
                                    barrel_unaliased_reexport = true;
                                }
                            }
                        }
                    }
                }
            }
            "import_statement" if is_barrel => {
                let from_allowed = node.child_by_field_name("source").is_some_and(|src| {
                    ctx.spec_matches_allowed(Grammar::JavaScript, node_text(src, text))
                });
                for i in 0..node.child_count() {
                    if let Some(clause) = node.child(i as u32)
                        && clause.kind() == "import_clause"
                    {
                        for j in 0..clause.child_count() {
                            let Some(cc) = clause.child(j as u32) else {
                                continue;
                            };
                            match cc.kind() {
                                "identifier" => {
                                    if node_text(cc, text) == new_name {
                                        top_binds_new = true;
                                    }
                                }
                                "namespace_import" => {
                                    for k in 0..cc.named_child_count() {
                                        if let Some(id) = cc.named_child(k as u32)
                                            && id.kind() == "identifier"
                                            && node_text(id, text) == new_name
                                        {
                                            top_binds_new = true;
                                        }
                                    }
                                }
                                "named_imports" => {
                                    for k in 0..cc.named_child_count() {
                                        if let Some(spec) = cc.named_child(k as u32)
                                            && spec.kind() == "import_specifier"
                                        {
                                            let bound = spec
                                                .child_by_field_name("alias")
                                                .or_else(|| spec.child_by_field_name("name"))
                                                .map(|n| node_text(n, text));
                                            if bound == Some(new_name) {
                                                top_binds_new = true;
                                            }
                                            if from_allowed
                                                && spec.child_by_field_name("alias").is_none()
                                                && spec.child_by_field_name("name").is_some_and(
                                                    |n| node_text(n, text) == ctx.old_name,
                                                )
                                            {
                                                barrel_unaliased_import = true;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "function_declaration"
            | "class_declaration"
            | "abstract_class_declaration"
            | "enum_declaration"
            | "type_alias_declaration"
            | "interface_declaration"
                if is_barrel && js_top_level(node) =>
            {
                if node
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, text) == new_name)
                {
                    top_binds_new = true;
                    if node
                        .parent()
                        .is_some_and(|p| p.kind() == "export_statement")
                    {
                        exports_new = true;
                    }
                }
            }
            "variable_declarator" if is_barrel => {
                let decl = node.parent();
                let exp_parent = decl.and_then(|d| d.parent());
                let is_top = exp_parent.is_some_and(|p| {
                    p.kind() == "program"
                        || (p.kind() == "export_statement"
                            && p.parent().is_some_and(|gp| gp.kind() == "program"))
                });
                if is_top && let Some(lhs) = node.child_by_field_name("name") {
                    let mut names = Vec::new();
                    collect_js_pattern_idents(lhs, text, &mut names);
                    if names.contains(&new_name) {
                        top_binds_new = true;
                        if exp_parent.is_some_and(|p| p.kind() == "export_statement") {
                            exports_new = true;
                        }
                    }
                }
            }
            _ => {}
        }
        true
    });

    if is_def && exports_new {
        bail!(
            "name collision: `{new_name}` is already exported from {}",
            ctx.file
        );
    }
    if is_barrel
        && barrel_unaliased_reexport
        && (exports_new || (barrel_unaliased_import && top_binds_new))
    {
        bail!(
            "name collision: `{new_name}` is already exported or bound in barrel {}",
            ctx.file
        );
    }
    Ok(())
}

/// Locates every AST-role-verified Tree-sitter identifier leaf equal to
/// `ctx.old_name`, preserving comments, string literals, object keys, Go struct
/// literal keys, Python kwargs/parameters/lambdas, PHP `$vars`, isolating
/// namespace-qualified callers in JS/TS/Python/Go, and failing closed on unsafe
/// JS/TS shorthand destructuring or Vue/Svelte/Astro template references.
#[cfg(test)]
fn find_treesitter_identifier_spans(
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
    grammar: Grammar,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
) -> Result<Vec<(Range<usize>, Option<String>)>> {
    let mut warnings = Vec::new();
    find_treesitter_identifier_spans_with_warnings(
        parser_slot,
        cached_lang,
        grammar,
        text,
        ctx,
        &mut warnings,
    )
}

fn find_treesitter_identifier_spans_with_warnings(
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
    grammar: Grammar,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
    warnings: &mut Vec<String>,
) -> Result<Vec<(Range<usize>, Option<String>)>> {
    let file = ctx.file;
    let def_kind = ctx.def_kind;
    let old_name = ctx.old_name;
    let new_name = ctx.new_name;

    let (parse_grammar, masked, tree) =
        parse_polyglot_for_rename(parser_slot, cached_lang, grammar, text)
            .with_context(|| format!("failed to parse AST in {file}"))?;
    if let Some(script_text) = masked.as_deref()
        && component_template_mentions_ident(text, script_text, old_name)
    {
        bail!(
            "template in {file} references '{old_name}' outside <script>; update manually to avoid desync"
        );
    }
    let parse_input = masked.as_deref().unwrap_or(text);

    let family = parse_grammar.family();
    let is_member_def = matches!(def_kind, "method" | "field")
        || (def_kind == "property"
            && symbol_short_and_scope(ctx.def_qualified).1 != Some(ctx.def_file));
    let is_var_def = matches!(def_kind, "variable" | "local");
    let is_module_def = matches!(def_kind, "module" | "mod");
    let namespaces = collect_treesitter_namespace_imports(&tree, parse_input, parse_grammar, ctx);
    if family == Grammar::Go
        && let Some(facts) = ctx.go_method
    {
        return go_method_spans(&tree, parse_input, ctx, facts, &namespaces);
    }
    if family == Grammar::JavaScript
        && let Some(facts) = ctx.js_member
    {
        return js_member_spans(&tree, parse_input, ctx, facts);
    }
    if family == Grammar::Python
        && let Some(facts) = ctx.py_member
    {
        return py_member_spans(&tree, parse_input, ctx, facts);
    }
    if family == Grammar::JavaScript && !is_member_def {
        js_check_export_source_collisions(&tree, parse_input, ctx)?;
    }
    let (shadow_map, type_shadow_map) =
        collect_treesitter_shadow_map(&tree, parse_input, parse_grammar, ctx, &namespaces);
    let js_alias_import_as_old = family == Grammar::JavaScript
        && !is_member_def
        && js_named_import_needs_alias(&tree, parse_input, ctx, &shadow_map, &type_shadow_map)?;
    let py_alias_import_as_old = family == Grammar::Python
        && !is_member_def
        && py_from_import_needs_alias(&tree, parse_input, ctx, &shadow_map)?;
    let allow_bare = ctx.allow_bare && !js_alias_import_as_old && !py_alias_import_as_old;
    let shadow_ranges = shadow_map.get(old_name).map(Vec::as_slice).unwrap_or(&[]);
    let type_shadow_ranges = type_shadow_map
        .get(old_name)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ns_active = |obj: tree_sitter::Node<'_>| -> bool {
        let obj_text = node_text(obj, parse_input);
        if !namespaces.contains(obj_text) {
            return false;
        }
        let root_ns = obj_text.split('.').next().unwrap_or(obj_text);
        let obj_range = obj.byte_range();
        !shadow_map.get(root_ns).is_some_and(|ranges| {
            ranges
                .iter()
                .any(|r| r.start <= obj_range.start && obj_range.end <= r.end)
        })
    };

    let mut spans: Vec<(Range<usize>, Option<String>)> = Vec::new();
    let mut cursor = tree.walk();
    'walk: loop {
        let node = cursor.node();
        let kind = node.kind();
        let skip_subtree = kind.contains("comment");

        if !skip_subtree && is_treesitter_identifier(parse_grammar, node) {
            let range = node.byte_range();
            if text.get(range.clone()) == Some(old_name) {
                let parent = node.parent();
                let pkind = parent.map_or("", |p| p.kind());
                let is_shadowed = shadow_ranges
                    .iter()
                    .any(|r| r.start <= range.start && range.end <= r.end);
                let is_type_shadowed = type_shadow_ranges
                    .iter()
                    .any(|r| r.start <= range.start && range.end <= r.end);

                // 1. JS/TS shorthand object literals & destructuring patterns.
                if family == Grammar::JavaScript && kind == "shorthand_property_identifier_pattern"
                {
                    if !is_member_def
                        && (js_destructured_value(node).is_some_and(ns_active)
                            || js_destructured_require_matches(node, parse_input, ctx))
                    {
                        // `const { load } = ns` / `const { load } = require("./a")` keeps
                        // its local name while updating the unpacked export key.
                        spans.push((range, Some(format!("{new_name}: {old_name}"))));
                    } else if !is_member_def
                        && allow_bare
                        && !is_shadowed
                        && js_is_assignment_destructuring(node)
                    {
                        // `({ load } = obj)` assigns property `load` into the outer binding;
                        // expand to `{ load: fetch }` so the property key stays intact.
                        spans.push((range, Some(format!("{old_name}: {new_name}"))));
                    } else if is_member_def {
                        let line = syntax_check::line_column(text, range.start).0;
                        bail!(
                            "shorthand destructuring `{{ {old_name} }}` in {file}:{line} would change object property keys; rewrite to explicit `{old_name}: alias` before renaming"
                        );
                    }
                } else if family == Grammar::JavaScript && kind == "shorthand_property_identifier" {
                    if is_member_def {
                        let line = syntax_check::line_column(text, range.start).0;
                        bail!(
                            "shorthand property `{{ {old_name} }}` in {file}:{line} also binds a variable; expand explicitly before renaming"
                        );
                    }
                    if allow_bare && !is_shadowed {
                        spans.push((range, Some(format!("{old_name}: {new_name}"))));
                    }
                } else {
                    let mut include = true;
                    let mut custom_replacement: Option<String> = None;
                    // The key of `const { load: l } = ns` names the export it unpacks.
                    let ns_key = family == Grammar::JavaScript
                        && !is_member_def
                        && pkind == "pair_pattern"
                        && parent.and_then(|p| p.child_by_field_name("key")) == Some(node)
                        && js_destructured_value(node).is_some_and(ns_active);

                    // 2. Property / field identifiers across all languages.
                    if matches!(kind, "property_identifier" | "field_identifier") {
                        include = if pkind == "jsx_attribute" {
                            false
                        } else if is_member_def || ns_key {
                            true
                        } else if matches!(pkind, "member_expression" | "nested_identifier")
                            && parent.and_then(|p| p.child_by_field_name("property")) == Some(node)
                        {
                            parent
                                .and_then(|p| p.child_by_field_name("object"))
                                .is_some_and(ns_active)
                        } else if pkind == "selector_expression"
                            && parent.and_then(|p| p.child_by_field_name("field")) == Some(node)
                        {
                            parent
                                .and_then(|p| p.child_by_field_name("operand"))
                                .is_some_and(ns_active)
                        } else if family == Grammar::JavaScript
                            && let Some(src) = js_import_export_source(node, parse_input)
                        {
                            ctx.spec_matches_allowed(family, src)
                        } else {
                            false
                        };
                    }

                    // 2b. Go AST-role & package-qualified filtering (`alpha.Load`, `alpha.Config`, `Box{Calc: ...}`).
                    if include && family == Grammar::Go && !is_member_def {
                        let is_selector_field = pkind == "selector_expression"
                            && parent.and_then(|p| p.child_by_field_name("field")) == Some(node);
                        let is_qualified_type_name = pkind == "qualified_type"
                            && parent.and_then(|p| p.child_by_field_name("name")) == Some(node);
                        if is_qualified_type_name {
                            include = parent
                                .and_then(|p| p.child_by_field_name("package"))
                                .is_some_and(ns_active);
                        } else if (kind == "package_identifier" && !is_module_def)
                            || (!is_selector_field
                                && (!allow_bare
                                    || is_shadowed
                                    || is_go_struct_literal_field_key(node)))
                        {
                            include = false;
                        }
                    }

                    // 3. JS/TS AST-role filtering.
                    if include && family == Grammar::JavaScript {
                        let is_member_prop =
                            matches!(pkind, "member_expression" | "nested_identifier")
                                && parent.and_then(|p| p.child_by_field_name("property"))
                                    == Some(node);
                        let is_nested_type_name = pkind == "nested_type_identifier"
                            && parent.and_then(|p| p.child_by_field_name("name")) == Some(node);
                        let is_jsx_tag_name =
                            matches!(
                                pkind,
                                "jsx_opening_element"
                                    | "jsx_closing_element"
                                    | "jsx_self_closing_element"
                            ) && parent.and_then(|p| p.child_by_field_name("name")) == Some(node);
                        let is_jsx_intrinsic_tag = is_jsx_tag_name
                            && old_name
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_lowercase());
                        let is_jsx_namespace = pkind == "jsx_namespace_name";
                        let import_export_src = js_import_export_source(node, parse_input);
                        let is_import_or_export_alias =
                            matches!(pkind, "import_specifier" | "export_specifier")
                                && parent.and_then(|p| p.child_by_field_name("alias"))
                                    == Some(node);
                        let is_ns_alias = pkind == "namespace_import" && !is_module_def;
                        let is_param_binding = def_kind != "local"
                            && ((matches!(pkind, "required_parameter" | "optional_parameter")
                                && parent.and_then(|p| p.child_by_field_name("pattern"))
                                    == Some(node))
                                || (matches!(
                                    pkind,
                                    "assignment_pattern" | "object_assignment_pattern"
                                ) && parent.and_then(|p| p.child_by_field_name("left"))
                                    == Some(node))
                                || pkind == "formal_parameters"
                                || pkind == "array_pattern"
                                || (pkind == "arrow_function"
                                    && parent.and_then(|p| p.child_by_field_name("parameter"))
                                        == Some(node))
                                || (pkind == "catch_clause"
                                    && parent.and_then(|p| p.child_by_field_name("parameter"))
                                        == Some(node))
                                || (pkind == "rest_pattern"
                                    && parent.and_then(|p| p.named_child(0)) == Some(node))
                                || (pkind == "pair_pattern"
                                    && parent.and_then(|p| p.child_by_field_name("value"))
                                        == Some(node)));
                        if let Some(src) = import_export_src {
                            include = ctx.spec_matches_allowed(family, src);
                            if include
                                && js_alias_import_as_old
                                && pkind == "import_specifier"
                                && parent
                                    .and_then(|p| p.child_by_field_name("alias"))
                                    .is_none()
                            {
                                custom_replacement = Some(format!("{new_name} as {old_name}"));
                            }
                        } else if is_nested_type_name {
                            include = parent
                                .and_then(|p| p.child_by_field_name("module"))
                                .is_some_and(ns_active);
                        } else if is_jsx_intrinsic_tag
                            || is_jsx_namespace
                            || is_import_or_export_alias
                            || is_ns_alias
                            || is_param_binding
                            || (is_shadowed && kind == "identifier")
                            || (is_type_shadowed && kind == "type_identifier")
                            || (!is_member_def && !is_member_prop && !ns_key && !allow_bare)
                        {
                            include = false;
                        } else if is_jsx_tag_name
                            && new_name
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_lowercase())
                        {
                            let line = syntax_check::line_column(text, range.start).0;
                            bail!(
                                "cannot rename JSX component `{old_name}` in {file}:{line} to lowercase `{new_name}`: JSX treats lowercase tag names as intrinsic HTML elements"
                            );
                        }
                    }

                    // 4. Python AST-role filtering (kwargs, parameter names, attribute receivers, aliases).
                    if include && family == Grammar::Python {
                        let is_kwarg_name = (pkind == "keyword_argument"
                            && parent.and_then(|p| p.child_by_field_name("name")) == Some(node))
                            || (pkind == "keyword_pattern"
                                && parent.and_then(|p| p.named_child(0)) == Some(node));
                        let is_param_name = def_kind != "local"
                            && ((matches!(pkind, "default_parameter" | "typed_default_parameter")
                                && parent.and_then(|p| p.child_by_field_name("name"))
                                    == Some(node))
                                || (pkind == "typed_parameter"
                                    && parent.and_then(|p| p.named_child(0)) == Some(node))
                                || matches!(
                                    pkind,
                                    "parameters"
                                        | "lambda_parameters"
                                        | "list_splat_pattern"
                                        | "dictionary_splat_pattern"
                                ));
                        let is_import_alias = pkind == "aliased_import"
                            && parent.and_then(|p| p.child_by_field_name("alias")) == Some(node);
                        let is_import_module_seg = !is_module_def
                            && pkind == "dotted_name"
                            && parent.and_then(|p| p.parent()).is_some_and(|gp| {
                                gp.kind() == "import_statement"
                                    || (gp.kind() == "aliased_import"
                                        && gp
                                            .parent()
                                            .is_some_and(|ggp| ggp.kind() == "import_statement"))
                                    || (gp.kind() == "import_from_statement"
                                        && gp.child_by_field_name("module_name") == parent)
                            });
                        let is_attr_access = pkind == "attribute"
                            && parent.and_then(|p| p.child_by_field_name("attribute"))
                                == Some(node);
                        let is_unrelated_attr = is_attr_access
                            && !is_member_def
                            && !parent
                                .and_then(|p| p.child_by_field_name("object"))
                                .is_some_and(ns_active);
                        if let Some(src) = python_import_from_source(node, parse_input) {
                            include = ctx.spec_matches_allowed(family, src);
                            if include
                                && py_alias_import_as_old
                                && parent
                                    .and_then(|p| p.parent())
                                    .is_some_and(|gp| gp.kind() == "import_from_statement")
                            {
                                custom_replacement = Some(format!("{new_name} as {old_name}"));
                            }
                        } else if is_kwarg_name
                            || is_param_name
                            || is_import_alias
                            || is_import_module_seg
                            || is_unrelated_attr
                            || (is_shadowed && !is_attr_access)
                            || (!is_member_def && !is_attr_access && !allow_bare)
                        {
                            include = false;
                        }
                    }

                    // 5. AST-role, named-argument, property-key, member-access, and lexical
                    //    shadowing guards for Kotlin, Swift, Dart, Java, C#, C/C++, Ruby, PHP, Zig.
                    if include
                        && is_same_file_only_polyglot(family)
                        && other_lang_exclude_or_fail(
                            parse_grammar,
                            node,
                            parent,
                            parse_input,
                            ctx,
                            is_member_def,
                            is_var_def,
                            is_shadowed,
                            is_type_shadowed,
                        )?
                    {
                        include = false;
                    }

                    if include {
                        spans.push((range, custom_replacement));
                    }
                }
            }
        }
        if !skip_subtree && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    // `__all__` lists a module-level definition by name.
    if family == Grammar::Python
        && !is_member_def
        && symbol_short_and_scope(ctx.def_qualified).1 == Some(ctx.def_file)
    {
        let static_all = py_all_entries(&tree, parse_input, old_name);
        let dynamic_all = py_all_dynamic_mentions(&tree, parse_input, old_name, &static_all);
        if allow_bare {
            let mut noted_lines = BTreeSet::new();
            for range in &static_all {
                let line = syntax_check::line_column(text, range.start).0;
                if noted_lines.insert(line) {
                    warnings.push(format!(
                        "{file}:L{line} updates `__all__` export `{old_name}` -> `{new_name}`; review public API and wildcard importers"
                    ));
                }
            }
            spans.extend(static_all.into_iter().map(|range| (range, None)));
        } else {
            let mut noted_lines = BTreeSet::new();
            for range in &static_all {
                let line = syntax_check::line_column(text, range.start).0;
                if noted_lines.insert(line) {
                    warnings.push(format!(
                        "{file}:L{line} lists `{old_name}` in `__all__` (not rewritten because local binding was kept or aliased); review manually"
                    ));
                }
            }
        }
        for line in dynamic_all {
            warnings.push(format!(
                "{file}:L{line} dynamically references `{old_name}` in `__all__`; review manually"
            ));
        }
    }
    spans.sort_by_key(|(range, _)| (range.start, range.end));
    spans.dedup_by(|a, b| a.0 == b.0);
    Ok(spans)
}

/// Lines where module-level `__all__` mentions `old_name` outside plain static
/// string entries already captured by `py_all_entries` (e.g. f-strings,
/// interpolated/escaped strings, or dynamic expressions).
fn py_all_dynamic_mentions(
    tree: &tree_sitter::Tree,
    text: &str,
    old_name: &str,
    static_entries: &[Range<usize>],
) -> Vec<usize> {
    let is_all = |node: tree_sitter::Node<'_>| {
        node.kind() == "identifier" && node_text(node, text) == "__all__"
    };
    let mut lines = BTreeSet::new();
    walk_nodes(tree, |node| {
        let value = match node.kind() {
            "assignment" | "augmented_assignment" => node
                .child_by_field_name("left")
                .filter(|left| is_all(*left))
                .and_then(|_| node.child_by_field_name("right")),
            "call" => node
                .child_by_field_name("function")
                .filter(|function| {
                    function.kind() == "attribute"
                        && function.child_by_field_name("object").is_some_and(is_all)
                        && function
                            .child_by_field_name("attribute")
                            .is_some_and(|name| {
                                matches!(
                                    node_text(name, text),
                                    "append" | "extend" | "insert" | "remove"
                                )
                            })
                })
                .and_then(|_| node.child_by_field_name("arguments")),
            _ => None,
        };
        match value {
            Some(value)
                if py_enclosing_fn_body(node).is_none()
                    && py_enclosing_class_body(node).is_none() =>
            {
                let mut stack = vec![value];
                while let Some(part) = stack.pop() {
                    if part.kind() == "string" {
                        let range = part.byte_range();
                        let covered = static_entries
                            .iter()
                            .any(|r| range.start <= r.start && r.end <= range.end);
                        if !covered && contains_ident_word(node_text(part, text), old_name) {
                            lines.insert(syntax_check::line_column(text, range.start).0);
                        }
                    } else {
                        stack.extend(
                            (0..part.named_child_count())
                                .filter_map(|i| part.named_child(i as u32)),
                        );
                    }
                }
                false
            }
            _ => !node.kind().contains("comment"),
        }
    });
    lines.into_iter().collect()
}

/// Whether `def` is a member of a class or type: a method, field or property,
/// or a function defined in a class body.
fn polyglot_class_member(index: &Index, def: &justless_graph::index::Definition) -> bool {
    if matches!(def.kind.as_str(), "method" | "field" | "property") {
        return true;
    }
    let Some(owner) = symbol_short_and_scope(&def.qualified).1 else {
        return false;
    };
    index.definitions.iter().any(|other| {
        other.qualified == owner
            && other.location.file == def.location.file
            && matches!(
                other.kind.as_str(),
                "class" | "interface" | "struct" | "enum" | "type"
            )
    })
}

/// The value a destructuring declaration unpacks, `ns` in `const { load } = ns`,
/// for a key of its object pattern.
fn js_destructured_value(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut pattern = node.parent()?;
    if matches!(pattern.kind(), "object_assignment_pattern" | "pair_pattern") {
        pattern = pattern.parent()?;
    }
    if pattern.kind() != "object_pattern" {
        return None;
    }
    let declarator = pattern
        .parent()
        .filter(|parent| parent.kind() == "variable_declarator")?;
    if declarator.child_by_field_name("name") != Some(pattern) {
        return None;
    }
    declarator
        .child_by_field_name("value")
        .filter(|value| value.kind() == "identifier")
}

/// Whether `node` (a key in an object pattern) unpacks a CommonJS `require(...)`
/// call whose module specifier matches one of `ctx.allowed_sources`.
fn js_destructured_require_matches(
    node: tree_sitter::Node<'_>,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
) -> bool {
    let Some(mut pattern) = node.parent() else {
        return false;
    };
    if matches!(pattern.kind(), "object_assignment_pattern" | "pair_pattern") {
        let Some(p) = pattern.parent() else {
            return false;
        };
        pattern = p;
    }
    if pattern.kind() != "object_pattern" {
        return false;
    }
    let Some(declarator) = pattern
        .parent()
        .filter(|parent| parent.kind() == "variable_declarator")
    else {
        return false;
    };
    if declarator.child_by_field_name("name") != Some(pattern) {
        return false;
    }
    let Some(val) = declarator.child_by_field_name("value") else {
        return false;
    };
    val.kind() == "call_expression"
        && val
            .child_by_field_name("function")
            .is_some_and(|f| node_text(f, text) == "require")
        && val
            .child_by_field_name("arguments")
            .and_then(|args| args.named_child(0))
            .is_some_and(|arg| ctx.spec_matches_allowed(Grammar::JavaScript, node_text(arg, text)))
}

/// Whether a destructuring pattern node sits on the left-hand side of an
/// `assignment_expression` (`({ status } = res)`), assigning into an existing
/// binding rather than declaring a new local variable.
fn js_is_assignment_destructuring(node: tree_sitter::Node<'_>) -> bool {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "object_assignment_pattern"
            | "assignment_pattern"
            | "pair_pattern"
            | "object_pattern"
            | "array_pattern"
            | "rest_pattern"
            | "parenthesized_expression" => cur = parent,
            "assignment_expression" => {
                return parent.child_by_field_name("left") == Some(cur);
            }
            _ => return false,
        }
    }
    false
}

/// The body of the class whose own scope holds `node`, with no function,
/// lambda or comprehension between them.
fn py_enclosing_class_body(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        match anc.kind() {
            "function_definition"
            | "lambda"
            | "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => return None,
            "class_definition" => return anc.child_by_field_name("body"),
            _ => cur = anc.parent(),
        }
    }
    None
}

/// The parts of class body `body`, from byte `from` on, that run in the class
/// scope. Function and lambda bodies, nested class bodies and comprehensions
/// past their first iterable cannot see class-level names.
fn py_class_scope_ranges(body: tree_sitter::Node<'_>, from: usize) -> Vec<Range<usize>> {
    let mut holes: Vec<Range<usize>> = Vec::new();
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        let children = (0..node.named_child_count()).filter_map(|i| node.named_child(i as u32));
        match node.kind() {
            "function_definition" | "lambda" | "class_definition" => {
                let inner = node.child_by_field_name("body");
                if let Some(inner) = inner {
                    holes.push(inner.byte_range());
                }
                stack.extend(children.filter(|child| Some(*child) != inner));
            }
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let first = children
                    .clone()
                    .find(|child| child.kind() == "for_in_clause")
                    .and_then(|clause| clause.child_by_field_name("right"));
                match first {
                    Some(iterable) => {
                        holes.push(node.start_byte()..iterable.start_byte());
                        holes.push(iterable.end_byte()..node.end_byte());
                        stack.push(iterable);
                    }
                    None => holes.push(node.byte_range()),
                }
            }
            _ => stack.extend(children),
        }
    }
    holes.sort_by_key(|hole| hole.start);
    let mut ranges = Vec::new();
    let mut at = from.max(body.start_byte());
    for hole in holes {
        if hole.end <= at {
            continue;
        }
        if hole.start > at {
            ranges.push(at..hole.start);
        }
        at = hole.end;
    }
    if at < body.end_byte() {
        ranges.push(at..body.end_byte());
    }
    ranges
}

/// Byte ranges of the string entries naming `old_name` in a module's
/// `__all__`: assigned, extended with `+=`, or passed to its list methods.
fn py_all_entries(tree: &tree_sitter::Tree, text: &str, old_name: &str) -> Vec<Range<usize>> {
    let is_all = |node: tree_sitter::Node<'_>| {
        node.kind() == "identifier" && node_text(node, text) == "__all__"
    };
    let mut found = Vec::new();
    walk_nodes(tree, |node| {
        let value = match node.kind() {
            "assignment" | "augmented_assignment" => node
                .child_by_field_name("left")
                .filter(|left| is_all(*left))
                .and_then(|_| node.child_by_field_name("right")),
            "call" => node
                .child_by_field_name("function")
                .filter(|function| {
                    function.kind() == "attribute"
                        && function.child_by_field_name("object").is_some_and(is_all)
                        && function
                            .child_by_field_name("attribute")
                            .is_some_and(|name| {
                                matches!(
                                    node_text(name, text),
                                    "append" | "extend" | "insert" | "remove"
                                )
                            })
                })
                .and_then(|_| node.child_by_field_name("arguments")),
            _ => None,
        };
        match value {
            Some(value)
                if py_enclosing_fn_body(node).is_none()
                    && py_enclosing_class_body(node).is_none() =>
            {
                let mut stack = vec![value];
                while let Some(part) = stack.pop() {
                    if part.kind() == "string" {
                        let pieces: Vec<_> = (0..part.named_child_count())
                            .filter_map(|i| part.named_child(i as u32))
                            .collect();
                        let plain = pieces.iter().all(|piece| {
                            piece.kind() != "string_start"
                                || node_text(*piece, text)
                                    .trim_start_matches(['u', 'U', 'r', 'R'])
                                    .starts_with(['"', '\''])
                        });
                        let contents: Vec<_> = pieces
                            .iter()
                            .filter(|piece| !matches!(piece.kind(), "string_start" | "string_end"))
                            .collect();
                        if plain
                            && let [content] = contents.as_slice()
                            && content.kind() == "string_content"
                            && node_text(**content, text) == old_name
                        {
                            found.push(content.byte_range());
                        }
                    } else {
                        stack.extend(
                            (0..part.named_child_count())
                                .filter_map(|i| part.named_child(i as u32)),
                        );
                    }
                }
                false
            }
            _ => !node.kind().contains("comment"),
        }
    });
    found
}

const GO_BUILTIN_TYPES: &[&str] = &[
    "bool",
    "byte",
    "complex64",
    "complex128",
    "error",
    "float32",
    "float64",
    "int",
    "int8",
    "int16",
    "int32",
    "int64",
    "rune",
    "string",
    "uint",
    "uint8",
    "uint16",
    "uint32",
    "uint64",
    "uintptr",
];

/// Identifies a Go package in the workspace by `(directory, package_name)` so
/// `package server` and `package server_test` in the same directory stay distinct.
type GoPkg = (String, String);

/// Resolved type of a Go expression, field, return value, or embedded type.
#[derive(Clone, Debug, PartialEq, Eq)]
enum GoTypeRef {
    Workspace(GoPkg, String),
    External,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GoMethodTarget {
    /// Provably dispatches to the renamed method on `(facts.pkg, facts.receiver)`.
    Target,
    /// Provably belongs to a different type or is shadowed by the type's own member.
    Other,
    /// Cannot prove safely (ambiguous/external embed shadowing or unknown type).
    Ambiguous,
}

/// What a Go method rename knows about the workspace's types.
#[derive(Default)]
struct GoMethodFacts {
    /// Package `(dir, pkg_name)` and receiver type name of the renamed method.
    pkg: GoPkg,
    receiver: String,
    /// Package-level types by `(pkg, type_name)`.
    declared: BTreeSet<(GoPkg, String)>,
    /// Type aliases (`type Alias = Target`) by `(pkg, alias_name)`.
    aliases: BTreeMap<(GoPkg, String), GoTypeRef>,
    /// Types that directly declare a method or struct field named `old_name`.
    own_members: BTreeSet<(GoPkg, String)>,
    /// Struct fields (including implicit embedded field names) by `(pkg, type_name)`.
    fields: BTreeMap<(GoPkg, String), BTreeMap<String, GoTypeRef>>,
    /// Anonymous embedded field types for each struct type by `(pkg, type_name)`.
    embeds: BTreeMap<(GoPkg, String), Vec<GoTypeRef>>,
    /// Top-level workspace function return types by `(pkg, fn_name)`.
    func_returns: BTreeMap<(GoPkg, String), Vec<GoTypeRef>>,
    /// Method return types by `(pkg, receiver_type, method_name)`.
    method_returns: BTreeMap<(GoPkg, String, String), Vec<GoTypeRef>>,
    /// Package-level variables by `(pkg, var_name)` with their resolved type.
    vars: BTreeMap<(GoPkg, String), GoTypeRef>,
    /// Module import path (e.g. `"example.com/app/server"`) -> workspace package `(dir, pkg)`.
    pkg_by_import: BTreeMap<String, GoPkg>,
    /// Workspace directory -> non-`_test` package name for suffix fallback when no `go.mod`.
    dir_default_pkg: BTreeMap<String, String>,
}

fn go_dir(file: &str) -> String {
    file.replace('\\', "/")
        .rsplit_once('/')
        .map_or_else(String::new, |(dir, _)| dir.to_owned())
}

fn go_file_pkg(file: &str, text: &str) -> GoPkg {
    (go_dir(file), go_package_name(text).unwrap_or_default())
}

/// The name of the type a Go method's receiver names, `T` in `func (t *T[K])`.
fn go_receiver_type(method: tree_sitter::Node<'_>, text: &str) -> Option<String> {
    let list = method.child_by_field_name("receiver")?;
    let param = (0..list.named_child_count())
        .filter_map(|i| list.named_child(i as u32))
        .find(|param| param.kind() == "parameter_declaration")?;
    let mut ty = param.child_by_field_name("type")?;
    loop {
        match ty.kind() {
            "pointer_type" | "parenthesized_type" => ty = ty.named_child(0)?,
            "generic_type" => ty = ty.child_by_field_name("type")?,
            "type_identifier" => return Some(node_text(ty, text).to_owned()),
            _ => return None,
        }
    }
}

/// The implicit field name Go assigns to an embedded field (`Server` in
/// `*server.Server`, `Server[T]`, or `*Server`).
fn go_embedded_field_name<'a>(mut ty: tree_sitter::Node<'_>, text: &'a str) -> Option<&'a str> {
    loop {
        match ty.kind() {
            "pointer_type" | "parenthesized_type" => ty = ty.named_child(0)?,
            "generic_type" => ty = ty.child_by_field_name("type")?,
            "type_identifier" => return Some(node_text(ty, text)),
            "qualified_type" => return ty.child_by_field_name("name").map(|n| node_text(n, text)),
            _ => return None,
        }
    }
}

fn ts_named_children(node: tree_sitter::Node<'_>) -> Vec<tree_sitter::Node<'_>> {
    (0..node.named_child_count())
        .filter_map(|i| node.named_child(i as u32))
        .collect()
}

/// Maps local imported package identifiers in a Go file to `Some(GoPkg)` when
/// the import targets a workspace package, or `None` when it is external.
fn go_collect_file_imports(
    tree: &tree_sitter::Tree,
    text: &str,
    facts: &GoMethodFacts,
) -> BTreeMap<String, Option<GoPkg>> {
    let mut imports = BTreeMap::new();
    walk_nodes(tree, |node| {
        if node.kind() == "import_spec"
            && let Some(path_node) = node.child_by_field_name("path")
        {
            let spec = strip_string_quotes(node_text(path_node, text));
            let resolved = facts.pkg_by_import.get(spec).cloned().or_else(|| {
                facts
                    .dir_default_pkg
                    .iter()
                    .find(|(dir, _)| {
                        !dir.is_empty()
                            && (spec == dir.as_str()
                                || spec
                                    .strip_suffix(dir.as_str())
                                    .is_some_and(|prefix| prefix.ends_with('/')))
                    })
                    .map(|(dir, pkg)| (dir.clone(), pkg.clone()))
            });
            let alias = node.child_by_field_name("name").map(|n| node_text(n, text));
            match alias {
                Some("_" | ".") => {}
                Some(name) if !name.is_empty() => {
                    imports.insert(name.to_owned(), resolved);
                }
                _ => {
                    if let Some(pkg) = resolved {
                        let local = if !pkg.1.is_empty() {
                            pkg.1.clone()
                        } else {
                            spec.rsplit('/').next().unwrap_or(spec).to_owned()
                        };
                        imports.insert(local, Some(pkg));
                    } else {
                        let mut parts = spec.rsplit('/');
                        let last = parts.next().unwrap_or("");
                        let last = if last.starts_with('v')
                            && last[1..].chars().all(|c| c.is_ascii_digit())
                        {
                            parts.next().unwrap_or(last)
                        } else {
                            last
                        };
                        let base = last.split('.').next().unwrap_or(last);
                        if !base.is_empty() {
                            imports.insert(base.to_owned(), None);
                            let trimmed = base.trim_start_matches("go-").trim_end_matches("-go");
                            if !trimmed.is_empty() && trimmed != base {
                                imports.insert(trimmed.to_owned(), None);
                            }
                        }
                    }
                }
            }
        }
        !matches!(node.kind(), "function_declaration" | "method_declaration")
    });
    imports
}

fn go_resolve_type_node(
    ty: tree_sitter::Node<'_>,
    text: &str,
    pkg: &GoPkg,
    imports: &BTreeMap<String, Option<GoPkg>>,
    declared: &BTreeSet<(GoPkg, String)>,
) -> GoTypeRef {
    match ty.kind() {
        "type_identifier" => {
            let name = node_text(ty, text);
            if GO_BUILTIN_TYPES.contains(&name) {
                GoTypeRef::External
            } else if declared.contains(&(pkg.clone(), name.to_owned())) {
                GoTypeRef::Workspace(pkg.clone(), name.to_owned())
            } else {
                GoTypeRef::Unknown
            }
        }
        "pointer_type" | "parenthesized_type" => {
            ty.named_child(0).map_or(GoTypeRef::Unknown, |inner| {
                go_resolve_type_node(inner, text, pkg, imports, declared)
            })
        }
        "generic_type" => ty
            .child_by_field_name("type")
            .map_or(GoTypeRef::Unknown, |inner| {
                go_resolve_type_node(inner, text, pkg, imports, declared)
            }),
        "qualified_type" => {
            let package = ty
                .child_by_field_name("package")
                .map_or("", |p| node_text(p, text));
            let name = ty
                .child_by_field_name("name")
                .map_or("", |n| node_text(n, text));
            match imports.get(package) {
                Some(Some(target_pkg)) => {
                    if declared.contains(&(target_pkg.clone(), name.to_owned())) {
                        GoTypeRef::Workspace(target_pkg.clone(), name.to_owned())
                    } else {
                        GoTypeRef::Unknown
                    }
                }
                Some(None) => GoTypeRef::External,
                None => GoTypeRef::Unknown,
            }
        }
        "slice_type" | "array_type" | "map_type" | "channel_type" | "function_type" => {
            GoTypeRef::External
        }
        "struct_type" => {
            // Anonymous inline structs without embeds have no promoted methods.
            let has_embed = ts_named_children(ty)
                .into_iter()
                .filter(|list| list.kind() == "field_declaration_list")
                .flat_map(ts_named_children)
                .any(|f| {
                    f.kind() == "field_declaration" && f.child_by_field_name("name").is_none()
                });
            if has_embed {
                GoTypeRef::Unknown
            } else {
                GoTypeRef::External
            }
        }
        _ => GoTypeRef::Unknown,
    }
}

fn go_extract_result_types(
    result: tree_sitter::Node<'_>,
    text: &str,
    pkg: &GoPkg,
    imports: &BTreeMap<String, Option<GoPkg>>,
    declared: &BTreeSet<(GoPkg, String)>,
) -> Vec<GoTypeRef> {
    if result.kind() == "parameter_list" {
        let mut out = Vec::new();
        for param in ts_named_children(result) {
            if param.kind() != "parameter_declaration" {
                out.push(GoTypeRef::Unknown);
                continue;
            }
            let ty = param
                .child_by_field_name("type")
                .map_or(GoTypeRef::Unknown, |t| {
                    go_resolve_type_node(t, text, pkg, imports, declared)
                });
            let mut cursor = param.walk();
            let count = param
                .children_by_field_name("name", &mut cursor)
                .count()
                .max(1);
            for _ in 0..count {
                out.push(ty.clone());
            }
        }
        out
    } else {
        vec![go_resolve_type_node(result, text, pkg, imports, declared)]
    }
}

impl GoMethodFacts {
    fn resolve_alias(&self, pkg: GoPkg, name: String) -> GoTypeRef {
        let mut cur = GoTypeRef::Workspace(pkg, name);
        let mut seen = BTreeSet::new();
        for _ in 0..8 {
            let GoTypeRef::Workspace(ref p, ref n) = cur else {
                return cur;
            };
            let key = (p.clone(), n.clone());
            if !seen.insert(key.clone()) {
                return GoTypeRef::Unknown;
            }
            let Some(next) = self.aliases.get(&key) else {
                return cur;
            };
            cur = next.clone();
        }
        GoTypeRef::Unknown
    }

    /// Resolves whether a selector `.old_name` on a value of workspace type
    /// `(pkg, name)` dispatches to `(self.pkg, self.receiver)::old_name`
    /// directly or through Go struct embedding promotion.
    fn resolve_method_target(&self, pkg: &GoPkg, name: &str) -> GoMethodTarget {
        let (cur_pkg, cur_name) = match self.resolve_alias(pkg.clone(), name.to_owned()) {
            GoTypeRef::Workspace(p, n) => (p, n),
            GoTypeRef::External => return GoMethodTarget::Other,
            GoTypeRef::Unknown => return GoMethodTarget::Ambiguous,
        };
        if cur_pkg == self.pkg && cur_name == self.receiver {
            return GoMethodTarget::Target;
        }
        let root_key = (cur_pkg, cur_name);
        if self.own_members.contains(&root_key) {
            return GoMethodTarget::Other;
        }
        if !self.declared.contains(&root_key) {
            return GoMethodTarget::Ambiguous;
        }
        // BFS by embedding depth, following Go's shallowest-depth selector rules.
        let mut frontier = vec![root_key.clone()];
        let mut visited = BTreeSet::from([root_key]);
        let mut saw_shallower_external = false;
        while !frontier.is_empty() {
            let mut next_frontier = Vec::new();
            let mut hit_target = false;
            let mut hit_other_member = false;
            let mut hit_unknown = false;
            let mut saw_external_here = false;
            for ty_key in frontier {
                let Some(embeds) = self.embeds.get(&ty_key) else {
                    continue;
                };
                for emb in embeds {
                    let resolved = match emb {
                        GoTypeRef::Workspace(ep, en) => self.resolve_alias(ep.clone(), en.clone()),
                        other => other.clone(),
                    };
                    match resolved {
                        GoTypeRef::Workspace(ep, en) => {
                            if ep == self.pkg && en == self.receiver {
                                hit_target = true;
                            } else {
                                let key = (ep, en);
                                if self.own_members.contains(&key) {
                                    hit_other_member = true;
                                } else if !self.declared.contains(&key) {
                                    hit_unknown = true;
                                } else if visited.insert(key.clone()) {
                                    next_frontier.push(key);
                                }
                            }
                        }
                        GoTypeRef::External => saw_external_here = true,
                        GoTypeRef::Unknown => hit_unknown = true,
                    }
                }
            }
            if hit_target {
                if hit_other_member || hit_unknown || saw_shallower_external {
                    return GoMethodTarget::Ambiguous;
                }
                return GoMethodTarget::Target;
            }
            if hit_other_member {
                return GoMethodTarget::Other;
            }
            if hit_unknown {
                return GoMethodTarget::Ambiguous;
            }
            if saw_external_here {
                saw_shallower_external = true;
            }
            frontier = next_frontier;
        }
        GoMethodTarget::Other
    }

    /// Resolves a field (direct or promoted through struct embedding) on a
    /// workspace type `(pkg, name)` to its type.
    fn resolve_field_type(&self, pkg: &GoPkg, name: &str, field: &str) -> GoTypeRef {
        let (cur_pkg, cur_name) = match self.resolve_alias(pkg.clone(), name.to_owned()) {
            GoTypeRef::Workspace(p, n) => (p, n),
            GoTypeRef::External => return GoTypeRef::External,
            GoTypeRef::Unknown => return GoTypeRef::Unknown,
        };
        let root_key = (cur_pkg, cur_name);
        if let Some(ty) = self.fields.get(&root_key).and_then(|m| m.get(field)) {
            return ty.clone();
        }
        let mut frontier = vec![root_key.clone()];
        let mut visited = BTreeSet::from([root_key]);
        let mut saw_shallower_external = false;
        while !frontier.is_empty() {
            let mut next_frontier = Vec::new();
            let mut found: Vec<GoTypeRef> = Vec::new();
            let mut saw_external_here = false;
            let mut saw_unknown = false;
            for ty_key in frontier {
                let Some(embeds) = self.embeds.get(&ty_key) else {
                    continue;
                };
                for emb in embeds {
                    let resolved = match emb {
                        GoTypeRef::Workspace(ep, en) => self.resolve_alias(ep.clone(), en.clone()),
                        other => other.clone(),
                    };
                    match resolved {
                        GoTypeRef::Workspace(ep, en) => {
                            let key = (ep, en);
                            if let Some(ty) = self.fields.get(&key).and_then(|m| m.get(field)) {
                                found.push(ty.clone());
                            } else if visited.insert(key.clone()) {
                                next_frontier.push(key);
                            }
                        }
                        GoTypeRef::External => saw_external_here = true,
                        GoTypeRef::Unknown => saw_unknown = true,
                    }
                }
            }
            if !found.is_empty() {
                if found.len() == 1 && !saw_shallower_external && !saw_unknown {
                    return found.into_iter().next().unwrap_or(GoTypeRef::Unknown);
                }
                return GoTypeRef::Unknown;
            }
            if saw_unknown {
                return GoTypeRef::Unknown;
            }
            if saw_external_here {
                saw_shallower_external = true;
            }
            frontier = next_frontier;
        }
        GoTypeRef::Unknown
    }
}

/// Reads every Go file for what renaming the method `old_name` defined at
/// `def` must check: its receiver type, struct fields/embeds, function/method
/// returns, and package variables. Fails when an interface declares `old_name`
/// or when the receiver already declares a member named `new_name`.
fn go_method_facts(
    workspace: &Workspace,
    index: &Index,
    def: &justless_graph::index::Definition,
    old_name: &str,
    new_name: &str,
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
) -> Result<GoMethodFacts> {
    let mut facts = GoMethodFacts::default();
    let mut receivers = Vec::new();
    let mut go_files: Vec<(String, String, GoPkg)> = Vec::new();

    // Pass 1: collect package directory/import-path mappings, declared types, and target receiver.
    for file in index.files.keys() {
        let Some(grammar) = index.grammar(file).or_else(|| Grammar::for_file(file)) else {
            continue;
        };
        if grammar.family() != Grammar::Go {
            continue;
        }
        let Ok(snap) = Snapshot::open(workspace, file) else {
            continue;
        };
        let text = snap.text.as_str();
        let pkg = go_file_pkg(file, text);
        if !pkg.1.is_empty() && !pkg.1.ends_with("_test") {
            facts
                .dir_default_pkg
                .entry(pkg.0.clone())
                .or_insert_with(|| pkg.1.clone());
            if let Some(import_path) = go_module_import_path(workspace, file) {
                facts
                    .pkg_by_import
                    .entry(import_path)
                    .or_insert_with(|| pkg.clone());
            }
        }
        let Some((_, _, tree)) = parse_polyglot_for_rename(parser_slot, cached_lang, grammar, text)
        else {
            continue;
        };
        let top = |node: tree_sitter::Node<'_>| {
            std::iter::successors(node.parent(), tree_sitter::Node::parent)
                .find(|anc| {
                    !matches!(
                        anc.kind(),
                        "type_declaration" | "var_declaration" | "var_spec_list"
                    )
                })
                .is_some_and(|anc| anc.kind() == "source_file")
        };
        walk_nodes(&tree, |node| {
            match node.kind() {
                "method_declaration"
                    if *file == def.location.file
                        && node
                            .child_by_field_name("name")
                            .is_some_and(|name| node_text(name, text) == old_name)
                        && (node.start_position().row + 1..=node.end_position().row + 1)
                            .contains(&def.location.start) =>
                {
                    receivers.extend(go_receiver_type(node, text));
                }
                "type_spec" | "type_alias" if top(node) => {
                    if let Some(name) = node.child_by_field_name("name") {
                        facts
                            .declared
                            .insert((pkg.clone(), node_text(name, text).to_owned()));
                    }
                }
                _ => {}
            }
            !node.kind().contains("comment")
        });
        go_files.push((file.clone(), snap.text, pkg));
    }

    let [receiver] = receivers.as_slice() else {
        bail!(
            "could not tell the receiver type of method `{old_name}` at {}",
            def.location
        );
    };
    let def_pkg = go_files
        .iter()
        .find(|(f, _, _)| f == &def.location.file)
        .map(|(_, _, p)| p.clone())
        .unwrap_or_else(|| (go_dir(&def.location.file), String::new()));
    facts.pkg = def_pkg;
    facts.receiver = receiver.clone();

    // Pass 2: resolve struct fields/embeds, type aliases, methods, returns, and package vars.
    for (file, text_owned, pkg) in &go_files {
        let text = text_owned.as_str();
        let Some((_, _, tree)) =
            parse_polyglot_for_rename(parser_slot, cached_lang, Grammar::Go, text)
        else {
            continue;
        };
        let imports = go_collect_file_imports(&tree, text, &facts);
        let top = |node: tree_sitter::Node<'_>| {
            std::iter::successors(node.parent(), tree_sitter::Node::parent)
                .find(|anc| {
                    !matches!(
                        anc.kind(),
                        "type_declaration" | "var_declaration" | "var_spec_list"
                    )
                })
                .is_some_and(|anc| anc.kind() == "source_file")
        };
        let mut interface_err: Option<usize> = None;
        let mut collision_err: Option<String> = None;
        walk_nodes(&tree, |node| {
            if interface_err.is_some() || collision_err.is_some() {
                return false;
            }
            match node.kind() {
                "method_declaration" => {
                    if let Some(recv) = go_receiver_type(node, text)
                        && let Some(mname_node) = node.child_by_field_name("name")
                    {
                        let mname = node_text(mname_node, text);
                        if mname == old_name {
                            facts.own_members.insert((pkg.clone(), recv.clone()));
                        }
                        if *pkg == facts.pkg && recv == facts.receiver && mname == new_name {
                            let line = mname_node.start_position().row + 1;
                            collision_err = Some(format!(
                                "name collision: `{}.{new_name}` is already defined at {file}:{line}",
                                facts.receiver
                            ));
                            return false;
                        }
                        if let Some(res) = node.child_by_field_name("result") {
                            let rets =
                                go_extract_result_types(res, text, pkg, &imports, &facts.declared);
                            facts
                                .method_returns
                                .insert((pkg.clone(), recv, mname.to_owned()), rets);
                        }
                    }
                }
                "function_declaration" => {
                    if let Some(fname) = node.child_by_field_name("name")
                        && let Some(res) = node.child_by_field_name("result")
                    {
                        let rets =
                            go_extract_result_types(res, text, pkg, &imports, &facts.declared);
                        facts
                            .func_returns
                            .insert((pkg.clone(), node_text(fname, text).to_owned()), rets);
                    }
                }
                "type_alias" if top(node) => {
                    if let Some(name) = node.child_by_field_name("name")
                        && let Some(ty) = node.child_by_field_name("type")
                    {
                        let target = go_resolve_type_node(ty, text, pkg, &imports, &facts.declared);
                        facts
                            .aliases
                            .insert((pkg.clone(), node_text(name, text).to_owned()), target);
                    }
                }
                "type_spec" if top(node) => {
                    if let Some(name_node) = node.child_by_field_name("name")
                        && let Some(ty) = node.child_by_field_name("type")
                        && ty.kind() == "struct_type"
                    {
                        let type_name = node_text(name_node, text).to_owned();
                        let key = (pkg.clone(), type_name.clone());
                        for list in ts_named_children(ty)
                            .into_iter()
                            .filter(|c| c.kind() == "field_declaration_list")
                        {
                            for field in ts_named_children(list)
                                .into_iter()
                                .filter(|c| c.kind() == "field_declaration")
                            {
                                let field_ty = field.child_by_field_name("type").map_or(
                                    GoTypeRef::Unknown,
                                    |t| {
                                        go_resolve_type_node(
                                            t,
                                            text,
                                            pkg,
                                            &imports,
                                            &facts.declared,
                                        )
                                    },
                                );
                                let mut fc = field.walk();
                                let fnames: Vec<_> =
                                    field.children_by_field_name("name", &mut fc).collect();
                                if fnames.is_empty() {
                                    // Embedded (anonymous) struct field.
                                    facts
                                        .embeds
                                        .entry(key.clone())
                                        .or_default()
                                        .push(field_ty.clone());
                                    if let Some(fty_node) = field.child_by_field_name("type")
                                        && let Some(emb_name) =
                                            go_embedded_field_name(fty_node, text)
                                    {
                                        facts
                                            .fields
                                            .entry(key.clone())
                                            .or_default()
                                            .insert(emb_name.to_owned(), field_ty);
                                        if emb_name == old_name {
                                            facts.own_members.insert(key.clone());
                                        }
                                        if *pkg == facts.pkg
                                            && type_name == facts.receiver
                                            && emb_name == new_name
                                        {
                                            let line = field.start_position().row + 1;
                                            collision_err = Some(format!(
                                                "name collision: struct `{}` already has embedded field `{new_name}` at {file}:{line}",
                                                facts.receiver
                                            ));
                                            return false;
                                        }
                                    }
                                } else {
                                    for fname_node in fnames {
                                        let fname = node_text(fname_node, text);
                                        facts
                                            .fields
                                            .entry(key.clone())
                                            .or_default()
                                            .insert(fname.to_owned(), field_ty.clone());
                                        if fname == old_name {
                                            facts.own_members.insert(key.clone());
                                        }
                                        if *pkg == facts.pkg
                                            && type_name == facts.receiver
                                            && fname == new_name
                                        {
                                            let line = fname_node.start_position().row + 1;
                                            collision_err = Some(format!(
                                                "name collision: struct `{}` already has field `{new_name}` at {file}:{line}",
                                                facts.receiver
                                            ));
                                            return false;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                "method_elem"
                    if interface_err.is_none()
                        && node
                            .child_by_field_name("name")
                            .is_some_and(|name| node_text(name, text) == old_name) =>
                {
                    interface_err = Some(node.start_position().row + 1);
                }
                "var_spec" if top(node) => {
                    let mut cursor = node.walk();
                    let names: Vec<_> = node.children_by_field_name("name", &mut cursor).collect();
                    let values = node.child_by_field_name("value");
                    for (at, name) in names.iter().enumerate() {
                        let ty = match node.child_by_field_name("type") {
                            Some(ty) => {
                                go_resolve_type_node(ty, text, pkg, &imports, &facts.declared)
                            }
                            None => values
                                .filter(|values| values.named_child_count() == names.len())
                                .and_then(|values| values.named_child(at as u32))
                                .map_or(GoTypeRef::Unknown, |value| {
                                    let value = if value.kind() == "unary_expression" {
                                        value.child_by_field_name("operand").unwrap_or(value)
                                    } else {
                                        value
                                    };
                                    if value.kind() == "composite_literal" {
                                        value.child_by_field_name("type").map_or(
                                            GoTypeRef::Unknown,
                                            |ty| {
                                                go_resolve_type_node(
                                                    ty,
                                                    text,
                                                    pkg,
                                                    &imports,
                                                    &facts.declared,
                                                )
                                            },
                                        )
                                    } else {
                                        GoTypeRef::Unknown
                                    }
                                }),
                        };
                        facts
                            .vars
                            .insert((pkg.clone(), node_text(*name, text).to_owned()), ty);
                    }
                }
                _ => {}
            }
            !node.kind().contains("comment")
        });
        if let Some(line) = interface_err {
            bail!(
                "an interface in {file}:{line} declares `{old_name}`: renaming one type's method could stop it satisfying that interface; rename the interface method and its implementations together by hand"
            );
        }
        if let Some(err) = collision_err {
            bail!("{err}");
        }
    }

    Ok(facts)
}

/// What a Go operand is, for a call of the renamed method on it.
enum GoOperand {
    /// A value or type of a workspace type, by package `(dir, pkg_name)` and type name.
    Type(GoPkg, String),
    /// A value of a type outside the workspace, or one that has no methods.
    External,
    /// An imported package.
    Package,
    Unknown,
}

impl From<GoTypeRef> for GoOperand {
    fn from(ty: GoTypeRef) -> Self {
        match ty {
            GoTypeRef::Workspace(pkg, name) => Self::Type(pkg, name),
            GoTypeRef::External => Self::External,
            GoTypeRef::Unknown => Self::Unknown,
        }
    }
}

/// Resolves Go operands in one file to the types they hold.
struct GoOperands<'a> {
    text: &'a str,
    pkg: GoPkg,
    facts: &'a GoMethodFacts,
    namespaces: &'a BTreeSet<String>,
    imports: BTreeMap<String, Option<GoPkg>>,
    packages: BTreeSet<String>,
    root: tree_sitter::Node<'a>,
}

impl GoOperands<'_> {
    fn of_type(&self, ty: tree_sitter::Node<'_>) -> GoOperand {
        match ty.kind() {
            "type_identifier" => {
                let name = node_text(ty, self.text);
                if GO_BUILTIN_TYPES.contains(&name) {
                    GoOperand::External
                } else {
                    GoOperand::Type(self.pkg.clone(), name.to_owned())
                }
            }
            "pointer_type" | "parenthesized_type" => ty
                .named_child(0)
                .map_or(GoOperand::Unknown, |inner| self.of_type(inner)),
            "generic_type" => ty
                .child_by_field_name("type")
                .map_or(GoOperand::Unknown, |inner| self.of_type(inner)),
            "qualified_type" => {
                let package = ty
                    .child_by_field_name("package")
                    .map_or("", |package| node_text(package, self.text));
                let name = ty
                    .child_by_field_name("name")
                    .map_or("", |name| node_text(name, self.text));
                match self.imports.get(package) {
                    Some(Some(target_pkg)) => GoOperand::Type(target_pkg.clone(), name.to_owned()),
                    Some(None) => GoOperand::External,
                    None if self.namespaces.contains(package) => {
                        GoOperand::Type(self.facts.pkg.clone(), name.to_owned())
                    }
                    None => GoOperand::Unknown,
                }
            }
            "slice_type" | "array_type" | "map_type" | "channel_type" | "function_type" => {
                GoOperand::External
            }
            _ => GoOperand::Unknown,
        }
    }

    /// Resolves the return types of a workspace function or method call.
    fn call_returns(&self, call: tree_sitter::Node<'_>, depth: usize) -> Option<&[GoTypeRef]> {
        if depth > 8 {
            return None;
        }
        let func = call.child_by_field_name("function")?;
        match func.kind() {
            "identifier" => {
                if self.binding(func, depth + 1).is_some() {
                    return None;
                }
                let name = node_text(func, self.text);
                self.facts
                    .func_returns
                    .get(&(self.pkg.clone(), name.to_owned()))
                    .map(Vec::as_slice)
            }
            "selector_expression" => {
                let operand = func.child_by_field_name("operand")?;
                let field = func.child_by_field_name("field")?;
                let field_name = node_text(field, self.text);
                if operand.kind() == "identifier" && self.binding(operand, depth + 1).is_none() {
                    let op_name = node_text(operand, self.text);
                    if let Some(Some(target_pkg)) = self.imports.get(op_name) {
                        return self
                            .facts
                            .func_returns
                            .get(&(target_pkg.clone(), field_name.to_owned()))
                            .map(Vec::as_slice);
                    }
                }
                if let GoOperand::Type(recv_pkg, recv_name) = self.of_expr(operand, depth + 1) {
                    return self
                        .facts
                        .method_returns
                        .get(&(recv_pkg, recv_name, field_name.to_owned()))
                        .map(Vec::as_slice);
                }
                None
            }
            _ => None,
        }
    }

    fn of_expr(&self, expr: tree_sitter::Node<'_>, depth: usize) -> GoOperand {
        if depth > 8 {
            return GoOperand::Unknown;
        }
        match expr.kind() {
            "composite_literal" | "type_assertion_expression" => expr
                .child_by_field_name("type")
                .map_or(GoOperand::Unknown, |ty| self.of_type(ty)),
            "unary_expression" => {
                let operator = expr
                    .child_by_field_name("operator")
                    .map_or("", |operator| node_text(operator, self.text));
                match expr.child_by_field_name("operand") {
                    Some(operand) if matches!(operator, "&" | "*") => {
                        self.of_expr(operand, depth + 1)
                    }
                    _ => GoOperand::Unknown,
                }
            }
            "parenthesized_expression" => expr
                .named_child(0)
                .map_or(GoOperand::Unknown, |inner| self.of_expr(inner, depth + 1)),
            "identifier" => self.of_ident(expr, depth + 1),
            // The type argument of `new(T)`.
            "type_identifier" | "pointer_type" | "qualified_type" | "generic_type" => {
                self.of_type(expr)
            }
            "selector_expression" => {
                let Some(operand) = expr.child_by_field_name("operand") else {
                    return GoOperand::Unknown;
                };
                let Some(field) = expr.child_by_field_name("field") else {
                    return GoOperand::Unknown;
                };
                let field_name = node_text(field, self.text);
                if operand.kind() == "identifier" && self.binding(operand, depth + 1).is_none() {
                    let op_name = node_text(operand, self.text);
                    if let Some(pkg_opt) = self.imports.get(op_name) {
                        return match pkg_opt {
                            Some(target_pkg) => {
                                let key = (target_pkg.clone(), field_name.to_owned());
                                if self.facts.declared.contains(&key) {
                                    GoOperand::Type(target_pkg.clone(), field_name.to_owned())
                                } else if let Some(var_ty) = self.facts.vars.get(&key) {
                                    var_ty.clone().into()
                                } else {
                                    GoOperand::Unknown
                                }
                            }
                            None => GoOperand::External,
                        };
                    }
                }
                match self.of_expr(operand, depth + 1) {
                    GoOperand::Type(pkg, name) => self
                        .facts
                        .resolve_field_type(&pkg, &name, field_name)
                        .into(),
                    GoOperand::Package | GoOperand::External => GoOperand::External,
                    GoOperand::Unknown => GoOperand::Unknown,
                }
            }
            // `new(T)`, type conversions `T(x)` / `pkg.T(x)`, and workspace calls.
            "call_expression" => {
                let Some(function) = expr.child_by_field_name("function") else {
                    return GoOperand::Unknown;
                };
                let name = node_text(function, self.text);
                if function.kind() == "identifier" && name == "new" {
                    return expr
                        .child_by_field_name("arguments")
                        .and_then(|args| args.named_child(0))
                        .map_or(GoOperand::Unknown, |arg| self.of_expr(arg, depth + 1));
                }
                if function.kind() == "identifier"
                    && self.binding(function, depth + 1).is_none()
                    && self
                        .facts
                        .declared
                        .contains(&(self.pkg.clone(), name.to_owned()))
                {
                    return GoOperand::Type(self.pkg.clone(), name.to_owned());
                }
                if function.kind() == "selector_expression"
                    && let Some(op) = function.child_by_field_name("operand")
                    && let Some(field) = function.child_by_field_name("field")
                    && op.kind() == "identifier"
                    && self.binding(op, depth + 1).is_none()
                    && let Some(Some(target_pkg)) = self.imports.get(node_text(op, self.text))
                {
                    let fname = node_text(field, self.text);
                    if self
                        .facts
                        .declared
                        .contains(&(target_pkg.clone(), fname.to_owned()))
                    {
                        return GoOperand::Type(target_pkg.clone(), fname.to_owned());
                    }
                }
                if let Some(returns) = self.call_returns(expr, depth + 1)
                    && returns.len() == 1
                {
                    return returns[0].clone().into();
                }
                GoOperand::Unknown
            }
            _ => GoOperand::Unknown,
        }
    }

    /// What a declaration statement binds `name` to, if it binds it.
    fn declared_in(
        &self,
        stmt: tree_sitter::Node<'_>,
        name: &str,
        depth: usize,
    ) -> Option<GoOperand> {
        let named = ts_named_children;
        match stmt.kind() {
            "var_declaration" => {
                for spec in named(stmt) {
                    let specs = if spec.kind() == "var_spec_list" {
                        named(spec)
                    } else {
                        vec![spec]
                    };
                    for spec in specs.into_iter().filter(|spec| spec.kind() == "var_spec") {
                        let mut cursor = spec.walk();
                        let names: Vec<_> =
                            spec.children_by_field_name("name", &mut cursor).collect();
                        let Some(at) = names
                            .iter()
                            .position(|id| node_text(*id, self.text) == name)
                        else {
                            continue;
                        };
                        if let Some(ty) = spec.child_by_field_name("type") {
                            return Some(self.of_type(ty));
                        }
                        if let Some(values) = spec.child_by_field_name("value") {
                            let rhs = named(values);
                            if rhs.len() == names.len() {
                                return Some(self.of_expr(rhs[at], depth + 1));
                            }
                            if rhs.len() == 1
                                && rhs[0].kind() == "call_expression"
                                && let Some(returns) = self.call_returns(rhs[0], depth + 1)
                                && returns.len() == names.len()
                            {
                                return Some(returns[at].clone().into());
                            }
                        }
                        return Some(GoOperand::Unknown);
                    }
                }
                None
            }
            "short_var_declaration" => {
                let left = named(stmt.child_by_field_name("left")?);
                let at = left
                    .iter()
                    .position(|id| node_text(*id, self.text) == name)?;
                if let Some(right_node) = stmt.child_by_field_name("right") {
                    let right = named(right_node);
                    if right.len() == left.len() {
                        return Some(self.of_expr(right[at], depth + 1));
                    }
                    if right.len() == 1
                        && right[0].kind() == "call_expression"
                        && let Some(returns) = self.call_returns(right[0], depth + 1)
                        && returns.len() == left.len()
                    {
                        return Some(returns[at].clone().into());
                    }
                }
                Some(GoOperand::Unknown)
            }
            "const_declaration" | "type_declaration" | "range_clause" => {
                let text = node_text(stmt, self.text);
                contains_ident_word(text, name).then_some(GoOperand::Unknown)
            }
            _ => None,
        }
    }

    /// What the nearest declaration of the identifier `ident` binds it to.
    fn binding(&self, ident: tree_sitter::Node<'_>, depth: usize) -> Option<GoOperand> {
        if depth > 8 {
            return None;
        }
        let name = node_text(ident, self.text);
        let mut child = ident;
        let mut cur = ident.parent();
        while let Some(anc) = cur {
            match anc.kind() {
                "statement_list" => {
                    let mut prev = child.prev_named_sibling();
                    while let Some(stmt) = prev {
                        if let Some(found) = self.declared_in(stmt, name, depth + 1) {
                            return Some(found);
                        }
                        prev = stmt.prev_named_sibling();
                    }
                }
                "if_statement"
                | "expression_switch_statement"
                | "type_switch_statement"
                | "for_statement" => {
                    let inits = [
                        anc.child_by_field_name("initializer"),
                        (0..anc.named_child_count())
                            .filter_map(|i| anc.named_child(i as u32))
                            .find(|c| matches!(c.kind(), "for_clause" | "range_clause"))
                            .and_then(|c| {
                                if c.kind() == "range_clause" {
                                    Some(c)
                                } else {
                                    c.child_by_field_name("initializer")
                                }
                            }),
                        anc.child_by_field_name("alias"),
                    ];
                    for init in inits.into_iter().flatten() {
                        if init == child {
                            continue;
                        }
                        if init.kind() == "expression_list" {
                            if contains_ident_word(node_text(init, self.text), name) {
                                return Some(GoOperand::Unknown);
                            }
                        } else if let Some(found) = self.declared_in(init, name, depth + 1) {
                            return Some(found);
                        }
                    }
                }
                "function_declaration" | "method_declaration" | "func_literal" => {
                    for field in ["receiver", "parameters", "result"] {
                        let Some(list) = anc.child_by_field_name(field) else {
                            continue;
                        };
                        for param in
                            (0..list.named_child_count()).filter_map(|i| list.named_child(i as u32))
                        {
                            let mut cursor = param.walk();
                            let binds = param
                                .children_by_field_name("name", &mut cursor)
                                .any(|id| node_text(id, self.text) == name);
                            if binds {
                                return Some(match param.kind() {
                                    "parameter_declaration" => param
                                        .child_by_field_name("type")
                                        .map_or(GoOperand::Unknown, |ty| self.of_type(ty)),
                                    _ => GoOperand::External,
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
            child = anc;
            cur = anc.parent();
        }
        // Package-level declarations in this file, then elsewhere in the package.
        for i in 0..self.root.named_child_count() {
            if let Some(stmt) = self.root.named_child(i as u32)
                && matches!(stmt.kind(), "var_declaration" | "const_declaration")
                && let Some(found) = self.declared_in(stmt, name, depth + 1)
            {
                return Some(found);
            }
        }
        self.facts
            .vars
            .get(&(self.pkg.clone(), name.to_owned()))
            .cloned()
            .map(Into::into)
    }

    fn of_ident(&self, ident: tree_sitter::Node<'_>, depth: usize) -> GoOperand {
        if let Some(found) = self.binding(ident, depth + 1) {
            return found;
        }
        let name = node_text(ident, self.text);
        if self
            .facts
            .declared
            .contains(&(self.pkg.clone(), name.to_owned()))
        {
            GoOperand::Type(self.pkg.clone(), name.to_owned())
        } else if self.packages.contains(name)
            || self.imports.contains_key(name)
            || self.namespaces.contains(name)
        {
            GoOperand::Package
        } else {
            GoOperand::Unknown
        }
    }
}

/// Spans of a Go method rename in one file: the method declarations of the
/// receiver type, and calls and selectors on operands known to hold that type
/// (directly or via unambiguous Go struct embedding promotion). Other types'
/// methods, struct fields and literal keys keep their names, and an operand
/// whose type rename cannot prove fails the rename.
fn go_method_spans(
    tree: &tree_sitter::Tree,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
    facts: &GoMethodFacts,
    namespaces: &BTreeSet<String>,
) -> Result<Vec<(Range<usize>, Option<String>)>> {
    let root = tree.root_node();
    let imports = go_collect_file_imports(tree, text, facts);
    let packages: BTreeSet<String> = imports.keys().cloned().collect();
    let operands = GoOperands {
        text,
        pkg: go_file_pkg(ctx.file, text),
        facts,
        namespaces,
        imports,
        packages,
        root,
    };
    let mut spans = Vec::new();
    let mut error = None;
    walk_nodes(tree, |node| {
        if error.is_some() || node.kind().contains("comment") {
            return false;
        }
        if node.kind() != "field_identifier" || node_text(node, text) != ctx.old_name {
            return true;
        }
        let Some(parent) = node.parent() else {
            return true;
        };
        match parent.kind() {
            "method_declaration" if parent.child_by_field_name("name") == Some(node) => {
                if operands.pkg == facts.pkg
                    && go_receiver_type(parent, text).is_some_and(|ty| ty == facts.receiver)
                {
                    spans.push((node.byte_range(), None));
                }
            }
            "selector_expression" if parent.child_by_field_name("field") == Some(node) => {
                let operand = parent.child_by_field_name("operand");
                let held =
                    operand.map_or(GoOperand::Unknown, |operand| operands.of_expr(operand, 0));
                let sure = match held {
                    GoOperand::Type(pkg, name) => match facts.resolve_method_target(&pkg, &name) {
                        GoMethodTarget::Target => {
                            spans.push((node.byte_range(), None));
                            true
                        }
                        GoMethodTarget::Other => true,
                        GoMethodTarget::Ambiguous => false,
                    },
                    GoOperand::External | GoOperand::Package => true,
                    GoOperand::Unknown => false,
                };
                if !sure {
                    let line = syntax_check::line_column(text, node.start_byte()).0;
                    let operand = operand.map_or("", |operand| node_text(operand, text));
                    error = Some(anyhow::anyhow!(
                        "cannot tell whether `{operand}.{}` at {}:{line} calls the renamed method: the type of `{operand}` is unknown or embeds another type; give it an explicit type or rename that call by hand",
                        ctx.old_name,
                        ctx.file,
                    ));
                }
            }
            _ => {}
        }
        true
    });
    match error {
        Some(error) => Err(error),
        None => Ok(spans),
    }
}

// ---------------------------------------------------------------------------
// JS/TS receiver-checked class & interface member rename
// ---------------------------------------------------------------------------

/// What a JS/TS class or interface member rename knows about the workspace.
#[derive(Default)]
struct JsMemberFacts {
    def_file: String,
    owner: String,
    owner_range: Range<usize>,
    is_static: bool,
    /// Files defining or re-exporting `owner` (starting with `def_file`).
    owner_sources: BTreeSet<String>,
    /// Files in `owner_sources` that default-export `owner`.
    default_owner_sources: BTreeSet<String>,
    /// Workspace classes/interfaces by `(file, name)` so imported non-owner classes
    /// are distinguished from untyped imported values.
    declared_classes: BTreeSet<(String, String)>,
    /// Subtypes/implementors of `owner` (`(file, name)`): treated as unknown so
    /// inherited member accesses fail closed instead of silently going stale.
    subtypes: BTreeSet<(String, String)>,
    /// Workspace type aliases that may refer to `owner` (`(file, name)`).
    owner_aliases: BTreeSet<(String, String)>,
}

const JS_KNOWN_GLOBAL_VALUES: &[&str] = &[
    "console",
    "Math",
    "JSON",
    "Object",
    "Array",
    "String",
    "Number",
    "Boolean",
    "Symbol",
    "BigInt",
    "Promise",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "Date",
    "RegExp",
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "Reflect",
    "Proxy",
    "Intl",
    "URL",
    "URLSearchParams",
    "Buffer",
    "process",
    "window",
    "document",
    "navigator",
    "location",
    "history",
    "localStorage",
    "sessionStorage",
    "globalThis",
    "performance",
    "crypto",
    "Atomics",
    "WebAssembly",
    "jest",
    "vi",
    "expect",
    "assert",
    "describe",
    "it",
    "test",
];

const JS_KNOWN_BUILTIN_TYPES: &[&str] = &[
    "Array",
    "ReadonlyArray",
    "Map",
    "ReadonlyMap",
    "Set",
    "ReadonlySet",
    "WeakMap",
    "WeakSet",
    "Date",
    "RegExp",
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "Promise",
    "URL",
    "URLSearchParams",
    "Headers",
    "Request",
    "Response",
    "FormData",
    "Blob",
    "File",
    "AbortController",
    "AbortSignal",
    "Event",
    "CustomEvent",
    "EventTarget",
    "HTMLElement",
    "Element",
    "Node",
    "Document",
    "Window",
    "Buffer",
    "Uint8Array",
    "Int32Array",
    "Float64Array",
    "ArrayBuffer",
    "DataView",
    "TextEncoder",
    "TextDecoder",
    "Record",
    "String",
    "Number",
    "Boolean",
    "Symbol",
    "BigInt",
    "Function",
];

fn js_member_is_static(node: tree_sitter::Node<'_>) -> bool {
    (0..node.child_count()).any(|i| node.child(i as u32).is_some_and(|c| c.kind() == "static"))
}

fn js_param_is_property(param: tree_sitter::Node<'_>) -> bool {
    (0..param.child_count()).any(|i| {
        param
            .child(i as u32)
            .is_some_and(|c| matches!(c.kind(), "accessibility_modifier" | "readonly"))
    })
}

fn js_owner_decl_name<'a>(node: tree_sitter::Node<'_>, text: &'a str) -> Option<&'a str> {
    match node.kind() {
        "class_declaration"
        | "abstract_class_declaration"
        | "interface_declaration"
        | "type_alias_declaration" => node.child_by_field_name("name").map(|n| node_text(n, text)),
        "class" => node
            .child_by_field_name("name")
            .map(|n| node_text(n, text))
            .or_else(|| {
                let parent = node.parent()?;
                (parent.kind() == "variable_declarator"
                    && parent.child_by_field_name("value") == Some(node))
                .then(|| parent.child_by_field_name("name"))
                .flatten()
                .filter(|n| n.kind() == "identifier")
                .map(|n| node_text(n, text))
            }),
        _ => None,
    }
}

fn js_is_owner_decl(kind: &str) -> bool {
    matches!(
        kind,
        "class_declaration"
            | "abstract_class_declaration"
            | "class"
            | "interface_declaration"
            | "type_alias_declaration"
    )
}

fn js_type_decl_has_member(owner_node: tree_sitter::Node<'_>, text: &str, name: &str) -> bool {
    let body = match owner_node.kind() {
        "class_declaration" | "abstract_class_declaration" | "class" | "interface_declaration" => {
            owner_node.child_by_field_name("body")
        }
        "type_alias_declaration" => owner_node
            .child_by_field_name("value")
            .filter(|v| v.kind() == "object_type"),
        _ => None,
    };
    let Some(body) = body else {
        return false;
    };
    for member in ts_named_children(body) {
        if matches!(
            member.kind(),
            "method_definition"
                | "method_signature"
                | "abstract_method_signature"
                | "public_field_definition"
                | "field_definition"
                | "property_signature"
        ) && member
            .child_by_field_name("name")
            .is_some_and(|n| node_text(n, text) == name)
        {
            return true;
        }
        if member.kind() == "method_definition"
            && member
                .child_by_field_name("name")
                .is_some_and(|n| node_text(n, text) == "constructor")
            && let Some(params) = member.child_by_field_name("parameters")
        {
            for param in ts_named_children(params) {
                if matches!(param.kind(), "required_parameter" | "optional_parameter")
                    && js_param_is_property(param)
                    && param
                        .child_by_field_name("pattern")
                        .is_some_and(|p| node_text(p, text) == name)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Collects heritage type names (`extends` / `implements`) on a JS/TS class or interface.
fn js_heritage_type_names<'a>(owner_node: tree_sitter::Node<'_>, text: &'a str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for child in ts_named_children(owner_node) {
        if matches!(
            child.kind(),
            "class_heritage" | "extends_clause" | "implements_clause" | "extends_type_clause"
        ) {
            stack.push(child);
        }
    }
    while let Some(node) = stack.pop() {
        match node.kind() {
            "identifier" | "type_identifier" => out.push(node_text(node, text)),
            "member_expression" => {
                if let Some(prop) = node.child_by_field_name("property") {
                    out.push(node_text(prop, text));
                }
            }
            "nested_type_identifier" => {
                if let Some(name) = node.child_by_field_name("name") {
                    out.push(node_text(name, text));
                }
            }
            "generic_type" => {
                if let Some(name) = node.child_by_field_name("name") {
                    stack.push(name);
                }
            }
            "type_arguments" => {}
            _ => stack.extend(ts_named_children(node)),
        }
    }
    out
}

fn js_file_default_exports_name(tree: &tree_sitter::Tree, text: &str, name: &str) -> bool {
    let mut found = false;
    walk_nodes(tree, |node| {
        if found || node.kind().contains("comment") {
            return false;
        }
        if node.kind() == "export_statement" {
            let is_default = (0..node.child_count())
                .any(|i| node.child(i as u32).is_some_and(|c| c.kind() == "default"));
            if is_default {
                if let Some(decl) = node.child_by_field_name("declaration")
                    && js_owner_decl_name(decl, text) == Some(name)
                {
                    found = true;
                } else if let Some(val) = node.child_by_field_name("value")
                    && val.kind() == "identifier"
                    && node_text(val, text) == name
                {
                    found = true;
                }
            }
        }
        !found
    });
    found
}

/// Maps local bindings in a JS/TS file to whether they refer to `facts.owner`,
/// an owner-exporting namespace, another namespace, or another known imported type.
#[derive(Default)]
struct JsFileBindings {
    owner_locals: BTreeSet<String>,
    owner_namespaces: BTreeSet<String>,
    other_namespaces: BTreeSet<String>,
    other_type_locals: BTreeSet<String>,
    other_class_locals: BTreeSet<String>,
    ambiguous_type_locals: BTreeSet<String>,
}

fn js_collect_file_bindings(
    tree: &tree_sitter::Tree,
    text: &str,
    file: &str,
    facts: &JsMemberFacts,
    env: PolyglotImportEnv<'_>,
) -> JsFileBindings {
    let mut out = JsFileBindings::default();
    if file == facts.def_file {
        out.owner_locals.insert(facts.owner.clone());
    }
    let matches_owner_source = |raw_spec: &str| {
        facts
            .owner_sources
            .iter()
            .any(|src| import_spec_matches_def_file(file, Grammar::JavaScript, raw_spec, src, env))
    };
    let matches_default_owner_source = |raw_spec: &str| {
        facts
            .default_owner_sources
            .iter()
            .any(|src| import_spec_matches_def_file(file, Grammar::JavaScript, raw_spec, src, env))
    };
    let matches_subtype_or_alias = |raw_spec: &str, sym: &str| {
        facts
            .subtypes
            .iter()
            .chain(facts.owner_aliases.iter())
            .any(|(src, name)| {
                name == sym
                    && import_spec_matches_def_file(file, Grammar::JavaScript, raw_spec, src, env)
            })
    };
    let matches_other_class = |raw_spec: &str, sym: &str| {
        facts.declared_classes.iter().any(|(src, name)| {
            name == sym
                && !facts.subtypes.contains(&(src.clone(), name.clone()))
                && !(src == &facts.def_file && name == &facts.owner)
                && import_spec_matches_def_file(file, Grammar::JavaScript, raw_spec, src, env)
        })
    };
    walk_nodes(tree, |node| {
        if node.kind().contains("comment") {
            return false;
        }
        match node.kind() {
            "import_statement" => {
                let Some(src_node) = node.child_by_field_name("source") else {
                    return false;
                };
                let raw_spec = node_text(src_node, text);
                let from_owner = matches_owner_source(raw_spec);
                let from_default_owner = matches_default_owner_source(raw_spec);
                for clause in ts_named_children(node) {
                    if clause.kind() != "import_clause" {
                        continue;
                    }
                    for part in ts_named_children(clause) {
                        match part.kind() {
                            "identifier" => {
                                let local = node_text(part, text).to_owned();
                                if from_default_owner {
                                    out.owner_locals.insert(local);
                                } else {
                                    out.other_type_locals.insert(local);
                                }
                            }
                            "namespace_import" => {
                                if let Some(id) = ts_named_children(part)
                                    .into_iter()
                                    .find(|c| c.kind() == "identifier")
                                {
                                    let local = node_text(id, text).to_owned();
                                    if from_owner {
                                        out.owner_namespaces.insert(local);
                                    } else {
                                        out.other_namespaces.insert(local);
                                    }
                                }
                            }
                            "named_imports" => {
                                for spec in ts_named_children(part) {
                                    if spec.kind() != "import_specifier" {
                                        continue;
                                    }
                                    let Some(name_node) = spec.child_by_field_name("name") else {
                                        continue;
                                    };
                                    let imported = node_text(name_node, text);
                                    let local = spec
                                        .child_by_field_name("alias")
                                        .map_or(imported, |a| node_text(a, text))
                                        .to_owned();
                                    if from_owner && imported == facts.owner {
                                        out.owner_locals.insert(local);
                                    } else if matches_subtype_or_alias(raw_spec, imported) {
                                        out.ambiguous_type_locals.insert(local);
                                    } else {
                                        if matches_other_class(raw_spec, imported) {
                                            out.other_class_locals.insert(local.clone());
                                        }
                                        out.other_type_locals.insert(local);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                false
            }
            "variable_declarator" => {
                if let Some(val) = node.child_by_field_name("value")
                    && val.kind() == "call_expression"
                    && val
                        .child_by_field_name("function")
                        .is_some_and(|f| node_text(f, text) == "require")
                    && let Some(arg) = val
                        .child_by_field_name("arguments")
                        .and_then(|args| args.named_child(0))
                    && let Some(lhs) = node.child_by_field_name("name")
                {
                    let raw_spec = node_text(arg, text);
                    let from_owner = matches_owner_source(raw_spec);
                    if lhs.kind() == "identifier" {
                        let local = node_text(lhs, text).to_owned();
                        if from_owner {
                            out.owner_namespaces.insert(local);
                        } else {
                            out.other_namespaces.insert(local);
                        }
                    } else if lhs.kind() == "object_pattern" {
                        for item in ts_named_children(lhs) {
                            match item.kind() {
                                "shorthand_property_identifier_pattern" => {
                                    let name = node_text(item, text);
                                    if from_owner && name == facts.owner {
                                        out.owner_locals.insert(name.to_owned());
                                    } else if matches_subtype_or_alias(raw_spec, name) {
                                        out.ambiguous_type_locals.insert(name.to_owned());
                                    }
                                }
                                "pair_pattern" => {
                                    if let (Some(k), Some(v)) = (
                                        item.child_by_field_name("key"),
                                        item.child_by_field_name("value"),
                                    ) && v.kind() == "identifier"
                                    {
                                        let key = node_text(k, text);
                                        let local = node_text(v, text).to_owned();
                                        if from_owner && key == facts.owner {
                                            out.owner_locals.insert(local);
                                        } else if matches_subtype_or_alias(raw_spec, key) {
                                            out.ambiguous_type_locals.insert(local);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                true
            }
            _ => true,
        }
    });
    out
}

/// Collects workspace-wide facts for renaming a JS/TS class or interface member.
/// Fails closed if the member has no named class/interface owner or if an
/// inheritance/interface hierarchy shares the same member name.
fn js_member_facts(
    workspace: &Workspace,
    index: &Index,
    def: &justless_graph::index::Definition,
    old_name: &str,
    ts_config: Option<&JsTsConfig>,
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
) -> Result<JsMemberFacts> {
    let def_snap = Snapshot::open(workspace, &def.location.file)
        .with_context(|| format!("failed to open {} while planning rename", def.location.file))?;
    let def_grammar = index
        .grammar(&def.location.file)
        .or_else(|| Grammar::detect(&def.location.file, &def_snap.text))
        .with_context(|| format!("unsupported JS/TS grammar for {}", def.location.file))?;
    let (_, def_masked, def_tree) =
        parse_polyglot_for_rename(parser_slot, cached_lang, def_grammar, &def_snap.text)
            .with_context(|| format!("failed to parse AST in {}", def.location.file))?;
    let def_text = def_masked.as_deref().unwrap_or(&def_snap.text);

    // 1. Locate the exact member declaration and its enclosing named owner class/interface/type.
    let mut found_owner: Option<(String, Range<usize>, bool, Vec<String>)> = None;
    walk_nodes(&def_tree, |node| {
        if found_owner.is_some() || node.kind().contains("comment") {
            return false;
        }
        let is_member_node = match node.kind() {
            "method_definition"
            | "method_signature"
            | "abstract_method_signature"
            | "public_field_definition"
            | "field_definition"
            | "property_signature" => node
                .child_by_field_name("name")
                .is_some_and(|n| node_text(n, def_text) == old_name),
            "required_parameter" | "optional_parameter" if js_param_is_property(node) => node
                .child_by_field_name("pattern")
                .is_some_and(|p| node_text(p, def_text) == old_name),
            _ => false,
        };
        if !is_member_node {
            return true;
        }
        let start_line = node.start_position().row + 1;
        let end_line = node.end_position().row + 1;
        let line_matches = start_line == def.declaration
            || (start_line <= def.declaration && def.declaration <= end_line);
        if !line_matches {
            return true;
        }
        // Walk up to the nearest enclosing class/interface/type/object container.
        let mut cur = node.parent();
        while let Some(anc) = cur {
            if anc.kind() == "object" {
                return false;
            }
            if js_is_owner_decl(anc.kind()) {
                if let Some(owner_name) = js_owner_decl_name(anc, def_text) {
                    let is_static = js_member_is_static(node);
                    let bases = js_heritage_type_names(anc, def_text)
                        .into_iter()
                        .map(str::to_owned)
                        .collect();
                    found_owner = Some((owner_name.to_owned(), anc.byte_range(), is_static, bases));
                }
                return false;
            }
            cur = anc.parent();
        }
        true
    });

    let Some((owner, owner_range, is_static, owner_bases)) = found_owner else {
        bail!(
            "could not determine the owner class or interface of member `{old_name}` at {}; rename it by hand",
            def.location
        );
    };

    let mut facts = JsMemberFacts {
        def_file: def.location.file.clone(),
        owner: owner.clone(),
        owner_range,
        is_static,
        ..JsMemberFacts::default()
    };
    facts.owner_sources.insert(def.location.file.clone());
    if js_file_default_exports_name(&def_tree, def_text, &owner) {
        facts
            .default_owner_sources
            .insert(def.location.file.clone());
    }

    let import_env = PolyglotImportEnv {
        go_import_path: None,
        ts_config,
        index: Some(index),
    };
    let js_files: Vec<(String, Grammar)> = index
        .files
        .keys()
        .filter_map(|path| {
            let g = index.grammar(path).or_else(|| Grammar::for_file(path))?;
            (g.family() == Grammar::JavaScript).then(|| (path.clone(), g))
        })
        .collect();
    for d in &index.definitions {
        if matches!(d.kind.as_str(), "class" | "interface")
            && index
                .grammar(&d.location.file)
                .or_else(|| Grammar::for_file(&d.location.file))
                .is_some_and(|g| g.family() == Grammar::JavaScript)
        {
            let short = symbol_short_and_scope(&d.qualified).0;
            facts
                .declared_classes
                .insert((d.location.file.clone(), short.to_owned()));
        }
    }

    // 2. Follow barrel re-exports of `owner` across the workspace.
    let mut queue = vec![def.location.file.clone()];
    while let Some(source_file) = queue.pop() {
        let stem = polyglot_source_stem(&source_file, Grammar::JavaScript);
        for (file, grammar) in &js_files {
            if file == &source_file || facts.owner_sources.contains(file) {
                continue;
            }
            let Ok(snap) = Snapshot::open(workspace, file) else {
                continue;
            };
            if !snap.text.contains("export") {
                continue;
            }
            if !stem.is_empty()
                && !snap.text.contains(&stem)
                && !snap.text.contains("\".")
                && !snap.text.contains("'.")
                && ts_config.is_none()
            {
                continue;
            }
            let status = polyglot_file_import_status(
                parser_slot,
                cached_lang,
                file,
                *grammar,
                &snap.text,
                &source_file,
                &owner,
                import_env,
            );
            if status.reexports && facts.owner_sources.insert(file.clone()) {
                queue.push(file.clone());
            }
        }
    }

    // 3. Scan JS/TS files for inheritance/interface overrides and type aliases of `owner`.
    for (file, grammar) in &js_files {
        let Ok(snap) = Snapshot::open(workspace, file) else {
            continue;
        };
        let mentions_owner = contains_ident_word(&snap.text, &owner);
        let mentions_bases = owner_bases
            .iter()
            .any(|base| contains_ident_word(&snap.text, base));
        if !mentions_owner && !mentions_bases {
            continue;
        }
        let Some((_, masked, tree)) =
            parse_polyglot_for_rename(parser_slot, cached_lang, *grammar, &snap.text)
        else {
            continue;
        };
        let text = masked.as_deref().unwrap_or(&snap.text);
        let bindings = js_collect_file_bindings(&tree, text, file, &facts, import_env);
        let mut hierarchy_err: Option<anyhow::Error> = None;
        walk_nodes(&tree, |node| {
            if hierarchy_err.is_some() || node.kind().contains("comment") {
                return false;
            }
            match node.kind() {
                "class_declaration"
                | "abstract_class_declaration"
                | "class"
                | "interface_declaration" => {
                    let is_self = *file == facts.def_file && node.byte_range() == facts.owner_range;
                    if is_self {
                        return true;
                    }
                    let Some(decl_name) = js_owner_decl_name(node, text) else {
                        return true;
                    };
                    // Check if this declaration extends/implements our owner.
                    let heritage = js_heritage_type_names(node, text);
                    let inherits_owner = heritage.iter().any(|h| {
                        bindings.owner_locals.contains(*h)
                            || (*h == facts.owner && !bindings.other_namespaces.contains(*h) && {
                                // Handle `extends ns.Owner` where `ns` is in owner_namespaces.
                                !bindings.other_type_locals.contains(*h)
                                    && (*file == facts.def_file
                                        || !bindings.owner_namespaces.is_empty())
                            })
                    });
                    if inherits_owner {
                        if js_type_decl_has_member(node, text, old_name) {
                            let line = syntax_check::line_column(text, node.start_byte()).0;
                            hierarchy_err = Some(anyhow::anyhow!(
                                "`{decl_name}` in {file}:{line} extends/implements `{owner}` and also declares `{old_name}`; rename them together by hand"
                            ));
                            return false;
                        }
                        facts.subtypes.insert((file.clone(), decl_name.to_owned()));
                    }
                    // Check if our owner extends/implements this base/interface and it also declares `old_name`.
                    if owner_bases.iter().any(|b| b == decl_name)
                        && js_type_decl_has_member(node, text, old_name)
                    {
                        let line = syntax_check::line_column(text, node.start_byte()).0;
                        hierarchy_err = Some(anyhow::anyhow!(
                            "`{owner}` extends/implements `{decl_name}` ({file}:{line}), which also declares `{old_name}`; rename them together by hand"
                        ));
                        return false;
                    }
                }
                "type_alias_declaration" => {
                    if let Some(alias_name) =
                        node.child_by_field_name("name").map(|n| node_text(n, text))
                        && let Some(val) = node.child_by_field_name("value")
                    {
                        let val_text = node_text(val, text);
                        if bindings
                            .owner_locals
                            .iter()
                            .any(|local| contains_ident_word(val_text, local))
                            || (!bindings.owner_namespaces.is_empty()
                                && contains_ident_word(val_text, &owner))
                        {
                            facts
                                .owner_aliases
                                .insert((file.clone(), alias_name.to_owned()));
                        }
                    }
                }
                _ => {}
            }
            true
        });
        if let Some(err) = hierarchy_err {
            return Err(err);
        }
    }

    Ok(facts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsExprKind {
    OwnerInstance,
    OwnerClass,
    OtherClass,
    OtherValue,
    Unknown,
}

impl JsExprKind {
    fn as_member_target(self, is_static: bool) -> JsReceiver {
        match (self, is_static) {
            (Self::OwnerInstance, false) | (Self::OwnerClass, true) => JsReceiver::Owner,
            (Self::OwnerClass, false)
            | (Self::OwnerInstance, true)
            | (Self::OtherClass, _)
            | (Self::OtherValue, _) => JsReceiver::Other,
            (Self::Unknown, _) => JsReceiver::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsReceiver {
    Owner,
    Other,
    Unknown,
}

struct JsReceivers<'a> {
    text: &'a str,
    file: &'a str,
    facts: &'a JsMemberFacts,
    bindings: JsFileBindings,
    root: tree_sitter::Node<'a>,
}

impl JsReceivers<'_> {
    fn is_target_owner_node(&self, node: tree_sitter::Node<'_>) -> bool {
        self.file == self.facts.def_file && node.byte_range() == self.facts.owner_range
    }

    fn is_known_subtype_name(&self, name: &str) -> bool {
        self.facts
            .subtypes
            .contains(&(self.file.to_owned(), name.to_owned()))
    }

    fn of_type_annotation(&self, ann: tree_sitter::Node<'_>, depth: usize) -> JsExprKind {
        let inner = if ann.kind() == "type_annotation" {
            let Some(child) = ann.named_child(0) else {
                return JsExprKind::Unknown;
            };
            child
        } else {
            ann
        };
        self.of_type(inner, depth)
    }

    fn of_type(&self, ty: tree_sitter::Node<'_>, depth: usize) -> JsExprKind {
        if depth > 8 {
            return JsExprKind::Unknown;
        }
        match ty.kind() {
            "predefined_type" => match node_text(ty, self.text) {
                "any" | "unknown" => JsExprKind::Unknown,
                _ => JsExprKind::OtherValue,
            },
            "literal_type" | "array_type" | "tuple_type" | "function_type" | "object_type" => {
                JsExprKind::OtherValue
            }
            "parenthesized_type" | "readonly_type" => ty
                .named_child(0)
                .map_or(JsExprKind::Unknown, |inner| self.of_type(inner, depth + 1)),
            "type_identifier" | "identifier" => {
                self.of_type_name(node_text(ty, self.text), ty, depth)
            }
            "nested_type_identifier" => {
                let module = ty
                    .child_by_field_name("module")
                    .map_or("", |m| node_text(m, self.text));
                let name = ty
                    .child_by_field_name("name")
                    .map_or("", |n| node_text(n, self.text));
                if self.bindings.owner_namespaces.contains(module) && name == self.facts.owner {
                    JsExprKind::OwnerInstance
                } else if self.bindings.other_namespaces.contains(module) {
                    JsExprKind::OtherValue
                } else {
                    JsExprKind::Unknown
                }
            }
            "generic_type" => {
                let Some(name_node) = ty.child_by_field_name("name") else {
                    return JsExprKind::Unknown;
                };
                let name = node_text(name_node, self.text);
                if matches!(name, "Readonly" | "NonNullable" | "Required" | "Partial") {
                    return ty
                        .child_by_field_name("type_arguments")
                        .and_then(|args| args.named_child(0))
                        .map_or(JsExprKind::Unknown, |arg| self.of_type(arg, depth + 1));
                }
                if matches!(name, "Pick" | "Omit" | "InstanceType" | "ReturnType") {
                    return JsExprKind::Unknown;
                }
                self.of_type(name_node, depth + 1)
            }
            "union_type" => {
                let mut saw_owner = false;
                let mut saw_other = false;
                for child in ts_named_children(ty) {
                    let txt = node_text(child, self.text);
                    if txt == "null" || txt == "undefined" {
                        continue;
                    }
                    match self.of_type(child, depth + 1) {
                        JsExprKind::OwnerInstance => saw_owner = true,
                        JsExprKind::OtherValue | JsExprKind::OtherClass => saw_other = true,
                        JsExprKind::OwnerClass | JsExprKind::Unknown => return JsExprKind::Unknown,
                    }
                }
                match (saw_owner, saw_other) {
                    (true, false) => JsExprKind::OwnerInstance,
                    (false, true) => JsExprKind::OtherValue,
                    _ => JsExprKind::Unknown,
                }
            }
            "intersection_type" => {
                let mut saw_other = false;
                for child in ts_named_children(ty) {
                    match self.of_type(child, depth + 1) {
                        JsExprKind::OtherValue | JsExprKind::OtherClass => saw_other = true,
                        _ => return JsExprKind::Unknown,
                    }
                }
                if saw_other {
                    JsExprKind::OtherValue
                } else {
                    JsExprKind::Unknown
                }
            }
            "this_type" => self.of_this(ty),
            "type_query" => {
                // `typeof OrderService`
                ty.named_child(0).map_or(JsExprKind::Unknown, |inner| {
                    if inner.kind() == "identifier" {
                        self.of_ident(inner, depth + 1)
                    } else {
                        JsExprKind::Unknown
                    }
                })
            }
            _ => JsExprKind::Unknown,
        }
    }

    fn of_type_name(&self, name: &str, at: tree_sitter::Node<'_>, depth: usize) -> JsExprKind {
        // Check enclosing type parameters `<T extends ...>`.
        let mut cur = at.parent();
        while let Some(anc) = cur {
            if let Some(tparams) = anc.child_by_field_name("type_parameters") {
                for tp in ts_named_children(tparams) {
                    if tp.kind() == "type_parameter"
                        && tp
                            .child_by_field_name("name")
                            .or_else(|| tp.named_child(0))
                            .is_some_and(|n| node_text(n, self.text) == name)
                    {
                        return tp
                            .child_by_field_name("constraint")
                            .and_then(|c| c.named_child(0))
                            .map_or(JsExprKind::Unknown, |bound| self.of_type(bound, depth + 1));
                    }
                }
            }
            cur = anc.parent();
        }
        // Check local top-level type / class / interface declarations in this file.
        for stmt in ts_named_children(self.root) {
            let decl = if stmt.kind() == "export_statement" {
                stmt.child_by_field_name("declaration").unwrap_or(stmt)
            } else {
                stmt
            };
            match decl.kind() {
                "class_declaration"
                | "abstract_class_declaration"
                | "interface_declaration"
                | "enum_declaration" => {
                    if decl
                        .child_by_field_name("name")
                        .is_some_and(|n| node_text(n, self.text) == name)
                    {
                        if self.is_target_owner_node(decl) {
                            return JsExprKind::OwnerInstance;
                        }
                        if self.is_known_subtype_name(name) {
                            return JsExprKind::Unknown;
                        }
                        return JsExprKind::OtherValue;
                    }
                }
                "type_alias_declaration" => {
                    if decl
                        .child_by_field_name("name")
                        .is_some_and(|n| node_text(n, self.text) == name)
                    {
                        if self.is_target_owner_node(decl) {
                            return JsExprKind::OwnerInstance;
                        }
                        return decl
                            .child_by_field_name("value")
                            .map_or(JsExprKind::Unknown, |v| self.of_type(v, depth + 1));
                    }
                }
                _ => {}
            }
        }
        if self.bindings.owner_locals.contains(name) {
            return JsExprKind::OwnerInstance;
        }
        if self.bindings.ambiguous_type_locals.contains(name) {
            return JsExprKind::Unknown;
        }
        if self.bindings.other_type_locals.contains(name) || JS_KNOWN_BUILTIN_TYPES.contains(&name)
        {
            return JsExprKind::OtherValue;
        }
        JsExprKind::Unknown
    }

    fn of_this(&self, node: tree_sitter::Node<'_>) -> JsExprKind {
        let mut cur = node.parent();
        let mut inside_static_method = false;
        while let Some(anc) = cur {
            match anc.kind() {
                "function_declaration"
                | "function_expression"
                | "generator_function"
                | "generator_function_declaration" => {
                    // Explicit TS `this: Type` parameter.
                    if let Some(params) = anc.child_by_field_name("parameters")
                        && let Some(first) = params.named_child(0)
                        && first
                            .child_by_field_name("pattern")
                            .is_some_and(|p| node_text(p, self.text) == "this")
                        && let Some(ty) = first.child_by_field_name("type")
                    {
                        return self.of_type_annotation(ty, 1);
                    }
                    return JsExprKind::Unknown;
                }
                "method_definition" => {
                    if js_member_is_static(anc) {
                        inside_static_method = true;
                    }
                    if anc.parent().is_some_and(|p| p.kind() == "object") {
                        return JsExprKind::OtherValue;
                    }
                }
                "public_field_definition" | "field_definition" => {
                    if js_member_is_static(anc) {
                        inside_static_method = true;
                    }
                }
                "class_body" => {
                    let Some(cls) = anc.parent() else {
                        return JsExprKind::Unknown;
                    };
                    if self.is_target_owner_node(cls) {
                        return if inside_static_method {
                            JsExprKind::OwnerClass
                        } else {
                            JsExprKind::OwnerInstance
                        };
                    }
                    if js_owner_decl_name(cls, self.text)
                        .is_some_and(|n| self.is_known_subtype_name(n))
                    {
                        return JsExprKind::Unknown;
                    }
                    return JsExprKind::OtherValue;
                }
                _ => {}
            }
            cur = anc.parent();
        }
        JsExprKind::Unknown
    }

    fn of_this_field(&self, from: tree_sitter::Node<'_>, field: &str, depth: usize) -> JsExprKind {
        let mut cur = from.parent();
        let body = loop {
            let Some(anc) = cur else {
                return JsExprKind::Unknown;
            };
            match anc.kind() {
                "class_body" => break anc,
                "function_declaration"
                | "function_expression"
                | "generator_function"
                | "generator_function_declaration" => return JsExprKind::Unknown,
                _ => cur = anc.parent(),
            }
        };
        let mut ctor_body = None;
        for member in ts_named_children(body) {
            match member.kind() {
                "public_field_definition" | "field_definition"
                    if member
                        .child_by_field_name("name")
                        .is_some_and(|n| node_text(n, self.text) == field) =>
                {
                    if let Some(ty) = member.child_by_field_name("type") {
                        return self.of_type_annotation(ty, depth + 1);
                    }
                    if let Some(val) = member.child_by_field_name("value") {
                        return self.of_expr(val, depth + 1);
                    }
                }
                "method_definition"
                    if member
                        .child_by_field_name("name")
                        .is_some_and(|n| node_text(n, self.text) == "constructor") =>
                {
                    if let Some(params) = member.child_by_field_name("parameters") {
                        for param in ts_named_children(params) {
                            if matches!(param.kind(), "required_parameter" | "optional_parameter")
                                && js_param_is_property(param)
                                && param
                                    .child_by_field_name("pattern")
                                    .is_some_and(|p| node_text(p, self.text) == field)
                            {
                                return param
                                    .child_by_field_name("type")
                                    .map_or(JsExprKind::Unknown, |ty| {
                                        self.of_type_annotation(ty, depth + 1)
                                    });
                            }
                        }
                    }
                    ctor_body = member.child_by_field_name("body");
                }
                _ => {}
            }
        }
        // Fallback: `this.field = expr` in the constructor (if not reassigned elsewhere in class).
        if let Some(cbody) = ctor_body {
            let mut reassigned_outside_ctor = false;
            for member in ts_named_children(body) {
                if member.kind() == "method_definition"
                    && member
                        .child_by_field_name("name")
                        .is_none_or(|n| node_text(n, self.text) != "constructor")
                {
                    let mut cursor = member.walk();
                    'scan: loop {
                        let node = cursor.node();
                        if node.kind() == "assignment_expression"
                            && node.child_by_field_name("left").is_some_and(|l| {
                                l.kind() == "member_expression"
                                    && l.child_by_field_name("object")
                                        .is_some_and(|o| o.kind() == "this")
                                    && l.child_by_field_name("property")
                                        .is_some_and(|p| node_text(p, self.text) == field)
                            })
                        {
                            reassigned_outside_ctor = true;
                            break;
                        }
                        if cursor.goto_first_child() {
                            continue;
                        }
                        while !cursor.goto_next_sibling() {
                            if !cursor.goto_parent() || cursor.node().id() == member.id() {
                                break 'scan;
                            }
                        }
                    }
                }
                if reassigned_outside_ctor {
                    break;
                }
            }
            if reassigned_outside_ctor {
                return JsExprKind::Unknown;
            }
            let mut assigned: Option<JsExprKind> = None;
            let mut conflict = false;
            for stmt in ts_named_children(cbody) {
                if stmt.kind() == "expression_statement"
                    && let Some(expr) = stmt.named_child(0)
                    && expr.kind() == "assignment_expression"
                    && let Some(left) = expr.child_by_field_name("left")
                    && left.kind() == "member_expression"
                    && left
                        .child_by_field_name("object")
                        .is_some_and(|o| o.kind() == "this")
                    && left
                        .child_by_field_name("property")
                        .is_some_and(|p| node_text(p, self.text) == field)
                    && let Some(right) = expr.child_by_field_name("right")
                {
                    let kind = self.of_expr(right, depth + 1);
                    if let Some(prev) = assigned {
                        if prev != kind {
                            conflict = true;
                        }
                    } else {
                        assigned = Some(kind);
                    }
                }
            }
            if !conflict && let Some(kind) = assigned {
                return kind;
            }
        }
        JsExprKind::Unknown
    }

    fn is_reassigned_in(&self, scope: tree_sitter::Node<'_>, name: &str) -> bool {
        let mut found = false;
        let mut cursor = scope.walk();
        'walk: loop {
            let node = cursor.node();
            if node.kind() == "assignment_expression"
                && node
                    .child_by_field_name("left")
                    .is_some_and(|l| l.kind() == "identifier" && node_text(l, self.text) == name)
            {
                found = true;
                break;
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() || cursor.node().id() == scope.id() {
                    break 'walk;
                }
            }
        }
        found
    }

    fn of_declarator_in_stmt(
        &self,
        stmt: tree_sitter::Node<'_>,
        name: &str,
        enclosing_scope: tree_sitter::Node<'_>,
        depth: usize,
    ) -> Option<JsExprKind> {
        let decl = if stmt.kind() == "export_statement" {
            stmt.child_by_field_name("declaration")?
        } else {
            stmt
        };
        match decl.kind() {
            "lexical_declaration" | "variable_declaration" => {
                let is_const = (0..decl.child_count())
                    .any(|i| decl.child(i as u32).is_some_and(|c| c.kind() == "const"));
                for d in ts_named_children(decl) {
                    if d.kind() != "variable_declarator" {
                        continue;
                    }
                    let Some(lhs) = d.child_by_field_name("name") else {
                        continue;
                    };
                    if lhs.kind() == "identifier" && node_text(lhs, self.text) == name {
                        if let Some(ty) = d.child_by_field_name("type") {
                            return Some(self.of_type_annotation(ty, depth + 1));
                        }
                        if !is_const && self.is_reassigned_in(enclosing_scope, name) {
                            return Some(JsExprKind::Unknown);
                        }
                        return Some(
                            d.child_by_field_name("value")
                                .map_or(JsExprKind::Unknown, |v| self.of_expr(v, depth + 1)),
                        );
                    }
                    if js_pattern_binds_name(lhs, self.text, name) {
                        return Some(JsExprKind::Unknown);
                    }
                }
                None
            }
            "class_declaration" | "abstract_class_declaration" => {
                if decl
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == name)
                {
                    if self.is_target_owner_node(decl) {
                        return Some(JsExprKind::OwnerClass);
                    }
                    if self.is_known_subtype_name(name) {
                        return Some(JsExprKind::Unknown);
                    }
                    return Some(JsExprKind::OtherClass);
                }
                None
            }
            "function_declaration" | "generator_function_declaration" => {
                if decl
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == name)
                {
                    return Some(JsExprKind::OtherValue);
                }
                None
            }
            _ => None,
        }
    }

    fn of_ident(&self, ident: tree_sitter::Node<'_>, depth: usize) -> JsExprKind {
        if depth > 8 {
            return JsExprKind::Unknown;
        }
        let name = node_text(ident, self.text);
        let mut child = ident;
        let mut cur = ident.parent();
        while let Some(anc) = cur {
            match anc.kind() {
                "statement_block" | "program" | "switch_case" | "switch_default" => {
                    let mut prev = child.prev_named_sibling();
                    while let Some(stmt) = prev {
                        if let Some(found) = self.of_declarator_in_stmt(stmt, name, anc, depth) {
                            return found;
                        }
                        prev = stmt.prev_named_sibling();
                    }
                }
                "for_statement" => {
                    if let Some(init) = anc.child_by_field_name("initializer")
                        && init != child
                        && let Some(found) = self.of_declarator_in_stmt(init, name, anc, depth)
                    {
                        return found;
                    }
                }
                "for_in_statement" => {
                    if let Some(left) = anc.child_by_field_name("left")
                        && left != child
                        && js_pattern_binds_name(left, self.text, name)
                    {
                        return JsExprKind::Unknown;
                    }
                }
                "catch_clause" => {
                    if let Some(param) = anc.child_by_field_name("parameter")
                        && param != child
                        && js_pattern_binds_name(param, self.text, name)
                    {
                        return JsExprKind::Unknown;
                    }
                }
                "arrow_function" => {
                    if let Some(param) = anc.child_by_field_name("parameter")
                        && param != child
                        && node_text(param, self.text) == name
                    {
                        return JsExprKind::Unknown;
                    }
                }
                _ => {}
            }
            if let Some(params) = anc
                .child_by_field_name("parameters")
                .filter(|p| p.kind() == "formal_parameters")
                && params != child
            {
                for param in ts_named_children(params) {
                    match param.kind() {
                        "required_parameter" | "optional_parameter" => {
                            let Some(pat) = param.child_by_field_name("pattern") else {
                                continue;
                            };
                            if pat.kind() == "identifier" && node_text(pat, self.text) == name {
                                return param
                                    .child_by_field_name("type")
                                    .map_or(JsExprKind::Unknown, |ty| {
                                        self.of_type_annotation(ty, depth + 1)
                                    });
                            }
                            if js_pattern_binds_name(pat, self.text, name) {
                                return JsExprKind::Unknown;
                            }
                        }
                        _ if js_pattern_binds_name(param, self.text, name) => {
                            return JsExprKind::Unknown;
                        }
                        _ => {}
                    }
                }
            }
            child = anc;
            cur = anc.parent();
        }
        // Hoisted top-level declarations (classes/functions declared after use).
        for stmt in ts_named_children(self.root) {
            if let Some(found) = self.of_declarator_in_stmt(stmt, name, self.root, depth) {
                return found;
            }
        }
        if self.bindings.owner_locals.contains(name) {
            return JsExprKind::OwnerClass;
        }
        if self.bindings.owner_namespaces.contains(name)
            || self.bindings.other_namespaces.contains(name)
            || JS_KNOWN_GLOBAL_VALUES.contains(&name)
        {
            return JsExprKind::OtherValue;
        }
        if self.bindings.ambiguous_type_locals.contains(name) {
            return JsExprKind::Unknown;
        }
        if self.bindings.other_class_locals.contains(name) || JS_KNOWN_BUILTIN_TYPES.contains(&name)
        {
            return JsExprKind::OtherClass;
        }
        JsExprKind::Unknown
    }

    fn local_function_return_type(&self, fn_name: &str, depth: usize) -> Option<JsExprKind> {
        for stmt in ts_named_children(self.root) {
            let decl = if stmt.kind() == "export_statement" {
                stmt.child_by_field_name("declaration").unwrap_or(stmt)
            } else {
                stmt
            };
            if matches!(
                decl.kind(),
                "function_declaration" | "generator_function_declaration"
            ) && decl
                .child_by_field_name("name")
                .is_some_and(|n| node_text(n, self.text) == fn_name)
            {
                return decl
                    .child_by_field_name("return_type")
                    .map(|rt| self.of_type_annotation(rt, depth + 1));
            }
            if matches!(decl.kind(), "lexical_declaration" | "variable_declaration") {
                for d in ts_named_children(decl) {
                    if d.kind() == "variable_declarator"
                        && d.child_by_field_name("name")
                            .is_some_and(|n| node_text(n, self.text) == fn_name)
                        && let Some(val) = d.child_by_field_name("value")
                        && matches!(val.kind(), "arrow_function" | "function_expression")
                    {
                        return val
                            .child_by_field_name("return_type")
                            .map(|rt| self.of_type_annotation(rt, depth + 1));
                    }
                }
            }
        }
        None
    }

    fn of_promise_inner_type(&self, expr: tree_sitter::Node<'_>, depth: usize) -> JsExprKind {
        if depth > 8 {
            return JsExprKind::Unknown;
        }
        let unwrap_promise = |ty: tree_sitter::Node<'_>| -> JsExprKind {
            let inner = if ty.kind() == "type_annotation" {
                match ty.named_child(0) {
                    Some(c) => c,
                    None => return JsExprKind::Unknown,
                }
            } else {
                ty
            };
            if inner.kind() == "generic_type"
                && inner
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == "Promise")
                && let Some(arg) = inner
                    .child_by_field_name("type_arguments")
                    .and_then(|a| a.named_child(0))
            {
                return self.of_type(arg, depth + 1);
            }
            self.of_type(inner, depth + 1)
        };
        if expr.kind() == "call_expression"
            && let Some(callee) = expr.child_by_field_name("function")
            && callee.kind() == "identifier"
        {
            let fn_name = node_text(callee, self.text);
            for stmt in ts_named_children(self.root) {
                let decl = if stmt.kind() == "export_statement" {
                    stmt.child_by_field_name("declaration").unwrap_or(stmt)
                } else {
                    stmt
                };
                if decl.kind() == "function_declaration"
                    && decl
                        .child_by_field_name("name")
                        .is_some_and(|n| node_text(n, self.text) == fn_name)
                    && let Some(rt) = decl.child_by_field_name("return_type")
                {
                    return unwrap_promise(rt);
                }
            }
        }
        JsExprKind::Unknown
    }

    fn of_expr(&self, expr: tree_sitter::Node<'_>, depth: usize) -> JsExprKind {
        if depth > 8 {
            return JsExprKind::Unknown;
        }
        match expr.kind() {
            "this" => self.of_this(expr),
            "super" => {
                let mut cur = expr.parent();
                while let Some(anc) = cur {
                    if anc.kind() == "class_body"
                        && let Some(cls) = anc.parent()
                    {
                        let inherits_owner = js_heritage_type_names(cls, self.text)
                            .iter()
                            .any(|h| self.bindings.owner_locals.contains(*h));
                        return if inherits_owner {
                            JsExprKind::Unknown
                        } else {
                            JsExprKind::OtherValue
                        };
                    }
                    cur = anc.parent();
                }
                JsExprKind::Unknown
            }
            "object"
            | "array"
            | "string"
            | "template_string"
            | "number"
            | "regex"
            | "true"
            | "false"
            | "null"
            | "undefined"
            | "arrow_function"
            | "function_expression" => JsExprKind::OtherValue,
            "parenthesized_expression" | "non_null_expression" => expr
                .named_child(0)
                .map_or(JsExprKind::Unknown, |inner| self.of_expr(inner, depth + 1)),
            "as_expression" | "satisfies_expression" => expr
                .child_by_field_name("type")
                .or_else(|| expr.named_child(1))
                .map_or(JsExprKind::Unknown, |ty| self.of_type(ty, depth + 1)),
            "type_assertion" => expr
                .named_child(0)
                .map_or(JsExprKind::Unknown, |ty| self.of_type(ty, depth + 1)),
            "await_expression" => expr.named_child(0).map_or(JsExprKind::Unknown, |inner| {
                self.of_promise_inner_type(inner, depth + 1)
            }),
            "new_expression" => {
                let Some(ctor) = expr.child_by_field_name("constructor") else {
                    return JsExprKind::Unknown;
                };
                if ctor.kind() == "identifier" {
                    let name = node_text(ctor, self.text);
                    if self.bindings.owner_locals.contains(name)
                        && !self.is_locally_shadowed_non_owner(ctor)
                    {
                        return JsExprKind::OwnerInstance;
                    }
                    if self.bindings.ambiguous_type_locals.contains(name)
                        || self.is_known_subtype_name(name)
                    {
                        return JsExprKind::Unknown;
                    }
                    if self.bindings.other_type_locals.contains(name)
                        || JS_KNOWN_BUILTIN_TYPES.contains(&name)
                    {
                        return JsExprKind::OtherValue;
                    }
                }
                match self.of_expr(ctor, depth + 1) {
                    JsExprKind::OwnerClass => JsExprKind::OwnerInstance,
                    JsExprKind::OtherClass | JsExprKind::OtherValue => JsExprKind::OtherValue,
                    _ => JsExprKind::Unknown,
                }
            }
            "identifier" => self.of_ident(expr, depth + 1),
            "member_expression" => {
                let Some(obj) = expr.child_by_field_name("object") else {
                    return JsExprKind::Unknown;
                };
                let Some(prop) = expr.child_by_field_name("property") else {
                    return JsExprKind::Unknown;
                };
                let prop_name = node_text(prop, self.text);
                if obj.kind() == "this" {
                    return self.of_this_field(expr, prop_name, depth + 1);
                }
                if prop_name == "prototype" {
                    return match self.of_expr(obj, depth + 1) {
                        JsExprKind::OwnerClass => JsExprKind::OwnerInstance,
                        JsExprKind::OtherClass => JsExprKind::OtherValue,
                        _ => JsExprKind::Unknown,
                    };
                }
                if obj.kind() == "identifier" {
                    let obj_name = node_text(obj, self.text);
                    if self.bindings.owner_namespaces.contains(obj_name)
                        && prop_name == self.facts.owner
                    {
                        return JsExprKind::OwnerClass;
                    }
                    if self.bindings.other_namespaces.contains(obj_name) {
                        return JsExprKind::OtherClass;
                    }
                }
                JsExprKind::Unknown
            }
            "call_expression" => {
                let Some(callee) = expr.child_by_field_name("function") else {
                    return JsExprKind::Unknown;
                };
                if callee.kind() == "identifier"
                    && let Some(ret) =
                        self.local_function_return_type(node_text(callee, self.text), depth + 1)
                {
                    return ret;
                }
                JsExprKind::Unknown
            }
            _ => JsExprKind::Unknown,
        }
    }

    fn is_locally_shadowed_non_owner(&self, ident: tree_sitter::Node<'_>) -> bool {
        matches!(
            self.of_ident(ident, 1),
            JsExprKind::OtherClass | JsExprKind::OtherValue
        )
    }

    /// Type of an object literal `{ save: 1 }` when explicitly typed via a variable
    /// declaration, `as`/`satisfies`, or function return annotation. Plain untyped
    /// object literals return `Other` so `{ save: 1 }` is never corrupted.
    fn of_object_literal(&self, obj: tree_sitter::Node<'_>) -> JsReceiver {
        let Some(parent) = obj.parent() else {
            return JsReceiver::Other;
        };
        let kind = match parent.kind() {
            "variable_declarator" if parent.child_by_field_name("value") == Some(obj) => parent
                .child_by_field_name("type")
                .map_or(JsExprKind::OtherValue, |ty| self.of_type_annotation(ty, 1)),
            "as_expression" | "satisfies_expression" if parent.named_child(0) == Some(obj) => {
                parent
                    .child_by_field_name("type")
                    .or_else(|| parent.named_child(1))
                    .map_or(JsExprKind::OtherValue, |ty| self.of_type(ty, 1))
            }
            "public_field_definition" | "field_definition"
                if parent.child_by_field_name("value") == Some(obj) =>
            {
                parent
                    .child_by_field_name("type")
                    .map_or(JsExprKind::OtherValue, |ty| self.of_type_annotation(ty, 1))
            }
            _ => JsExprKind::OtherValue,
        };
        kind.as_member_target(self.facts.is_static)
    }

    /// Type of the object being destructured by `pattern_item` (`shorthand_property_identifier_pattern`
    /// or `pair_pattern` inside `object_pattern`).
    fn of_destructured_pattern(&self, pattern_item: tree_sitter::Node<'_>) -> JsReceiver {
        let mut cur = pattern_item.parent();
        if cur.is_some_and(|p| p.kind() == "object_assignment_pattern") {
            cur = cur.and_then(|p| p.parent());
        }
        let Some(obj_pat) = cur.filter(|p| p.kind() == "object_pattern") else {
            return JsReceiver::Unknown;
        };
        let Some(parent) = obj_pat.parent() else {
            return JsReceiver::Unknown;
        };
        let kind = match parent.kind() {
            "variable_declarator" if parent.child_by_field_name("name") == Some(obj_pat) => {
                if let Some(ty) = parent.child_by_field_name("type") {
                    self.of_type_annotation(ty, 1)
                } else if let Some(val) = parent.child_by_field_name("value") {
                    self.of_expr(val, 1)
                } else {
                    JsExprKind::Unknown
                }
            }
            "required_parameter" | "optional_parameter"
                if parent.child_by_field_name("pattern") == Some(obj_pat) =>
            {
                parent
                    .child_by_field_name("type")
                    .map_or(JsExprKind::Unknown, |ty| self.of_type_annotation(ty, 1))
            }
            "assignment_expression" if parent.child_by_field_name("left") == Some(obj_pat) => {
                parent
                    .child_by_field_name("right")
                    .map_or(JsExprKind::Unknown, |r| self.of_expr(r, 1))
            }
            _ => JsExprKind::Unknown,
        };
        kind.as_member_target(self.facts.is_static)
    }
}

/// Spans of a JS/TS class or interface member rename in one file: renames ONLY
/// declarations on the target owner and accesses whose receiver is proven to hold
/// that owner type, leaving unrelated objects/classes untouched and failing closed
/// on any ambiguous untyped receiver.
fn js_member_spans(
    tree: &tree_sitter::Tree,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
    facts: &JsMemberFacts,
) -> Result<Vec<(Range<usize>, Option<String>)>> {
    let env = PolyglotImportEnv {
        go_import_path: None,
        ts_config: ctx.ts_config,
        index: ctx.index,
    };
    let bindings = js_collect_file_bindings(tree, text, ctx.file, facts, env);
    let receivers = JsReceivers {
        text,
        file: ctx.file,
        facts,
        bindings,
        root: tree.root_node(),
    };
    let mut spans: Vec<(Range<usize>, Option<String>)> = Vec::new();
    let mut error: Option<anyhow::Error> = None;

    walk_nodes(tree, |node| {
        if error.is_some() || node.kind().contains("comment") {
            return false;
        }
        let kind = node.kind();
        if node_text(node, text) != ctx.old_name {
            return true;
        }
        let Some(parent) = node.parent() else {
            return true;
        };
        match kind {
            "property_identifier" => match parent.kind() {
                "method_definition"
                | "method_signature"
                | "abstract_method_signature"
                | "public_field_definition"
                | "field_definition"
                | "property_signature"
                    if parent.child_by_field_name("name") == Some(node) =>
                {
                    let mut cur = parent.parent();
                    while let Some(anc) = cur {
                        if anc.kind() == "object" {
                            match receivers.of_object_literal(anc) {
                                JsReceiver::Owner => spans.push((node.byte_range(), None)),
                                JsReceiver::Other => {}
                                JsReceiver::Unknown => {
                                    let line = syntax_check::line_column(text, node.start_byte()).0;
                                    error = Some(anyhow::anyhow!(
                                        "cannot tell whether object member `{}` at {}:{line} belongs to `{}`",
                                        ctx.old_name,
                                        ctx.file,
                                        facts.owner
                                    ));
                                }
                            }
                            break;
                        }
                        if js_is_owner_decl(anc.kind()) {
                            if receivers.is_target_owner_node(anc)
                                && js_member_is_static(parent) == facts.is_static
                            {
                                spans.push((node.byte_range(), None));
                            }
                            break;
                        }
                        cur = anc.parent();
                    }
                }
                "member_expression" if parent.child_by_field_name("property") == Some(node) => {
                    let obj = parent.child_by_field_name("object");
                    let recv = obj.map_or(JsReceiver::Unknown, |o| {
                        receivers.of_expr(o, 0).as_member_target(facts.is_static)
                    });
                    match recv {
                        JsReceiver::Owner => spans.push((node.byte_range(), None)),
                        JsReceiver::Other => {}
                        JsReceiver::Unknown => {
                            let line = syntax_check::line_column(text, node.start_byte()).0;
                            let obj_text = obj.map_or("", |o| node_text(o, text));
                            error = Some(anyhow::anyhow!(
                                "cannot tell whether `{obj_text}.{}` at {}:{line} accesses `{}.{}`: the type of `{obj_text}` is unknown; add an explicit type annotation or rename that access by hand",
                                ctx.old_name,
                                ctx.file,
                                facts.owner,
                                ctx.old_name,
                            ));
                        }
                    }
                }
                "pair" if parent.child_by_field_name("key") == Some(node) => {
                    if let Some(obj) = parent.parent().filter(|p| p.kind() == "object") {
                        match receivers.of_object_literal(obj) {
                            JsReceiver::Owner => spans.push((node.byte_range(), None)),
                            JsReceiver::Other => {}
                            JsReceiver::Unknown => {
                                let line = syntax_check::line_column(text, node.start_byte()).0;
                                error = Some(anyhow::anyhow!(
                                    "cannot tell whether object property `{}` at {}:{line} belongs to `{}`",
                                    ctx.old_name,
                                    ctx.file,
                                    facts.owner
                                ));
                            }
                        }
                    }
                }
                "pair_pattern" if parent.child_by_field_name("key") == Some(node) => {
                    match receivers.of_destructured_pattern(parent) {
                        JsReceiver::Owner => spans.push((node.byte_range(), None)),
                        JsReceiver::Other => {}
                        JsReceiver::Unknown => {
                            let line = syntax_check::line_column(text, node.start_byte()).0;
                            error = Some(anyhow::anyhow!(
                                "cannot tell whether destructured property `{}` at {}:{line} accesses `{}.{}`: the destructured object's type is unknown",
                                ctx.old_name,
                                ctx.file,
                                facts.owner,
                                ctx.old_name,
                            ));
                        }
                    }
                }
                _ => {}
            },
            "shorthand_property_identifier" => {
                if let Some(obj) = parent.parent().filter(|p| p.kind() == "object") {
                    match receivers.of_object_literal(obj) {
                        JsReceiver::Owner | JsReceiver::Unknown => {
                            let line = syntax_check::line_column(text, node.start_byte()).0;
                            error = Some(anyhow::anyhow!(
                                "shorthand property `{{ {} }}` in {}:{line} also binds a variable; expand explicitly before renaming",
                                ctx.old_name,
                                ctx.file,
                            ));
                        }
                        JsReceiver::Other => {}
                    }
                }
            }
            "shorthand_property_identifier_pattern" => {
                match receivers.of_destructured_pattern(node) {
                    JsReceiver::Owner | JsReceiver::Unknown => {
                        let line = syntax_check::line_column(text, node.start_byte()).0;
                        error = Some(anyhow::anyhow!(
                            "shorthand destructuring `{{ {} }}` in {}:{line} would change object property keys; rewrite to explicit `{}: alias` before renaming",
                            ctx.old_name,
                            ctx.file,
                            ctx.old_name,
                        ));
                    }
                    JsReceiver::Other => {}
                }
            }
            "identifier"
                if matches!(parent.kind(), "required_parameter" | "optional_parameter")
                    && parent.child_by_field_name("pattern") == Some(node)
                    && js_param_is_property(parent) =>
            {
                // Constructor parameter property on the target owner class.
                let mut cur = parent.parent();
                while let Some(anc) = cur {
                    if anc.kind() == "method_definition"
                        && anc
                            .child_by_field_name("name")
                            .is_some_and(|n| node_text(n, text) == "constructor")
                        && anc
                            .parent()
                            .and_then(|b| b.parent())
                            .is_some_and(|cls| receivers.is_target_owner_node(cls))
                        && !facts.is_static
                    {
                        spans.push((node.byte_range(), None));
                        break;
                    }
                    cur = anc.parent();
                }
            }
            _ => {}
        }
        true
    });

    if let Some(err) = error {
        return Err(err);
    }
    spans.sort_by_key(|(r, _)| (r.start, r.end));
    spans.dedup_by(|a, b| a.0 == b.0);
    Ok(spans)
}

// ---------------------------------------------------------------------------
// Python receiver-checked class member rename
// ---------------------------------------------------------------------------

/// What a Python class member rename knows about the workspace.
#[derive(Default)]
struct PyMemberFacts {
    def_file: String,
    owner: String,
    owner_range: Range<usize>,
    /// Files defining or re-exporting `owner` (starting with `def_file`).
    owner_sources: BTreeSet<String>,
    /// Workspace classes by `(file, name)`.
    declared_classes: BTreeSet<(String, String)>,
    /// All subclasses (direct and transitive) of `owner` by `(file, name)`.
    subclasses: BTreeSet<(String, String)>,
    /// Non-overriding single-inheritance subclasses of `owner` (directly or
    /// through a single-inheritance chain) where `super()`, `self`, `cls`, and
    /// instances provably dispatch to `owner`.
    single_subclasses: BTreeSet<(String, String)>,
    /// Module-level type aliases referencing `owner` by `(file, name)`.
    owner_aliases: BTreeSet<(String, String)>,
}

const PY_KNOWN_BUILTIN_TYPES: &[&str] = &[
    "int",
    "float",
    "str",
    "bool",
    "bytes",
    "bytearray",
    "list",
    "dict",
    "set",
    "frozenset",
    "tuple",
    "object",
    "complex",
    "range",
    "slice",
    "memoryview",
    "type",
    "None",
    "Exception",
    "BaseException",
    "ValueError",
    "TypeError",
    "KeyError",
    "IndexError",
    "RuntimeError",
    "AttributeError",
    "OSError",
    "IOError",
    "Path",
    "PurePath",
    "Counter",
    "defaultdict",
    "deque",
    "OrderedDict",
    "List",
    "Dict",
    "Set",
    "FrozenSet",
    "Tuple",
    "Sequence",
    "MutableSequence",
    "Mapping",
    "MutableMapping",
    "Iterable",
    "Iterator",
    "Generator",
    "Callable",
    "Awaitable",
    "Coroutine",
];

fn py_func_decorators<'a>(fn_node: tree_sitter::Node<'_>, text: &'a str) -> Vec<&'a str> {
    let Some(parent) = fn_node
        .parent()
        .filter(|p| p.kind() == "decorated_definition")
    else {
        return Vec::new();
    };
    ts_named_children(parent)
        .into_iter()
        .filter(|c| c.kind() == "decorator")
        .filter_map(|d| d.named_child(0).map(|expr| node_text(expr, text)))
        .collect()
}

fn py_first_param_name<'a>(fn_node: tree_sitter::Node<'_>, text: &'a str) -> Option<&'a str> {
    let params = fn_node.child_by_field_name("parameters")?;
    let first = params.named_child(0)?;
    match first.kind() {
        "identifier" => Some(node_text(first, text)),
        "typed_parameter" => first.named_child(0).map(|n| node_text(n, text)),
        "default_parameter" | "typed_default_parameter" => first
            .child_by_field_name("name")
            .map(|n| node_text(n, text)),
        _ => None,
    }
}

fn py_class_direct_member_exists(
    class_node: tree_sitter::Node<'_>,
    text: &str,
    name: &str,
) -> bool {
    let Some(body) = class_node.child_by_field_name("body") else {
        return false;
    };
    for stmt in ts_named_children(body) {
        let item = if stmt.kind() == "decorated_definition" {
            stmt.child_by_field_name("definition").unwrap_or(stmt)
        } else {
            stmt
        };
        if item.kind() == "function_definition"
            && item
                .child_by_field_name("name")
                .is_some_and(|n| node_text(n, text) == name)
        {
            return true;
        }
        if item.kind() == "expression_statement"
            && let Some(assign) = item.named_child(0).filter(|c| c.kind() == "assignment")
            && assign
                .child_by_field_name("left")
                .is_some_and(|l| l.kind() == "identifier" && node_text(l, text) == name)
        {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PyBaseKind {
    OwnerOrSingleSub,
    MultiOrAmbiguousSub,
    Other,
    Unknown,
}

/// Extracts `(optional_module_prefix, base_name)` pairs for a Python class's
/// base list, skipping keyword arguments like `metaclass=...`.
fn py_class_base_specs<'a>(
    class_node: tree_sitter::Node<'_>,
    text: &'a str,
) -> Vec<(Option<&'a str>, &'a str)> {
    let Some(supers) = class_node.child_by_field_name("superclasses") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for arg in ts_named_children(supers) {
        if arg.kind() == "keyword_argument" {
            continue;
        }
        let target = if arg.kind() == "subscript" {
            match arg.child_by_field_name("value") {
                Some(v) => v,
                None => {
                    out.push((None, ""));
                    continue;
                }
            }
        } else {
            arg
        };
        match target.kind() {
            "identifier" => out.push((None, node_text(target, text))),
            "attribute" => {
                let obj = target
                    .child_by_field_name("object")
                    .map(|o| node_text(o, text));
                let attr = target
                    .child_by_field_name("attribute")
                    .map_or("", |a| node_text(a, text));
                out.push((obj, attr));
            }
            _ => out.push((None, "")),
        }
    }
    out
}

fn py_class_base_names<'a>(class_node: tree_sitter::Node<'_>, text: &'a str) -> Vec<&'a str> {
    py_class_base_specs(class_node, text)
        .into_iter()
        .filter(|(_, name)| !name.is_empty())
        .map(|(_, name)| name)
        .collect()
}

#[derive(Default)]
struct PyFileBindings {
    owner_locals: BTreeSet<String>,
    owner_namespaces: BTreeSet<String>,
    single_subclass_locals: BTreeSet<String>,
    /// Module local alias -> imported classes from that module in `single_subclasses`.
    single_subclass_modules: BTreeMap<String, BTreeSet<String>>,
    /// Module local alias -> imported classes from that module in `subclasses` (multi-inheritance).
    multi_subclass_modules: BTreeMap<String, BTreeSet<String>>,
    other_modules: BTreeSet<String>,
    other_classes: BTreeSet<String>,
    ambiguous_locals: BTreeSet<String>,
}

fn py_collect_file_bindings(
    tree: &tree_sitter::Tree,
    text: &str,
    file: &str,
    facts: &PyMemberFacts,
    env: PolyglotImportEnv<'_>,
) -> PyFileBindings {
    let mut out = PyFileBindings::default();
    if file == facts.def_file {
        out.owner_locals.insert(facts.owner.clone());
    }
    let matches_owner_source = |spec: &str| {
        facts
            .owner_sources
            .iter()
            .any(|src| import_spec_matches_def_file(file, Grammar::Python, spec, src, env))
    };
    let matches_single_subclass = |mod_spec: &str, sym: &str| {
        facts.single_subclasses.iter().any(|(src, name)| {
            name == sym && import_spec_matches_def_file(file, Grammar::Python, mod_spec, src, env)
        })
    };
    let matches_subclass_or_alias = |mod_spec: &str, sym: &str| {
        facts
            .subclasses
            .iter()
            .chain(facts.owner_aliases.iter())
            .any(|(src, name)| {
                name == sym
                    && import_spec_matches_def_file(file, Grammar::Python, mod_spec, src, env)
            })
    };
    let record_module_subclasses = |spec: &str, local: &str, out: &mut PyFileBindings| {
        for (src, name) in &facts.single_subclasses {
            if import_spec_matches_def_file(file, Grammar::Python, spec, src, env) {
                out.single_subclass_modules
                    .entry(local.to_owned())
                    .or_default()
                    .insert(name.clone());
            }
        }
        for (src, name) in &facts.subclasses {
            if !facts
                .single_subclasses
                .contains(&(src.clone(), name.clone()))
                && import_spec_matches_def_file(file, Grammar::Python, spec, src, env)
            {
                out.multi_subclass_modules
                    .entry(local.to_owned())
                    .or_default()
                    .insert(name.clone());
            }
        }
    };
    let matches_other_class = |mod_spec: &str, sym: &str| {
        facts.declared_classes.iter().any(|(src, name)| {
            name == sym
                && !facts.subclasses.contains(&(src.clone(), name.clone()))
                && !(src == &facts.def_file && name == &facts.owner)
                && import_spec_matches_def_file(file, Grammar::Python, mod_spec, src, env)
        })
    };
    walk_nodes(tree, |node| {
        if node.kind().contains("comment") {
            return false;
        }
        match node.kind() {
            "import_statement" => {
                for item in ts_named_children(node) {
                    let (spec, local) = py_import_names(item, text);
                    if spec.is_empty() || local.is_empty() {
                        continue;
                    }
                    if matches_owner_source(spec) {
                        out.owner_namespaces.insert(local.to_owned());
                    } else {
                        out.other_modules
                            .insert(local.split('.').next().unwrap_or(local).to_owned());
                    }
                    record_module_subclasses(spec, local, &mut out);
                }
                false
            }
            "import_from_statement" => {
                let mod_text = node
                    .child_by_field_name("module_name")
                    .map_or("", |m| node_text(m, text));
                let from_owner = !mod_text.is_empty() && matches_owner_source(mod_text);
                for item in ts_named_children(node) {
                    if node.child_by_field_name("module_name") == Some(item) {
                        continue;
                    }
                    if item.kind() == "wildcard_import" {
                        if from_owner {
                            out.owner_locals.insert(facts.owner.clone());
                        }
                        continue;
                    }
                    let (imported, local) = py_import_names(item, text);
                    if imported.is_empty() || local.is_empty() {
                        continue;
                    }
                    let combined = if mod_text.ends_with('.') || mod_text.is_empty() {
                        format!("{mod_text}{imported}")
                    } else {
                        format!("{mod_text}.{imported}")
                    };
                    if from_owner && imported == facts.owner {
                        out.owner_locals.insert(local.to_owned());
                    } else if matches_owner_source(&combined) {
                        out.owner_namespaces.insert(local.to_owned());
                        record_module_subclasses(&combined, local, &mut out);
                    } else if matches_single_subclass(mod_text, imported) {
                        out.single_subclass_locals.insert(local.to_owned());
                    } else if matches_subclass_or_alias(mod_text, imported) {
                        out.ambiguous_locals.insert(local.to_owned());
                    } else if matches_other_class(mod_text, imported) {
                        out.other_classes.insert(local.to_owned());
                    } else if env.index.is_some_and(|idx| {
                        idx.files.keys().any(|f| {
                            import_spec_matches_def_file(file, Grammar::Python, &combined, f, env)
                        })
                    }) {
                        out.other_modules.insert(local.to_owned());
                        record_module_subclasses(&combined, local, &mut out);
                    }
                }
                false
            }
            _ => true,
        }
    });
    out
}

fn py_classify_base_spec(
    file: &str,
    mod_prefix: Option<&str>,
    name: &str,
    facts: &PyMemberFacts,
    bindings: &PyFileBindings,
) -> PyBaseKind {
    if name.is_empty() {
        return PyBaseKind::Unknown;
    }
    if let Some(module) = mod_prefix {
        if bindings.owner_namespaces.contains(module) && name == facts.owner {
            return PyBaseKind::OwnerOrSingleSub;
        }
        if bindings
            .single_subclass_modules
            .get(module)
            .is_some_and(|set| set.contains(name))
        {
            return PyBaseKind::OwnerOrSingleSub;
        }
        if bindings
            .multi_subclass_modules
            .get(module)
            .is_some_and(|set| set.contains(name))
        {
            return PyBaseKind::MultiOrAmbiguousSub;
        }
        if bindings.owner_namespaces.contains(module) || bindings.other_modules.contains(module) {
            return PyBaseKind::Other;
        }
        return PyBaseKind::Unknown;
    }
    if bindings.owner_locals.contains(name)
        || bindings.single_subclass_locals.contains(name)
        || facts
            .single_subclasses
            .contains(&(file.to_owned(), name.to_owned()))
    {
        return PyBaseKind::OwnerOrSingleSub;
    }
    if bindings.ambiguous_locals.contains(name)
        || facts
            .subclasses
            .contains(&(file.to_owned(), name.to_owned()))
    {
        return PyBaseKind::MultiOrAmbiguousSub;
    }
    if bindings.other_classes.contains(name)
        || facts
            .declared_classes
            .contains(&(file.to_owned(), name.to_owned()))
        || PY_KNOWN_BUILTIN_TYPES.contains(&name)
        || matches!(name, "ABC" | "Generic" | "Protocol")
    {
        return PyBaseKind::Other;
    }
    PyBaseKind::Unknown
}

/// Collects workspace-wide facts for renaming a Python class member.
fn py_member_facts(
    workspace: &Workspace,
    index: &Index,
    def: &justless_graph::index::Definition,
    old_name: &str,
    parser_slot: &mut Option<tree_sitter::Parser>,
    cached_lang: &mut Option<Grammar>,
) -> Result<PyMemberFacts> {
    let def_snap = Snapshot::open(workspace, &def.location.file)
        .with_context(|| format!("failed to open {} while planning rename", def.location.file))?;
    let (_, _, def_tree) =
        parse_polyglot_for_rename(parser_slot, cached_lang, Grammar::Python, &def_snap.text)
            .with_context(|| format!("failed to parse AST in {}", def.location.file))?;
    let def_text = def_snap.text.as_str();

    // 1. Locate the member definition and its enclosing `class_definition`.
    let mut found_owner: Option<(String, Range<usize>, Vec<String>)> = None;
    walk_nodes(&def_tree, |node| {
        if found_owner.is_some() || node.kind().contains("comment") {
            return false;
        }
        let is_member_node = match node.kind() {
            "function_definition" => node
                .child_by_field_name("name")
                .is_some_and(|n| node_text(n, def_text) == old_name),
            "assignment" => node
                .child_by_field_name("left")
                .is_some_and(|l| l.kind() == "identifier" && node_text(l, def_text) == old_name),
            _ => false,
        };
        if !is_member_node {
            return true;
        }
        let start_line = node
            .parent()
            .filter(|p| p.kind() == "decorated_definition")
            .map_or(node.start_position().row + 1, |p| {
                p.start_position().row + 1
            });
        let end_line = node.end_position().row + 1;
        let line_matches = start_line == def.declaration
            || (start_line <= def.declaration && def.declaration <= end_line);
        if !line_matches {
            return true;
        }
        if let Some(class_body) = py_enclosing_class_body(node)
            && let Some(class_node) = class_body
                .parent()
                .filter(|p| p.kind() == "class_definition")
            && let Some(owner_name) = class_node
                .child_by_field_name("name")
                .map(|n| node_text(n, def_text))
        {
            let bases = py_class_base_names(class_node, def_text)
                .into_iter()
                .map(str::to_owned)
                .collect();
            found_owner = Some((owner_name.to_owned(), class_node.byte_range(), bases));
            return false;
        }
        true
    });

    let Some((owner, owner_range, owner_bases)) = found_owner else {
        bail!(
            "could not determine the owner class of Python member `{old_name}` at {}; rename it by hand",
            def.location
        );
    };

    let mut facts = PyMemberFacts {
        def_file: def.location.file.clone(),
        owner: owner.clone(),
        owner_range,
        ..PyMemberFacts::default()
    };
    facts.owner_sources.insert(def.location.file.clone());

    let import_env = PolyglotImportEnv {
        go_import_path: None,
        ts_config: None,
        index: Some(index),
    };
    let py_files: Vec<String> = index
        .files
        .keys()
        .filter(|path| {
            index
                .grammar(path)
                .or_else(|| Grammar::for_file(path))
                .is_some_and(|g| g.family() == Grammar::Python)
        })
        .cloned()
        .collect();

    // 2. Record declared classes from the index and follow re-exports of `owner`.
    for d in &index.definitions {
        if d.kind == "class"
            && index
                .grammar(&d.location.file)
                .or_else(|| Grammar::for_file(&d.location.file))
                .is_some_and(|g| g.family() == Grammar::Python)
        {
            let short = symbol_short_and_scope(&d.qualified).0;
            facts
                .declared_classes
                .insert((d.location.file.clone(), short.to_owned()));
        }
    }

    let mut queue = vec![def.location.file.clone()];
    while let Some(source_file) = queue.pop() {
        let stem = polyglot_source_stem(&source_file, Grammar::Python);
        for file in &py_files {
            if file == &source_file || facts.owner_sources.contains(file) {
                continue;
            }
            let Ok(snap) = Snapshot::open(workspace, file) else {
                continue;
            };
            if !snap.text.contains("import")
                || (!stem.is_empty() && !snap.text.contains(&stem) && !snap.text.contains("from ."))
            {
                continue;
            }
            let status = polyglot_file_import_status(
                parser_slot,
                cached_lang,
                file,
                Grammar::Python,
                &snap.text,
                &source_file,
                &owner,
                import_env,
            );
            if status.reexports && facts.owner_sources.insert(file.clone()) {
                queue.push(file.clone());
            }
        }
    }

    // 3. Scan Python files iteratively for direct & transitive subclasses,
    // overrides, base classes declaring `old_name`, and type aliases of `owner`.
    let mut watched_names: BTreeSet<String> = BTreeSet::from([owner.clone()]);
    watched_names.extend(owner_bases.iter().cloned());
    for _pass in 0..8 {
        let prev_sub_count = facts.subclasses.len();
        let prev_single_count = facts.single_subclasses.len();
        let prev_alias_count = facts.owner_aliases.len();
        for file in &py_files {
            let Ok(snap) = Snapshot::open(workspace, file) else {
                continue;
            };
            if !watched_names
                .iter()
                .any(|name| contains_ident_word(&snap.text, name))
            {
                continue;
            }
            let Some((_, _, tree)) =
                parse_polyglot_for_rename(parser_slot, cached_lang, Grammar::Python, &snap.text)
            else {
                continue;
            };
            let text = snap.text.as_str();
            let bindings = py_collect_file_bindings(&tree, text, file, &facts, import_env);
            let mut hierarchy_err: Option<anyhow::Error> = None;
            walk_nodes(&tree, |node| {
                if hierarchy_err.is_some() || node.kind().contains("comment") {
                    return false;
                }
                match node.kind() {
                    "class_definition" => {
                        let is_self =
                            *file == facts.def_file && node.byte_range() == facts.owner_range;
                        if is_self {
                            return true;
                        }
                        let Some(cls_name) =
                            node.child_by_field_name("name").map(|n| node_text(n, text))
                        else {
                            return true;
                        };
                        let base_specs = py_class_base_specs(node, text);
                        let non_object: Vec<_> = base_specs
                            .iter()
                            .copied()
                            .filter(|&(m, n)| !(m.is_none() && n == "object"))
                            .collect();
                        let classified: Vec<PyBaseKind> = non_object
                            .iter()
                            .map(|&(m, n)| py_classify_base_spec(file, m, n, &facts, &bindings))
                            .collect();
                        let inherits_owner = classified.iter().any(|k| {
                            matches!(
                                k,
                                PyBaseKind::OwnerOrSingleSub | PyBaseKind::MultiOrAmbiguousSub
                            )
                        });
                        if inherits_owner {
                            if py_class_direct_member_exists(node, text, old_name) {
                                let line = syntax_check::line_column(text, node.start_byte()).0;
                                hierarchy_err = Some(anyhow::anyhow!(
                                    "class `{cls_name}` in {file}:{line} inherits from `{owner}` and overrides `{old_name}`; rename them together by hand"
                                ));
                                return false;
                            }
                            let key = (file.clone(), cls_name.to_owned());
                            facts.subclasses.insert(key.clone());
                            if classified.as_slice() == [PyBaseKind::OwnerOrSingleSub] {
                                facts.single_subclasses.insert(key);
                            } else {
                                facts.single_subclasses.remove(&key);
                            }
                            watched_names.insert(cls_name.to_owned());
                        }
                        if owner_bases.iter().any(|b| b == cls_name)
                            && py_class_direct_member_exists(node, text, old_name)
                        {
                            let line = syntax_check::line_column(text, node.start_byte()).0;
                            hierarchy_err = Some(anyhow::anyhow!(
                                "class `{owner}` inherits from `{cls_name}` ({file}:{line}), which also defines `{old_name}`; rename them together by hand"
                            ));
                            return false;
                        }
                    }
                    "assignment"
                        if py_enclosing_fn_body(node).is_none()
                            && py_enclosing_class_body(node).is_none() =>
                    {
                        if let (Some(left), Some(right)) = (
                            node.child_by_field_name("left"),
                            node.child_by_field_name("right"),
                        ) && left.kind() == "identifier"
                        {
                            let right_text = node_text(right, text);
                            if bindings
                                .owner_locals
                                .iter()
                                .any(|local| contains_ident_word(right_text, local))
                                || (!bindings.owner_namespaces.is_empty()
                                    && contains_ident_word(right_text, &owner))
                            {
                                facts
                                    .owner_aliases
                                    .insert((file.clone(), node_text(left, text).to_owned()));
                            }
                        }
                    }
                    _ => {}
                }
                true
            });
            if let Some(err) = hierarchy_err {
                return Err(err);
            }
        }
        if facts.subclasses.len() == prev_sub_count
            && facts.single_subclasses.len() == prev_single_count
            && facts.owner_aliases.len() == prev_alias_count
        {
            break;
        }
    }

    Ok(facts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PyExprKind {
    OwnerInstance,
    OwnerClass,
    OtherClass,
    OtherValue,
    Unknown,
}

impl PyExprKind {
    fn is_owner(self) -> bool {
        matches!(self, Self::OwnerInstance | Self::OwnerClass)
    }

    fn is_other(self) -> bool {
        matches!(self, Self::OtherClass | Self::OtherValue)
    }
}

struct PyReceivers<'a> {
    text: &'a str,
    file: &'a str,
    facts: &'a PyMemberFacts,
    bindings: PyFileBindings,
    root: tree_sitter::Node<'a>,
}

impl PyReceivers<'_> {
    fn is_target_owner_node(&self, class_node: tree_sitter::Node<'_>) -> bool {
        self.file == self.facts.def_file && class_node.byte_range() == self.facts.owner_range
    }

    fn is_single_subclass_name(&self, name: &str) -> bool {
        self.facts
            .single_subclasses
            .contains(&(self.file.to_owned(), name.to_owned()))
    }

    fn is_known_subclass_name(&self, name: &str) -> bool {
        self.facts
            .subclasses
            .contains(&(self.file.to_owned(), name.to_owned()))
    }

    fn of_type(
        &self,
        ty: tree_sitter::Node<'_>,
        at: tree_sitter::Node<'_>,
        depth: usize,
    ) -> PyExprKind {
        if depth > 8 {
            return PyExprKind::Unknown;
        }
        let inner = if ty.kind() == "type" {
            match ty.named_child(0) {
                Some(c) => c,
                None => return PyExprKind::Unknown,
            }
        } else {
            ty
        };
        match inner.kind() {
            "none" => PyExprKind::OtherValue,
            "string" => {
                let raw = strip_string_quotes(node_text(inner, self.text)).trim();
                self.of_type_name(raw, at, depth + 1)
            }
            "identifier" => self.of_type_name(node_text(inner, self.text), at, depth + 1),
            "attribute" => {
                let obj = inner
                    .child_by_field_name("object")
                    .map_or("", |o| node_text(o, self.text));
                let attr = inner
                    .child_by_field_name("attribute")
                    .map_or("", |a| node_text(a, self.text));
                if attr == "Any" {
                    return PyExprKind::Unknown;
                }
                if attr == "Self" {
                    return self.enclosing_self_type(at);
                }
                if self.bindings.owner_namespaces.contains(obj) && attr == self.facts.owner {
                    PyExprKind::OwnerInstance
                } else if self.bindings.other_modules.contains(obj) {
                    PyExprKind::OtherValue
                } else {
                    PyExprKind::Unknown
                }
            }
            "binary_operator" => {
                // `OrderService | None`
                let is_pipe = (0..inner.child_count())
                    .any(|i| inner.child(i as u32).is_some_and(|c| c.kind() == "|"));
                if !is_pipe {
                    return PyExprKind::Unknown;
                }
                let mut saw_owner = false;
                let mut saw_other = false;
                for side in [
                    inner.child_by_field_name("left"),
                    inner.child_by_field_name("right"),
                ]
                .into_iter()
                .flatten()
                {
                    if side.kind() == "none" || node_text(side, self.text) == "None" {
                        continue;
                    }
                    match self.of_type(side, at, depth + 1) {
                        PyExprKind::OwnerInstance => saw_owner = true,
                        PyExprKind::OtherValue | PyExprKind::OtherClass => saw_other = true,
                        PyExprKind::OwnerClass | PyExprKind::Unknown => return PyExprKind::Unknown,
                    }
                }
                match (saw_owner, saw_other) {
                    (true, false) => PyExprKind::OwnerInstance,
                    (false, true) => PyExprKind::OtherValue,
                    _ => PyExprKind::Unknown,
                }
            }
            "generic_type" | "subscript" => {
                let (base, args) = if inner.kind() == "generic_type" {
                    let base = inner.named_child(0);
                    let args = inner
                        .named_child(1)
                        .filter(|p| p.kind() == "type_parameter")
                        .map(ts_named_children)
                        .unwrap_or_default();
                    (base, args)
                } else {
                    let base = inner.child_by_field_name("value");
                    let sub = inner.child_by_field_name("subscript");
                    let args = match sub {
                        Some(s) if s.kind() == "tuple" => ts_named_children(s),
                        Some(s) => vec![s],
                        None => Vec::new(),
                    };
                    (base, args)
                };
                let Some(base_node) = base else {
                    return PyExprKind::Unknown;
                };
                let base_name = node_text(base_node, self.text)
                    .rsplit('.')
                    .next()
                    .unwrap_or("");
                match base_name {
                    "Optional" | "Final" | "ClassVar" | "Annotated" => args
                        .first()
                        .map_or(PyExprKind::Unknown, |arg| self.of_type(*arg, at, depth + 1)),
                    "Union" => {
                        let mut saw_owner = false;
                        let mut saw_other = false;
                        for arg in args {
                            let arg_inner = if arg.kind() == "type" {
                                arg.named_child(0).unwrap_or(arg)
                            } else {
                                arg
                            };
                            if arg_inner.kind() == "none"
                                || node_text(arg_inner, self.text) == "None"
                            {
                                continue;
                            }
                            match self.of_type(arg_inner, at, depth + 1) {
                                PyExprKind::OwnerInstance => saw_owner = true,
                                PyExprKind::OtherValue | PyExprKind::OtherClass => saw_other = true,
                                PyExprKind::OwnerClass | PyExprKind::Unknown => {
                                    return PyExprKind::Unknown;
                                }
                            }
                        }
                        match (saw_owner, saw_other) {
                            (true, false) => PyExprKind::OwnerInstance,
                            (false, true) => PyExprKind::OtherValue,
                            _ => PyExprKind::Unknown,
                        }
                    }
                    "Type" | "type" => args.first().map_or(PyExprKind::Unknown, |arg| {
                        match self.of_type(*arg, at, depth + 1) {
                            PyExprKind::OwnerInstance => PyExprKind::OwnerClass,
                            PyExprKind::OtherValue | PyExprKind::OtherClass => {
                                PyExprKind::OtherClass
                            }
                            _ => PyExprKind::Unknown,
                        }
                    }),
                    _ => self.of_type(base_node, at, depth + 1),
                }
            }
            _ => PyExprKind::Unknown,
        }
    }

    fn of_type_name(&self, name: &str, at: tree_sitter::Node<'_>, _depth: usize) -> PyExprKind {
        if name == "Any" || name == "object" && self.facts.owner == "object" {
            return PyExprKind::Unknown;
        }
        if name == "Self" {
            return self.enclosing_self_type(at);
        }
        // Check local classes in this file.
        for stmt in ts_named_children(self.root) {
            let item = if stmt.kind() == "decorated_definition" {
                stmt.child_by_field_name("definition").unwrap_or(stmt)
            } else {
                stmt
            };
            if item.kind() == "class_definition"
                && item
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == name)
            {
                if self.is_target_owner_node(item) || self.is_single_subclass_name(name) {
                    return PyExprKind::OwnerInstance;
                }
                if self.is_known_subclass_name(name) {
                    return PyExprKind::Unknown;
                }
                return PyExprKind::OtherValue;
            }
        }
        if self.bindings.owner_locals.contains(name)
            || self.bindings.single_subclass_locals.contains(name)
        {
            return PyExprKind::OwnerInstance;
        }
        if self.bindings.ambiguous_locals.contains(name) {
            return PyExprKind::Unknown;
        }
        if self.bindings.other_classes.contains(name) || PY_KNOWN_BUILTIN_TYPES.contains(&name) {
            return PyExprKind::OtherValue;
        }
        PyExprKind::Unknown
    }

    fn enclosing_self_type(&self, at: tree_sitter::Node<'_>) -> PyExprKind {
        let mut cur = at.parent();
        while let Some(anc) = cur {
            if anc.kind() == "class_definition" {
                if self.is_target_owner_node(anc)
                    || anc
                        .child_by_field_name("name")
                        .is_some_and(|n| self.is_single_subclass_name(node_text(n, self.text)))
                {
                    return PyExprKind::OwnerInstance;
                }
                if anc
                    .child_by_field_name("name")
                    .is_some_and(|n| self.is_known_subclass_name(node_text(n, self.text)))
                {
                    return PyExprKind::Unknown;
                }
                return PyExprKind::OtherValue;
            }
            cur = anc.parent();
        }
        PyExprKind::Unknown
    }

    /// Resolves `self.<attr>` (and `cls.<attr>` for class-body attributes when
    /// `class_only` is true) inside a method of enclosing class `class_node`.
    fn of_self_attr(
        &self,
        class_node: tree_sitter::Node<'_>,
        attr: &str,
        class_only: bool,
        depth: usize,
    ) -> PyExprKind {
        let Some(body) = class_node.child_by_field_name("body") else {
            return PyExprKind::Unknown;
        };
        // 1. Class-level annotations (`svc: OrderService` or `svc: OrderService = ...`).
        let mut init_fn = None;
        for stmt in ts_named_children(body) {
            let item = if stmt.kind() == "decorated_definition" {
                stmt.child_by_field_name("definition").unwrap_or(stmt)
            } else {
                stmt
            };
            if item.kind() == "expression_statement"
                && let Some(assign) = item.named_child(0).filter(|c| c.kind() == "assignment")
                && assign
                    .child_by_field_name("left")
                    .is_some_and(|l| l.kind() == "identifier" && node_text(l, self.text) == attr)
            {
                if let Some(ty) = assign.child_by_field_name("type") {
                    return self.of_type(ty, assign, depth + 1);
                }
                if let Some(rhs) = assign.child_by_field_name("right") {
                    return self.of_expr(rhs, depth + 1);
                }
            }
            if !class_only
                && item.kind() == "function_definition"
                && item
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == "__init__")
            {
                init_fn = Some(item);
            }
        }
        // 2. Assignments to `self.<attr>` in `__init__`.
        if let Some(init) = init_fn
            && let Some(self_name) = py_first_param_name(init, self.text)
            && let Some(init_body) = init.child_by_field_name("body")
        {
            let mut assigned: Option<PyExprKind> = None;
            let mut conflict = false;
            for stmt in ts_named_children(init_body) {
                if stmt.kind() == "expression_statement"
                    && let Some(assign) = stmt.named_child(0).filter(|c| c.kind() == "assignment")
                    && let Some(left) = assign.child_by_field_name("left")
                    && left.kind() == "attribute"
                    && left.child_by_field_name("object").is_some_and(|o| {
                        o.kind() == "identifier" && node_text(o, self.text) == self_name
                    })
                    && left
                        .child_by_field_name("attribute")
                        .is_some_and(|a| node_text(a, self.text) == attr)
                {
                    let kind = if let Some(ty) = assign.child_by_field_name("type") {
                        self.of_type(ty, assign, depth + 1)
                    } else if let Some(rhs) = assign.child_by_field_name("right") {
                        self.of_expr(rhs, depth + 1)
                    } else {
                        PyExprKind::Unknown
                    };
                    if let Some(prev) = assigned {
                        if prev != kind {
                            conflict = true;
                        }
                    } else {
                        assigned = Some(kind);
                    }
                }
            }
            if !conflict && let Some(kind) = assigned {
                return kind;
            }
        }
        PyExprKind::Unknown
    }

    fn stmt_assigns_name(&self, stmt: tree_sitter::Node<'_>, name: &str) -> bool {
        let mut found = false;
        let mut cursor = stmt.walk();
        'walk: loop {
            let node = cursor.node();
            match node.kind() {
                "assignment" => {
                    if let Some(left) = node.child_by_field_name("left") {
                        let mut idents = Vec::new();
                        collect_py_pattern_idents(left, self.text, &mut idents);
                        if idents.contains(&name) {
                            found = true;
                            break;
                        }
                    }
                }
                "for_statement" => {
                    if let Some(left) = node.child_by_field_name("left") {
                        let mut idents = Vec::new();
                        collect_py_pattern_idents(left, self.text, &mut idents);
                        if idents.contains(&name) {
                            found = true;
                            break;
                        }
                    }
                }
                "as_pattern_target" => {
                    if node_text(node, self.text) == name {
                        found = true;
                        break;
                    }
                }
                "function_definition" | "class_definition" => {
                    if node
                        .child_by_field_name("name")
                        .is_some_and(|n| node_text(n, self.text) == name)
                    {
                        found = true;
                        break;
                    }
                    // Do not descend into nested def/class bodies.
                    while !cursor.goto_next_sibling() {
                        if !cursor.goto_parent() || cursor.node().id() == stmt.id() {
                            break 'walk;
                        }
                    }
                    continue;
                }
                _ => {}
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() || cursor.node().id() == stmt.id() {
                    break 'walk;
                }
            }
        }
        found
    }

    fn of_stmt_binding(
        &self,
        stmt: tree_sitter::Node<'_>,
        name: &str,
        depth: usize,
    ) -> Option<PyExprKind> {
        let item = if stmt.kind() == "decorated_definition" {
            stmt.child_by_field_name("definition").unwrap_or(stmt)
        } else {
            stmt
        };
        match item.kind() {
            "expression_statement" => {
                let assign = item.named_child(0).filter(|c| c.kind() == "assignment")?;
                let left = assign.child_by_field_name("left")?;
                if left.kind() == "identifier" && node_text(left, self.text) == name {
                    if let Some(ty) = assign.child_by_field_name("type") {
                        return Some(self.of_type(ty, assign, depth + 1));
                    }
                    return Some(
                        assign
                            .child_by_field_name("right")
                            .map_or(PyExprKind::Unknown, |r| self.of_expr(r, depth + 1)),
                    );
                }
                let mut idents = Vec::new();
                collect_py_pattern_idents(left, self.text, &mut idents);
                if idents.contains(&name) {
                    return Some(PyExprKind::Unknown);
                }
                None
            }
            "class_definition" => {
                if item
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == name)
                {
                    if self.is_target_owner_node(item) || self.is_single_subclass_name(name) {
                        return Some(PyExprKind::OwnerClass);
                    }
                    if self.is_known_subclass_name(name) {
                        return Some(PyExprKind::Unknown);
                    }
                    return Some(PyExprKind::OtherClass);
                }
                None
            }
            "function_definition" => {
                if item
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == name)
                {
                    return Some(PyExprKind::OtherValue);
                }
                None
            }
            _ => {
                if self.stmt_assigns_name(item, name) {
                    Some(PyExprKind::Unknown)
                } else {
                    None
                }
            }
        }
    }

    /// Checks whether `ident` names the `self` or `cls` receiver parameter of an
    /// enclosing method on a class, returning `(class_node, is_classmethod)`.
    fn method_self_class<'t>(
        &self,
        ident: tree_sitter::Node<'t>,
    ) -> Option<(tree_sitter::Node<'t>, bool)> {
        let name = node_text(ident, self.text);
        let mut cur = ident.parent();
        while let Some(anc) = cur {
            if anc.kind() == "function_definition" {
                let first_param = py_first_param_name(anc, self.text);
                // If an inner function binds `name` as a parameter, check if it's a method.
                let binds_param = anc.child_by_field_name("parameters").is_some_and(|p| {
                    let mut idents = Vec::new();
                    collect_py_pattern_idents(p, self.text, &mut idents);
                    idents.contains(&name)
                });
                if binds_param {
                    let class_body = py_enclosing_class_body(anc)?;
                    let class_node = class_body
                        .parent()
                        .filter(|p| p.kind() == "class_definition")?;
                    if first_param != Some(name) {
                        return None;
                    }
                    let decorators = py_func_decorators(anc, self.text);
                    if decorators.iter().any(|d| d.ends_with("staticmethod")) {
                        return None;
                    }
                    let is_classmethod = decorators.iter().any(|d| d.ends_with("classmethod"));
                    return Some((class_node, is_classmethod));
                }
            }
            cur = anc.parent();
        }
        None
    }

    fn of_ident(&self, ident: tree_sitter::Node<'_>, depth: usize) -> PyExprKind {
        if depth > 8 {
            return PyExprKind::Unknown;
        }
        let name = node_text(ident, self.text);
        let mut child = ident;
        let mut cur = ident.parent();
        while let Some(anc) = cur {
            match anc.kind() {
                "block" | "module" => {
                    let mut prev = child.prev_named_sibling();
                    while let Some(stmt) = prev {
                        if let Some(found) = self.of_stmt_binding(stmt, name, depth) {
                            return found;
                        }
                        prev = stmt.prev_named_sibling();
                    }
                }
                "for_statement" => {
                    if let Some(left) = anc.child_by_field_name("left")
                        && left != child
                    {
                        let mut idents = Vec::new();
                        collect_py_pattern_idents(left, self.text, &mut idents);
                        if idents.contains(&name) {
                            return PyExprKind::Unknown;
                        }
                    }
                }
                "function_definition" => {
                    if let Some(params) = anc.child_by_field_name("parameters")
                        && params != child
                    {
                        let mut is_first = true;
                        for param in ts_named_children(params) {
                            let param_first = is_first;
                            is_first = false;
                            let (pname, ptype) = match param.kind() {
                                "identifier" => (Some(node_text(param, self.text)), None),
                                "typed_parameter" => (
                                    param.named_child(0).map(|n| node_text(n, self.text)),
                                    param.child_by_field_name("type"),
                                ),
                                "default_parameter" => (
                                    param
                                        .child_by_field_name("name")
                                        .map(|n| node_text(n, self.text)),
                                    None,
                                ),
                                "typed_default_parameter" => (
                                    param
                                        .child_by_field_name("name")
                                        .map(|n| node_text(n, self.text)),
                                    param.child_by_field_name("type"),
                                ),
                                _ => {
                                    let mut idents = Vec::new();
                                    collect_py_pattern_idents(param, self.text, &mut idents);
                                    if idents.contains(&name) {
                                        return PyExprKind::Unknown;
                                    }
                                    (None, None)
                                }
                            };
                            if pname != Some(name) {
                                continue;
                            }
                            if let Some(ty) = ptype {
                                return self.of_type(ty, param, depth + 1);
                            }
                            if param_first
                                && let Some(class_body) = py_enclosing_class_body(anc)
                                && let Some(class_node) = class_body
                                    .parent()
                                    .filter(|p| p.kind() == "class_definition")
                            {
                                let decorators = py_func_decorators(anc, self.text);
                                if !decorators.iter().any(|d| d.ends_with("staticmethod")) {
                                    let is_cls =
                                        decorators.iter().any(|d| d.ends_with("classmethod"));
                                    if self.is_target_owner_node(class_node)
                                        || class_node.child_by_field_name("name").is_some_and(|n| {
                                            self.is_single_subclass_name(node_text(n, self.text))
                                        })
                                    {
                                        return if is_cls {
                                            PyExprKind::OwnerClass
                                        } else {
                                            PyExprKind::OwnerInstance
                                        };
                                    }
                                    if class_node.child_by_field_name("name").is_some_and(|n| {
                                        self.is_known_subclass_name(node_text(n, self.text))
                                    }) {
                                        return PyExprKind::Unknown;
                                    }
                                    return if is_cls {
                                        PyExprKind::OtherClass
                                    } else {
                                        PyExprKind::OtherValue
                                    };
                                }
                            }
                            return PyExprKind::Unknown;
                        }
                    }
                }
                "lambda" => {
                    if let Some(params) = anc.child_by_field_name("parameters")
                        && params != child
                    {
                        let mut idents = Vec::new();
                        collect_py_pattern_idents(params, self.text, &mut idents);
                        if idents.contains(&name) {
                            return PyExprKind::Unknown;
                        }
                    }
                }
                _ => {}
            }
            child = anc;
            cur = anc.parent();
        }
        // Top-level classes/functions declared after use in this module.
        for stmt in ts_named_children(self.root) {
            let item = if stmt.kind() == "decorated_definition" {
                stmt.child_by_field_name("definition").unwrap_or(stmt)
            } else {
                stmt
            };
            if item.kind() == "class_definition"
                && item
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == name)
            {
                if self.is_target_owner_node(item) || self.is_single_subclass_name(name) {
                    return PyExprKind::OwnerClass;
                }
                if self.is_known_subclass_name(name) {
                    return PyExprKind::Unknown;
                }
                return PyExprKind::OtherClass;
            }
        }
        if self.bindings.owner_locals.contains(name)
            || self.bindings.single_subclass_locals.contains(name)
        {
            return PyExprKind::OwnerClass;
        }
        if self.bindings.other_classes.contains(name) || PY_KNOWN_BUILTIN_TYPES.contains(&name) {
            return PyExprKind::OtherClass;
        }
        if self.bindings.owner_namespaces.contains(name)
            || self.bindings.other_modules.contains(name)
        {
            return PyExprKind::OtherValue;
        }
        if self.bindings.ambiguous_locals.contains(name) {
            return PyExprKind::Unknown;
        }
        PyExprKind::Unknown
    }

    fn local_function_return_type(
        &self,
        fn_name: &str,
        at: tree_sitter::Node<'_>,
        depth: usize,
    ) -> Option<PyExprKind> {
        for stmt in ts_named_children(self.root) {
            let item = if stmt.kind() == "decorated_definition" {
                stmt.child_by_field_name("definition").unwrap_or(stmt)
            } else {
                stmt
            };
            if item.kind() == "function_definition"
                && item
                    .child_by_field_name("name")
                    .is_some_and(|n| node_text(n, self.text) == fn_name)
            {
                return item
                    .child_by_field_name("return_type")
                    .map(|rt| self.of_type(rt, at, depth + 1));
            }
        }
        None
    }

    fn of_expr(&self, expr: tree_sitter::Node<'_>, depth: usize) -> PyExprKind {
        if depth > 8 {
            return PyExprKind::Unknown;
        }
        match expr.kind() {
            "string"
            | "concatenated_string"
            | "integer"
            | "float"
            | "true"
            | "false"
            | "none"
            | "list"
            | "dictionary"
            | "set"
            | "tuple"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression"
            | "lambda" => PyExprKind::OtherValue,
            "parenthesized_expression" => expr
                .named_child(0)
                .map_or(PyExprKind::Unknown, |inner| self.of_expr(inner, depth + 1)),
            "identifier" => self.of_ident(expr, depth + 1),
            "attribute" => {
                let Some(obj) = expr.child_by_field_name("object") else {
                    return PyExprKind::Unknown;
                };
                let Some(attr) = expr.child_by_field_name("attribute") else {
                    return PyExprKind::Unknown;
                };
                let attr_name = node_text(attr, self.text);
                if obj.kind() == "identifier" {
                    let obj_name = node_text(obj, self.text);
                    if let Some((cls, is_cls)) = self.method_self_class(obj) {
                        return self.of_self_attr(cls, attr_name, is_cls, depth + 1);
                    }
                    if self.bindings.owner_namespaces.contains(obj_name)
                        && attr_name == self.facts.owner
                    {
                        return PyExprKind::OwnerClass;
                    }
                    if self
                        .bindings
                        .single_subclass_modules
                        .get(obj_name)
                        .is_some_and(|set| set.contains(attr_name))
                    {
                        return PyExprKind::OwnerClass;
                    }
                    if self
                        .bindings
                        .multi_subclass_modules
                        .get(obj_name)
                        .is_some_and(|set| set.contains(attr_name))
                    {
                        return PyExprKind::Unknown;
                    }
                    if self.bindings.other_modules.contains(obj_name)
                        && self
                            .facts
                            .declared_classes
                            .iter()
                            .any(|(_, c)| c == attr_name && c != &self.facts.owner)
                        && !self.facts.subclasses.iter().any(|(_, c)| c == attr_name)
                    {
                        return PyExprKind::OtherClass;
                    }
                }
                PyExprKind::Unknown
            }
            "call" => {
                let Some(func) = expr.child_by_field_name("function") else {
                    return PyExprKind::Unknown;
                };
                if func.kind() == "identifier" {
                    let fname = node_text(func, self.text);
                    if fname == "super" {
                        let args = expr
                            .child_by_field_name("arguments")
                            .map(ts_named_children)
                            .unwrap_or_default();
                        let mut cur = expr.parent();
                        while let Some(anc) = cur {
                            if anc.kind() == "class_definition" {
                                let cls_name = anc
                                    .child_by_field_name("name")
                                    .map(|n| node_text(n, self.text));
                                let valid_super_args = args.is_empty()
                                    || (args.len() == 2
                                        && args[0].kind() == "identifier"
                                        && cls_name
                                            .is_some_and(|n| node_text(args[0], self.text) == n));
                                if !valid_super_args {
                                    return PyExprKind::Unknown;
                                }
                                let non_object: Vec<_> = py_class_base_specs(anc, self.text)
                                    .into_iter()
                                    .filter(|&(m, n)| !(m.is_none() && n == "object"))
                                    .collect();
                                let classified: Vec<PyBaseKind> = non_object
                                    .iter()
                                    .map(|&(m, n)| {
                                        py_classify_base_spec(
                                            self.file,
                                            m,
                                            n,
                                            self.facts,
                                            &self.bindings,
                                        )
                                    })
                                    .collect();
                                if classified.as_slice() == [PyBaseKind::OwnerOrSingleSub] {
                                    return PyExprKind::OwnerInstance;
                                }
                                if classified.iter().any(|k| {
                                    matches!(
                                        k,
                                        PyBaseKind::OwnerOrSingleSub
                                            | PyBaseKind::MultiOrAmbiguousSub
                                            | PyBaseKind::Unknown
                                    )
                                }) {
                                    return PyExprKind::Unknown;
                                }
                                return PyExprKind::OtherValue;
                            }
                            cur = anc.parent();
                        }
                        return PyExprKind::Unknown;
                    }
                    if let Some(ret) = self.local_function_return_type(fname, expr, depth + 1) {
                        return ret;
                    }
                }
                match self.of_expr(func, depth + 1) {
                    PyExprKind::OwnerClass => PyExprKind::OwnerInstance,
                    PyExprKind::OtherClass => PyExprKind::OtherValue,
                    _ => PyExprKind::Unknown,
                }
            }
            _ => PyExprKind::Unknown,
        }
    }
}

/// Spans of a Python class member rename in one file: renames ONLY the member
/// definition on the target owner class and attribute accesses whose receiver is
/// proven to hold that class (or an instance of it), leaving unrelated classes and
/// objects untouched and failing closed on ambiguous untyped receivers.
fn py_member_spans(
    tree: &tree_sitter::Tree,
    text: &str,
    ctx: &PolyglotRenameCtx<'_>,
    facts: &PyMemberFacts,
) -> Result<Vec<(Range<usize>, Option<String>)>> {
    let env = PolyglotImportEnv {
        go_import_path: None,
        ts_config: None,
        index: ctx.index,
    };
    let bindings = py_collect_file_bindings(tree, text, ctx.file, facts, env);
    let receivers = PyReceivers {
        text,
        file: ctx.file,
        facts,
        bindings,
        root: tree.root_node(),
    };
    let mut spans: Vec<(Range<usize>, Option<String>)> = Vec::new();
    let mut error: Option<anyhow::Error> = None;

    walk_nodes(tree, |node| {
        if error.is_some() || node.kind().contains("comment") {
            return false;
        }
        if node.kind() != "identifier" || node_text(node, text) != ctx.old_name {
            return true;
        }
        let Some(parent) = node.parent() else {
            return true;
        };
        match parent.kind() {
            "function_definition" if parent.child_by_field_name("name") == Some(node) => {
                if let Some(class_body) = py_enclosing_class_body(parent)
                    && let Some(class_node) = class_body
                        .parent()
                        .filter(|p| p.kind() == "class_definition")
                    && receivers.is_target_owner_node(class_node)
                {
                    spans.push((node.byte_range(), None));
                }
            }
            "assignment"
                if parent.child_by_field_name("left") == Some(node)
                    && matches!(ctx.def_kind, "field" | "property" | "variable") =>
            {
                if let Some(class_body) = py_enclosing_class_body(parent)
                    && let Some(class_node) = class_body
                        .parent()
                        .filter(|p| p.kind() == "class_definition")
                    && receivers.is_target_owner_node(class_node)
                {
                    spans.push((node.byte_range(), None));
                }
            }
            "attribute" if parent.child_by_field_name("attribute") == Some(node) => {
                let obj = parent.child_by_field_name("object");
                let held = obj.map_or(PyExprKind::Unknown, |o| receivers.of_expr(o, 0));
                if held.is_owner() {
                    spans.push((node.byte_range(), None));
                } else if !held.is_other() {
                    let line = syntax_check::line_column(text, node.start_byte()).0;
                    let obj_text = obj.map_or("", |o| node_text(o, text));
                    error = Some(anyhow::anyhow!(
                        "cannot tell whether `{obj_text}.{}` at {}:{line} accesses `{}.{}`: the type of `{obj_text}` is unknown; add a type annotation or rename that access by hand",
                        ctx.old_name,
                        ctx.file,
                        facts.owner,
                        ctx.old_name,
                    ));
                }
            }
            _ => {}
        }
        true
    });

    if let Some(err) = error {
        return Err(err);
    }
    spans.sort_by_key(|(r, _)| (r.start, r.end));
    spans.dedup_by(|a, b| a.0 == b.0);
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::tests::test_workspace;

    #[test]
    fn rename_rust_multifile_updates_definition_and_caller_preserving_strings_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            "pub mod math;\npub mod caller;\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/math.rs"),
            concat!(
                "/// old_fn doc comment stays untouched\n",
                "pub fn old_fn(x: i32) -> i32 {\n",
                "    // old_fn inline comment\n",
                "    let label = \"old_fn\";\n",
                "    let old_fn_helper = x + 1;\n",
                "    label.len() as i32 + old_fn_helper\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("src/caller.rs"),
            concat!(
                "use crate::math::old_fn;\n\n",
                "// old_fn should not change in comment\n",
                "pub fn run(n: i32) -> (&'static str, i32) {\n",
                "    let my_old_fn_2 = old_fn(n);\n",
                "    (\"old_fn\", my_old_fn_2)\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(&ws, &index, "old_fn", "compute_score", None, true).unwrap();
        assert_eq!(plan.files.len(), 2);
        assert_eq!(plan.total_replacements(), 3);

        let preview = render_rename_plan(&plan, true);
        assert!(preview.contains("[rename dry-run]"), "{preview}");
        assert!(preview.contains("src/math.rs · rev "), "{preview}");
        assert!(preview.contains("src/caller.rs · rev "), "{preview}");
        assert!(preview.contains("L2:"), "{preview}");
        assert!(preview.contains("L5:"), "{preview}");

        let report = apply_symbol_rename(&ws, &plan).unwrap();
        assert_eq!(report.files.len(), 2);
        assert_eq!(report.total_replacements, 3);

        let math = fs::read_to_string(dir.path().join("src/math.rs")).unwrap();
        let caller = fs::read_to_string(dir.path().join("src/caller.rs")).unwrap();
        assert!(
            math.contains("pub fn compute_score(x: i32) -> i32"),
            "{math}"
        );
        assert!(
            math.contains("/// old_fn doc comment stays untouched"),
            "{math}"
        );
        assert!(math.contains("// old_fn inline comment"), "{math}");
        assert!(math.contains("let label = \"old_fn\";"), "{math}");
        assert!(math.contains("let old_fn_helper = x + 1;"), "{math}");

        assert!(
            caller.contains("use crate::math::compute_score;"),
            "{caller}"
        );
        assert!(
            caller.contains("let my_old_fn_2 = compute_score(n);"),
            "{caller}"
        );
        assert!(
            caller.contains("// old_fn should not change in comment"),
            "{caller}"
        );
        assert!(caller.contains("(\"old_fn\", my_old_fn_2)"), "{caller}");

        assert_eq!(
            syntax_check::judge(&ws.root, "src/math.rs", None, &math, &[], false),
            Some(Verdict::Clean)
        );
        assert_eq!(
            syntax_check::judge(&ws.root, "src/caller.rs", None, &caller, &[], false),
            Some(Verdict::Clean)
        );
    }

    #[test]
    fn rename_polyglot_typescript_and_python_multifile_ast_safe() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("pkg")).unwrap();

        fs::write(
            dir.path().join("src/math.ts"),
            concat!(
                "// calcTotal comment\n",
                "export function calcTotal(a: number, b: number): number {\n",
                "  const tag = \"calcTotal\";\n",
                "  const calcTotal_v2 = a + b;\n",
                "  return tag.length + calcTotal_v2;\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("src/app.ts"),
            concat!(
                "import { calcTotal } from \"./math\";\n\n",
                "export function run(): string {\n",
                "  /* calcTotal block comment */\n",
                "  const my_calcTotal_2 = calcTotal(2, 3);\n",
                "  return `calcTotal=${my_calcTotal_2}`;\n",
                "}\n",
            ),
        )
        .unwrap();

        fs::write(
            dir.path().join("pkg/util.py"),
            concat!(
                "# fetch_user comment\n",
                "def fetch_user(uid: int) -> str:\n",
                "    \"\"\"fetch_user docstring\"\"\"\n",
                "    label = \"fetch_user\"\n",
                "    fetch_user_cache = str(uid)\n",
                "    return label + fetch_user_cache\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("pkg/service.py"),
            concat!(
                "from pkg.util import fetch_user\n\n",
                "def handle(uid: int) -> str:\n",
                "    # fetch_user note\n",
                "    my_fetch_user_2 = fetch_user(uid)\n",
                "    return f\"fetch_user:{my_fetch_user_2}\"\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();

        let ts_plan =
            plan_symbol_rename(&ws, &index, "calcTotal", "sumValues", None, true).unwrap();
        assert_eq!(ts_plan.files.len(), 2);
        assert_eq!(ts_plan.total_replacements(), 3);
        let ts_report = apply_symbol_rename(&ws, &ts_plan).unwrap();
        assert_eq!(ts_report.total_replacements, 3);

        let ts_math = fs::read_to_string(dir.path().join("src/math.ts")).unwrap();
        let ts_app = fs::read_to_string(dir.path().join("src/app.ts")).unwrap();
        assert!(ts_math.contains("export function sumValues("), "{ts_math}");
        assert!(ts_math.contains("// calcTotal comment"), "{ts_math}");
        assert!(ts_math.contains("const tag = \"calcTotal\";"), "{ts_math}");
        assert!(ts_math.contains("const calcTotal_v2 = a + b;"), "{ts_math}");
        assert!(
            ts_app.contains("import { sumValues } from \"./math\";"),
            "{ts_app}"
        );
        assert!(
            ts_app.contains("const my_calcTotal_2 = sumValues(2, 3);"),
            "{ts_app}"
        );
        assert!(ts_app.contains("/* calcTotal block comment */"), "{ts_app}");
        assert!(ts_app.contains("`calcTotal=${my_calcTotal_2}`"), "{ts_app}");

        let py_plan =
            plan_symbol_rename(&ws, &index, "fetch_user", "load_account", None, true).unwrap();
        assert_eq!(py_plan.files.len(), 2);
        assert_eq!(py_plan.total_replacements(), 3);
        let py_report = apply_symbol_rename(&ws, &py_plan).unwrap();
        assert_eq!(py_report.total_replacements, 3);

        let py_util = fs::read_to_string(dir.path().join("pkg/util.py")).unwrap();
        let py_service = fs::read_to_string(dir.path().join("pkg/service.py")).unwrap();
        assert!(
            py_util.contains("def load_account(uid: int) -> str:"),
            "{py_util}"
        );
        assert!(py_util.contains("# fetch_user comment"), "{py_util}");
        assert!(
            py_util.contains("\"\"\"fetch_user docstring\"\"\""),
            "{py_util}"
        );
        assert!(py_util.contains("label = \"fetch_user\""), "{py_util}");
        assert!(py_util.contains("fetch_user_cache = str(uid)"), "{py_util}");
        assert!(
            py_service.contains("from pkg.util import load_account"),
            "{py_service}"
        );
        assert!(
            py_service.contains("my_fetch_user_2 = load_account(uid)"),
            "{py_service}"
        );
        assert!(py_service.contains("# fetch_user note"), "{py_service}");
        assert!(
            py_service.contains("f\"fetch_user:{my_fetch_user_2}\""),
            "{py_service}"
        );
    }

    #[test]
    fn rename_rejects_ambiguous_invalid_identifier_keyword_and_collision_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let lib_src = "pub mod a;\npub mod b;\n";
        let a_src = "pub fn dup() -> i32 { 1 }\npub fn taken_name() -> i32 { 2 }\n";
        let b_src = "pub fn dup() -> i32 { 3 }\n";
        let py_src = "def py_worker():\n    return 1\n";
        fs::write(dir.path().join("src/lib.rs"), lib_src).unwrap();
        fs::write(dir.path().join("src/a.rs"), a_src).unwrap();
        fs::write(dir.path().join("src/b.rs"), b_src).unwrap();
        fs::write(dir.path().join("worker.py"), py_src).unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();

        let ambiguous = plan_symbol_rename(&ws, &index, "dup", "unique_fn", None, true)
            .unwrap_err()
            .to_string();
        assert!(ambiguous.contains("ambiguous"), "{ambiguous}");
        assert!(ambiguous.contains("demo::a::dup"), "{ambiguous}");
        assert!(ambiguous.contains("demo::b::dup"), "{ambiguous}");

        for bad in ["", "123bad", "bad name", "bad-name", "fn", "struct", "_"] {
            let err = plan_symbol_rename(&ws, &index, "a::dup", bad, None, true)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("invalid") || err.contains("empty") || err.contains("keyword"),
                "expected identifier error for `{bad}`, got: {err}"
            );
        }

        let py_kw = plan_symbol_rename(&ws, &index, "py_worker", "def", None, true)
            .unwrap_err()
            .to_string();
        assert!(py_kw.contains("keyword"), "{py_kw}");

        let collision = plan_symbol_rename(&ws, &index, "a::dup", "taken_name", None, true)
            .unwrap_err()
            .to_string();
        assert!(collision.contains("collision"), "{collision}");

        // Every file must remain byte-for-byte untouched.
        assert_eq!(
            fs::read_to_string(dir.path().join("src/lib.rs")).unwrap(),
            lib_src
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/a.rs")).unwrap(),
            a_src
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/b.rs")).unwrap(),
            b_src
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("worker.py")).unwrap(),
            py_src
        );
    }

    #[test]
    fn rename_aborts_atomically_on_stale_concurrent_edit_leaving_all_files_untouched() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            "pub mod math;\npub mod caller;\n",
        )
        .unwrap();
        let math_orig = "pub fn old_fn(x: i32) -> i32 {\n    x + 1\n}\n";
        let caller_orig = "use crate::math::old_fn;\n\npub fn run() -> i32 {\n    old_fn(5)\n}\n";
        fs::write(dir.path().join("src/math.rs"), math_orig).unwrap();
        fs::write(dir.path().join("src/caller.rs"), caller_orig).unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(&ws, &index, "old_fn", "new_fn", None, true).unwrap();
        assert_eq!(plan.files.len(), 2);

        // Simulate a concurrent edit to the second planned file after planning.
        let caller_concurrent = format!("{caller_orig}// concurrent edit\n");
        fs::write(dir.path().join("src/caller.rs"), &caller_concurrent).unwrap();

        let err = apply_symbol_rename(&ws, &plan).unwrap_err().to_string();
        assert!(err.contains("stale revision"), "{err}");

        // Atomic guarantee: NEITHER file was modified by apply_symbol_rename.
        assert_eq!(
            fs::read_to_string(dir.path().join("src/math.rs")).unwrap(),
            math_orig
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/caller.rs")).unwrap(),
            caller_concurrent
        );
    }

    #[test]
    fn rename_rust_ast_roles_preserve_paths_attrs_fields_locals_and_raw_keywords() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            concat!(
                "pub mod foo;\n",
                "pub mod inline;\n",
                "pub mod raw;\n",
                "pub mod caller;\n",
                "pub mod api;\n",
                "pub mod reexport_user;\n",
                "pub use api::foo as _unused_alias;\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("src/foo.rs"),
            concat!(
                "#[inline]\n",
                "pub fn foo(x: i32) -> i32 {\n",
                "    x + 1\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(dir.path().join("src/api.rs"), "pub use crate::foo::foo;\n").unwrap();
        fs::write(
            dir.path().join("src/reexport_user.rs"),
            concat!(
                "use crate::api::foo;\n\n",
                "pub fn via_reexport() -> i32 {\n",
                "    foo(9)\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("src/caller.rs"),
            concat!(
                "use crate::foo::foo;\n\n",
                "pub struct Holder {\n",
                "    pub foo: i32,\n",
                "}\n\n",
                "impl Holder {\n",
                "    pub fn foo(&self) -> i32 { self.foo }\n",
                "}\n\n",
                "pub fn call_all(h: Holder) -> i32 {\n",
                "    let direct = crate::foo::foo(1) + foo(2);\n",
                "    let made = Holder { foo: direct };\n",
                "    let shadowed = {\n",
                "        let foo = 10;\n",
                "        foo + made.foo + h.foo()\n",
                "    };\n",
                "    shadowed\n",
                "}\n\n",
                "pub fn with_param(foo: i32) -> i32 {\n",
                "    match Some(foo) {\n",
                "        Some(foo) => foo,\n",
                "        None => foo,\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("src/inline.rs"),
            concat!(
                "#[inline]\n",
                "pub fn inline() -> i32 {\n",
                "    1\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("src/raw.rs"),
            concat!(
                "pub type Alias = i32;\n",
                "pub fn r#type() -> Alias {\n",
                "    42\n",
                "}\n",
                "pub fn call_raw() -> Alias {\n",
                "    r#type()\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();

        // 1. Rename `demo::foo::foo` -> `bar`: preserves `crate::foo::`, struct field, method, and shadowed locals,
        //    AND transitively discovers `src/api.rs` (`pub use`) and `src/reexport_user.rs`!
        let plan = plan_symbol_rename(&ws, &index, "demo::foo::foo", "bar", None, true).unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let caller = fs::read_to_string(dir.path().join("src/caller.rs")).unwrap();
        assert!(caller.contains("use crate::foo::bar;"), "{caller}");
        assert!(
            caller.contains("let direct = crate::foo::bar(1) + bar(2);"),
            "{caller}"
        );
        assert!(caller.contains("pub foo: i32,"), "{caller}");
        assert!(
            caller.contains("pub fn foo(&self) -> i32 { self.foo }"),
            "{caller}"
        );
        assert!(
            caller.contains("let made = Holder { foo: direct };"),
            "{caller}"
        );
        assert!(caller.contains("let foo = 10;"), "{caller}");
        assert!(caller.contains("foo + made.foo + h.foo()"), "{caller}");
        assert!(
            caller.contains("pub fn with_param(foo: i32) -> i32"),
            "{caller}"
        );
        assert!(caller.contains("Some(foo) => foo,"), "{caller}");
        assert!(caller.contains("None => foo,"), "{caller}");

        let api = fs::read_to_string(dir.path().join("src/api.rs")).unwrap();
        let reexport_user = fs::read_to_string(dir.path().join("src/reexport_user.rs")).unwrap();
        assert!(api.contains("pub use crate::foo::bar;"), "{api}");
        assert!(
            reexport_user.contains("use crate::api::bar;"),
            "{reexport_user}"
        );
        assert!(reexport_user.contains("bar(9)"), "{reexport_user}");

        // 2. Rename `demo::inline::inline` -> `fast_path`: attribute `#[inline]` MUST remain intact.
        let index = Index::open(&ws).unwrap();
        let plan_inline =
            plan_symbol_rename(&ws, &index, "demo::inline::inline", "fast_path", None, true)
                .unwrap();
        apply_symbol_rename(&ws, &plan_inline).unwrap();
        let inline_src = fs::read_to_string(dir.path().join("src/inline.rs")).unwrap();
        assert!(
            inline_src.contains("#[inline]\npub fn fast_path()"),
            "{inline_src}"
        );

        // 3. Rename raw identifier `demo::raw::type` (`pub fn r#type`) -> `kind_fn`:
        //    bare `pub type Alias = i32;` MUST remain untouched.
        let index = Index::open(&ws).unwrap();
        let plan_raw =
            plan_symbol_rename(&ws, &index, "demo::raw::type", "kind_fn", None, true).unwrap();
        apply_symbol_rename(&ws, &plan_raw).unwrap();
        let raw_src = fs::read_to_string(dir.path().join("src/raw.rs")).unwrap();
        assert!(raw_src.contains("pub type Alias = i32;"), "{raw_src}");
        assert!(raw_src.contains("pub fn kind_fn() -> Alias"), "{raw_src}");
        assert!(raw_src.contains("kind_fn()"), "{raw_src}");
    }

    #[test]
    fn rename_polyglot_ast_roles_shorthand_kwargs_php_vue_and_syntax_rejection() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("web")).unwrap();
        fs::create_dir_all(dir.path().join("py")).unwrap();
        fs::create_dir_all(dir.path().join("php")).unwrap();
        fs::create_dir_all(dir.path().join("mobile")).unwrap();

        // TypeScript: namespace import + shorthand object literal + unrelated property/key + unrelated importer.
        fs::write(
            dir.path().join("web/math.ts"),
            "export function calcTotal(a: number): number { return a + 1; }\nexport function other(): number { return 0; }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("web/app.ts"),
            concat!(
                "import { calcTotal } from \"./math\";\n",
                "import * as mathNs from \"./math\";\n",
                "const cfg = { calcTotal: 99 };\n",
                "export const api = { calcTotal };\n",
                "export function run(x: number): number {\n",
                "  return calcTotal(x) + mathNs.calcTotal(x) + cfg.calcTotal;\n",
                "}\n",
            ),
        )
        .unwrap();
        let unrelated_ts_orig = concat!(
            "import { other } from \"./math\";\n",
            "export const cfg = { calcTotal: 42 };\n",
            "export function keep(): number { return other() + cfg.calcTotal; }\n",
        );
        fs::write(dir.path().join("web/unrelated.ts"), unrelated_ts_orig).unwrap();

        // Python: keyword arguments + default parameter names + shadowed body.
        fs::write(
            dir.path().join("py/util.py"),
            "def fetch_user(uid: int) -> int:\n    return uid + 1\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("py/service.py"),
            concat!(
                "from py.util import fetch_user\n\n",
                "def sink(**kw):\n",
                "    return kw\n\n",
                "def helper(fetch_user=None):\n",
                "    return fetch_user\n\n",
                "def run(uid: int):\n",
                "    sink(fetch_user=1, cb=fetch_user)\n",
                "    return fetch_user(uid)\n",
            ),
        )
        .unwrap();

        // PHP: `$score` variable must stay untouched when renaming `function score`.
        fs::write(
            dir.path().join("php/math.php"),
            "<?php\nfunction score($x) {\n    $score = $x + 1;\n    return $score;\n}\nfunction run() {\n    $score = score(5);\n    return $score;\n}\n",
        )
        .unwrap();

        // Dart & Swift keyword checks.
        fs::write(
            dir.path().join("mobile/calc.dart"),
            "int dartCalc(int x) {\n  return x + 1;\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("mobile/calc.swift"),
            "func swiftCalc(_ x: Int) -> Int {\n    return x + 1\n}\n",
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();

        // 1. TypeScript rename: expands `{ calcTotal }` -> `{ calcTotal: sumValues }`,
        //    renames `mathNs.calcTotal`, keeps `{ calcTotal: 99 }`, `cfg.calcTotal`, and `unrelated.ts`!
        let ts_plan =
            plan_symbol_rename(&ws, &index, "calcTotal", "sumValues", None, true).unwrap();
        assert!(
            !ts_plan.files.iter().any(|f| f.path == "web/unrelated.ts"),
            "unrelated importer should not be planned: {:?}",
            ts_plan.files
        );
        apply_symbol_rename(&ws, &ts_plan).unwrap();
        let app_after = fs::read_to_string(dir.path().join("web/app.ts")).unwrap();
        assert!(
            app_after.contains("const cfg = { calcTotal: 99 };"),
            "{app_after}"
        );
        assert!(
            app_after.contains("export const api = { calcTotal: sumValues };"),
            "{app_after}"
        );
        assert!(
            app_after.contains("return sumValues(x) + mathNs.sumValues(x) + cfg.calcTotal;"),
            "{app_after}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("web/unrelated.ts")).unwrap(),
            unrelated_ts_orig
        );

        // 2. Unrelated JS/TS shorthand destructuring shadows locally and does NOT abort
        //    renaming a top-level symbol; the destructured key and local use stay intact.
        fs::write(
            dir.path().join("web/destruct.ts"),
            "import { sumValues } from \"./math\";\nexport function unpack({ sumValues }: any) { return sumValues; }\nexport function callTop(x: number) { return sumValues(x); }\n",
        )
        .unwrap();
        let index = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(&ws, &index, "sumValues", "totalValue", None, true).unwrap();
        let destruct_plan = plan
            .files
            .iter()
            .find(|f| f.path == "web/destruct.ts")
            .expect("web/destruct.ts should be in rename plan");
        assert_eq!(
            destruct_plan.replacements.len(),
            2,
            "only import specifier and unshadowed top-level call should rename: {:?}",
            destruct_plan.replacements
        );
        assert!(
            destruct_plan.replacements.iter().all(|r| r.line != 2),
            "unrelated parameter destructuring on L2 must stay untouched: {:?}",
            destruct_plan.replacements
        );
        fs::remove_file(dir.path().join("web/destruct.ts")).unwrap();

        // 3. Vue template reference outside `<script>` fails closed with exact message.
        fs::write(
            dir.path().join("web/App.vue"),
            "<script setup lang=\"ts\">\nimport { sumValues } from \"./math\";\nconst v = sumValues(1);\n</script>\n<template>\n  <div>{{ sumValues(2) }}</div>\n</template>\n",
        )
        .unwrap();
        let index = Index::open(&ws).unwrap();
        let vue_err = plan_symbol_rename(&ws, &index, "sumValues", "totalValue", None, true)
            .unwrap_err()
            .to_string();
        assert!(
            vue_err.contains("template in web/App.vue references 'sumValues' outside <script>; update manually to avoid desync"),
            "{vue_err}"
        );
        fs::remove_file(dir.path().join("web/App.vue")).unwrap();

        // 4. Python kwargs & default params stay untouched while value/call sites rename.
        let index = Index::open(&ws).unwrap();
        let py_plan =
            plan_symbol_rename(&ws, &index, "fetch_user", "load_account", None, true).unwrap();
        apply_symbol_rename(&ws, &py_plan).unwrap();
        let py_service = fs::read_to_string(dir.path().join("py/service.py")).unwrap();
        assert!(
            py_service.contains("from py.util import load_account"),
            "{py_service}"
        );
        assert!(
            py_service.contains("def helper(fetch_user=None):\n    return fetch_user"),
            "{py_service}"
        );
        assert!(
            py_service.contains("sink(fetch_user=1, cb=load_account)"),
            "{py_service}"
        );
        assert!(
            py_service.contains("return load_account(uid)"),
            "{py_service}"
        );

        // 5. PHP `$score` stays untouched while `function score` and `score(5)` rename.
        let php_plan =
            plan_symbol_rename(&ws, &index, "score", "compute_points", None, true).unwrap();
        apply_symbol_rename(&ws, &php_plan).unwrap();
        let php_after = fs::read_to_string(dir.path().join("php/math.php")).unwrap();
        assert!(
            php_after.contains("function compute_points($x)"),
            "{php_after}"
        );
        assert!(php_after.contains("$score = $x + 1;"), "{php_after}");
        assert!(
            php_after.contains("$score = compute_points(5);"),
            "{php_after}"
        );

        // 6. Dart, Swift, JS/TS `async`, Elixir, Lua, Zig, SQL keywords are rejected.
        assert!(is_language_keyword("_", true, None));
        assert!(is_language_keyword(
            "async",
            false,
            Some(Grammar::TypeScript)
        ));
        assert!(is_language_keyword("final", false, Some(Grammar::Dart)));
        assert!(is_language_keyword("protocol", false, Some(Grammar::Swift)));
        assert!(is_language_keyword(
            "defmodule",
            false,
            Some(Grammar::Elixir)
        ));
        assert!(is_language_keyword("local", false, Some(Grammar::Lua)));
        assert!(is_language_keyword("comptime", false, Some(Grammar::Zig)));
        assert!(is_language_keyword("SELECT", false, Some(Grammar::Sql)));
        let dart_kw = plan_symbol_rename(&ws, &index, "dartCalc", "final", None, true)
            .unwrap_err()
            .to_string();
        assert!(dart_kw.contains("reserved keyword in Dart"), "{dart_kw}");
        let swift_kw = plan_symbol_rename(&ws, &index, "swiftCalc", "protocol", None, true)
            .unwrap_err()
            .to_string();
        assert!(swift_kw.contains("reserved keyword in Swift"), "{swift_kw}");

        // 7. Synthetic syntax-breaking plan on a cleanly parsed Tree-sitter file MUST abort
        //    with 0 files modified and NEVER mention `--allow-parse-errors`.
        let dart_orig = fs::read_to_string(dir.path().join("mobile/calc.dart")).unwrap();
        let snap = Snapshot::open(&ws, "mobile/calc.dart").unwrap();
        let start = snap.text.find("dartCalc").unwrap();
        let broken_plan = RenamePlan {
            qualified: "mobile/calc.dart::dartCalc".into(),
            old_name: "dartCalc".into(),
            new_name: "final".into(),
            kind: "function".into(),
            definition_file: "mobile/calc.dart".into(),
            definition_line: 1,
            files: vec![FileRename {
                path: "mobile/calc.dart".into(),
                revision: snap.revision.clone(),
                replacements: vec![make_rename_span(
                    &snap,
                    start..start + "dartCalc".len(),
                    None,
                )],
            }],
            warnings: Vec::new(),
        };
        let syntax_err = apply_symbol_rename(&ws, &broken_plan)
            .unwrap_err()
            .to_string();
        assert!(
            syntax_err.contains("0 files were modified") || syntax_err.contains("0 files modified"),
            "{syntax_err}"
        );
        assert!(
            !syntax_err.contains("--allow-parse-errors"),
            "rename syntax rejection must not mention nonexistent flag: {syntax_err}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("mobile/calc.dart")).unwrap(),
            dart_orig
        );
    }

    #[test]
    fn rename_file_filters_handle_dot_subdir_and_reject_cross_language() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/sub")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(dir.path().join("src/lib.rs"), "pub mod sub;\n").unwrap();
        fs::write(dir.path().join("src/sub/mod.rs"), "pub mod a;\n").unwrap();
        fs::write(
            dir.path().join("src/sub/a.rs"),
            "pub fn helper(x: i32) -> i32 { x + 1 }\n",
        )
        .unwrap();
        let py_orig = "def helper(x):\n    return x\n";
        fs::write(dir.path().join("unrelated.py"), py_orig).unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();

        // 1. `--file .` and `--file ./` match whole workspace cleanly.
        for dot in [".", "./"] {
            let filter = vec![dot.to_owned()];
            let plan = plan_symbol_rename(
                &ws,
                &index,
                "demo::sub::a::helper",
                "assist",
                Some(&filter),
                true,
            )
            .unwrap();
            assert_eq!(plan.files.len(), 1);
            assert_eq!(plan.files[0].path, "src/sub/a.rs");
        }

        // 2. Cross-language `--file unrelated.py` is rejected when renaming a Rust symbol.
        let bad = vec!["unrelated.py".to_owned()];
        let err = plan_symbol_rename(
            &ws,
            &index,
            "demo::sub::a::helper",
            "assist",
            Some(&bad),
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not in the same language family"), "{err}");

        // 3. Running from subdirectory `src/sub` without `--root` resolves `--file a.rs` -> `src/sub/a.rs`.
        let sub_ws = Workspace {
            root: ws.root.clone(),
            cwd: ws.root.join("src/sub"),
            state: ws.state.clone(),
            origin: ws.origin.clone(),
        };
        let sub_filter = vec!["a.rs".to_owned()];
        let sub_plan = plan_symbol_rename(
            &sub_ws,
            &index,
            "demo::sub::a::helper",
            "assist",
            Some(&sub_filter),
            false,
        )
        .unwrap();
        assert_eq!(sub_plan.files.len(), 1);
        assert_eq!(sub_plan.files[0].path, "src/sub/a.rs");
        assert_eq!(
            fs::read_to_string(dir.path().join("unrelated.py")).unwrap(),
            py_orig
        );
    }

    #[test]
    fn rename_rust_owner_enum_alias_shadow_macros_shorthand_and_lowercase_type() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/lib.rs"),
            concat!(
                "pub mod owner;\n",
                "pub mod status;\n",
                "pub mod status_user;\n",
                "pub mod free_go;\n",
                "pub mod other;\n",
                "pub mod target;\n",
                "pub mod alias_mod;\n",
                "pub mod api;\n",
                "pub mod facade;\n",
                "pub mod unrelated_facade;\n",
                "pub mod lower_and_shorthand;\n",
            ),
        )
        .unwrap();

        // P0-1: Method & UFCS owner check (`Foo::new` vs `Vec::new` / `String::new` / `Bar::new`,
        //       `Foo::ping` vs `Bar::ping` on typed receivers + fail-closed on untyped receiver).
        fs::write(
            dir.path().join("src/owner.rs"),
            concat!(
                "pub struct Foo;\n",
                "impl Foo {\n",
                "    pub fn new() -> Self { Foo }\n",
                "    pub fn make() -> Self { Self::new() }\n",
                "    pub fn ping(&self) -> i32 { 1 }\n",
                "    pub fn self_ping(&self) -> i32 { self.ping() }\n",
                "}\n",
                "pub struct Bar;\n",
                "impl Bar {\n",
                "    pub fn new() -> Self { Bar }\n",
                "    pub fn make() -> Self { Self::new() }\n",
                "    pub fn ping(&self) -> i32 { 2 }\n",
                "    pub fn self_ping(&self) -> i32 { self.ping() }\n",
                "}\n",
                "pub fn use_both(f: Foo, b: Bar) -> i32 {\n",
                "    let _v: Vec<i32> = Vec::new();\n",
                "    let _s = String::new();\n",
                "    let _f2 = Foo::new();\n",
                "    let _b2 = Bar::new();\n",
                "    let _f3 = <Foo>::new();\n",
                "    let _v2 = <Vec<i32>>::new();\n",
                "    f.ping() + b.ping()\n",
                "}\n",
            ),
        )
        .unwrap();

        // P0-1: Free fn `go` must NEVER touch `<A as Runner>::go()`.
        fs::write(
            dir.path().join("src/free_go.rs"),
            concat!(
                "pub trait Runner { fn go(); }\n",
                "pub struct A;\n",
                "impl Runner for A { fn go() {} }\n",
                "pub fn go() -> i32 { 1 }\n",
                "pub fn run() -> i32 {\n",
                "    <A as Runner>::go();\n",
                "    go()\n",
                "}\n",
            ),
        )
        .unwrap();

        // P0-2: Enum rename vs same-named variant & `use Enum::{...}` / `*` / `Ok` / `Status`.
        fs::write(
            dir.path().join("src/status.rs"),
            concat!(
                "pub enum Status {\n",
                "    Status(i32),\n",
                "    Ok,\n",
                "    Err,\n",
                "}\n",
                "pub enum Outer {\n",
                "    Status(Status),\n",
                "}\n",
                "pub fn wrap(v: i32) -> Outer {\n",
                "    let o = Outer::Status(Status::Status(v));\n",
                "    match o {\n",
                "        Outer::Status(Status::Status(n)) => Outer::Status(Status::Status(n + 1)),\n",
                "        _ => Outer::Status(Status::Ok),\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("src/status_user.rs"),
            concat!(
                "use crate::status::Status::{Ok, Err};\n",
                "pub mod glob_use {\n",
                "    use crate::status::Status::*;\n",
                "    pub fn mk() { let _ = Ok; }\n",
                "}\n",
                "pub mod single_use {\n",
                "    use crate::status::Status::Ok as Good;\n",
                "    use crate::status::Status::Status;\n",
                "    pub fn mk() { let _ = (Good, Status(1)); }\n",
                "}\n",
                "pub fn pair() { let _ = (Ok, Err); }\n",
            ),
        )
        .unwrap();

        // P0-3, P1-3, P1-4: Module-level `use ... as old_fn` (order-independent!),
        // nested block-local `fn old_fn()`, `vec![old_fn(); 3]`, `matches!`, `ensure!`.
        fs::write(
            dir.path().join("src/other.rs"),
            "pub fn helper(x: i32) -> i32 { x * 10 }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/target.rs"),
            concat!(
                "pub fn old_fn(x: i32) -> i32 { x + 1 }\n",
                "pub fn nested_and_macros(v: Option<i32>) -> Vec<i32> {\n",
                "    let outer = old_fn(1);\n",
                "    let inner = {\n",
                "        let pre = old_fn(2);\n",
                "        fn old_fn(n: i32) -> i32 {\n",
                "            if n > 0 { old_fn(n - 1) } else { 0 }\n",
                "        }\n",
                "        pre + old_fn(3)\n",
                "    };\n",
                "    let _m1 = matches!(old_fn(outer), 1..=10 if old_fn(inner) > 0);\n",
                "    let _m2 = matches!(v, Some(old_fn) if old_fn > 0);\n",
                "    let _ = ensure_or_log(old_fn(4));\n",
                "    vec![old_fn(5); 3]\n",
                "}\n",
                "fn ensure_or_log(n: i32) -> Result<(), String> {\n",
                "    macro_rules! ensure { ($c:expr, $m:expr) => { if !$c { return Err($m.into()); } }; }\n",
                "    ensure!(old_fn(n) > 0, \"bad\");\n",
                "    Ok(())\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("src/alias_mod.rs"),
            concat!(
                "pub fn before_use() -> i32 {\n",
                "    old_fn(1) + crate::target::old_fn(2)\n",
                "}\n",
                "use crate::other::helper as old_fn;\n",
                "pub fn after_use() -> i32 {\n",
                "    old_fn(3) + crate::target::old_fn(4)\n",
                "}\n",
            ),
        )
        .unwrap();

        // P1-2: `pub use api::old_fn as my_alias` updates `facade.rs` without propagating `old_fn`.
        fs::write(
            dir.path().join("src/api.rs"),
            "pub use crate::target::old_fn;\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/facade.rs"),
            "pub use crate::api::old_fn as my_alias;\n",
        )
        .unwrap();
        let unrelated_facade_orig = "pub fn unrelated() -> i32 { let old_fn = 7; old_fn }\n// mentions crate::facade::old_fn\n";
        fs::write(
            dir.path().join("src/unrelated_facade.rs"),
            unrelated_facade_orig,
        )
        .unwrap();

        // P1-5: lowercase struct `my_ctx::new()` & Rust `const limit` struct-init shorthand `Cfg { limit }`.
        fs::write(
            dir.path().join("src/lower_and_shorthand.rs"),
            concat!(
                "#[allow(non_camel_case_types)]\n",
                "pub struct my_ctx;\n",
                "impl my_ctx {\n",
                "    pub fn new() -> Self { my_ctx }\n",
                "}\n",
                "pub fn build_ctx() -> my_ctx { my_ctx::new() }\n",
                "#[allow(non_upper_case_globals)]\n",
                "pub const limit: usize = 64;\n",
                "pub struct Cfg { pub limit: usize }\n",
                "pub fn default_cfg() -> Cfg { Cfg { limit } }\n",
                "pub fn custom_cfg(limit: usize) -> Cfg { Cfg { limit } }\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();

        // 1. P0-1a: `Foo::new` -> `create` leaves `Vec::new`, `String::new`, `Bar::new`, `Self::new` in `impl Bar` untouched.
        let p_new =
            plan_symbol_rename(&ws, &index, "demo::owner::Foo::new", "create", None, true).unwrap();
        apply_symbol_rename(&ws, &p_new).unwrap();
        let owner_src = fs::read_to_string(dir.path().join("src/owner.rs")).unwrap();
        assert!(
            owner_src.contains("pub fn create() -> Self { Foo }"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("pub fn make() -> Self { Self::create() }"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("let _f2 = Foo::create();"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("let _f3 = <Foo>::create();"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("pub fn new() -> Self { Bar }"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("pub fn make() -> Self { Self::new() }"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("let _v: Vec<i32> = Vec::new();"),
            "{owner_src}"
        );
        assert!(owner_src.contains("let _s = String::new();"), "{owner_src}");
        assert!(owner_src.contains("let _b2 = Bar::new();"), "{owner_src}");
        assert!(
            owner_src.contains("let _v2 = <Vec<i32>>::new();"),
            "{owner_src}"
        );

        // 2. P0-1b: `Foo::ping` -> `poke` renames `f.ping()` & `self.ping()` in `impl Foo`, leaves `b.ping()` & `impl Bar` untouched.
        let index = Index::open(&ws).unwrap();
        let p_ping =
            plan_symbol_rename(&ws, &index, "demo::owner::Foo::ping", "poke", None, true).unwrap();
        apply_symbol_rename(&ws, &p_ping).unwrap();
        let owner_src = fs::read_to_string(dir.path().join("src/owner.rs")).unwrap();
        assert!(
            owner_src.contains("pub fn poke(&self) -> i32 { 1 }"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("pub fn self_ping(&self) -> i32 { self.poke() }"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("pub fn ping(&self) -> i32 { 2 }"),
            "{owner_src}"
        );
        assert!(
            owner_src.contains("pub fn self_ping(&self) -> i32 { self.ping() }"),
            "{owner_src}"
        );
        assert!(owner_src.contains("f.poke() + b.ping()"), "{owner_src}");

        // 3. P0-1c: Untyped receiver `.poke()` when competing `Bar::poke` exists fails closed.
        fs::write(
            dir.path().join("src/owner.rs"),
            format!(
                "{owner_src}\nimpl Bar {{ pub fn poke(&self) -> i32 {{ 3 }} }}\nfn mystery() -> Foo {{ Foo }}\npub fn ambig() -> i32 {{ mystery().poke() }}\n"
            ),
        )
        .unwrap();
        let index = Index::open(&ws).unwrap();
        let ambig_err =
            plan_symbol_rename(&ws, &index, "demo::owner::Foo::poke", "beep", None, true)
                .unwrap_err()
                .to_string();
        assert!(ambig_err.contains("ambiguous method call"), "{ambig_err}");

        // 4. P0-1d: Free fn `go` -> `launch` leaves `<A as Runner>::go()` untouched.
        let p_go =
            plan_symbol_rename(&ws, &index, "demo::free_go::go", "launch", None, true).unwrap();
        apply_symbol_rename(&ws, &p_go).unwrap();
        let go_src = fs::read_to_string(dir.path().join("src/free_go.rs")).unwrap();
        assert!(go_src.contains("pub trait Runner { fn go(); }"), "{go_src}");
        assert!(
            go_src.contains("impl Runner for A { fn go() {} }"),
            "{go_src}"
        );
        assert!(go_src.contains("<A as Runner>::go();"), "{go_src}");
        assert!(go_src.contains("pub fn launch() -> i32 { 1 }"), "{go_src}");
        assert!(go_src.contains("    launch()\n"), "{go_src}");

        // 5. P0-2: Enum `Status` -> `State` preserves `Outer::Status` & variant `::Status`, updates all `use Status::...` forms.
        let index = Index::open(&ws).unwrap();
        let p_status =
            plan_symbol_rename(&ws, &index, "demo::status::Status", "State", None, true).unwrap();
        apply_symbol_rename(&ws, &p_status).unwrap();
        let status_src = fs::read_to_string(dir.path().join("src/status.rs")).unwrap();
        assert!(status_src.contains("pub enum State {"), "{status_src}");
        assert!(status_src.contains("Status(i32),"), "{status_src}");
        assert!(status_src.contains("Status(State),"), "{status_src}");
        assert!(
            status_src.contains("let o = Outer::Status(State::Status(v));"),
            "{status_src}"
        );
        assert!(
            status_src.contains(
                "Outer::Status(State::Status(n)) => Outer::Status(State::Status(n + 1)),"
            ),
            "{status_src}"
        );
        assert!(
            status_src.contains("_ => Outer::Status(State::Ok),"),
            "{status_src}"
        );
        let status_user = fs::read_to_string(dir.path().join("src/status_user.rs")).unwrap();
        assert!(
            status_user.contains("use crate::status::State::{Ok, Err};"),
            "{status_user}"
        );
        assert!(
            status_user.contains("use crate::status::State::*;"),
            "{status_user}"
        );
        assert!(
            status_user.contains("use crate::status::State::Ok as Good;"),
            "{status_user}"
        );
        assert!(
            status_user.contains("use crate::status::State::Status;"),
            "{status_user}"
        );

        // 6. P0-3, P1-2, P1-3, P1-4: Rename `demo::target::old_fn` -> `new_fn`.
        let index = Index::open(&ws).unwrap();
        let p_fn =
            plan_symbol_rename(&ws, &index, "demo::target::old_fn", "new_fn", None, true).unwrap();
        assert!(
            !p_fn
                .files
                .iter()
                .any(|f| f.path == "src/unrelated_facade.rs"),
            "renamed pub use alias must not propagate old_name to unrelated files: {:?}",
            p_fn.files
        );
        apply_symbol_rename(&ws, &p_fn).unwrap();
        let alias_src = fs::read_to_string(dir.path().join("src/alias_mod.rs")).unwrap();
        assert!(
            alias_src.contains("old_fn(1) + crate::target::new_fn(2)"),
            "{alias_src}"
        );
        assert!(
            alias_src.contains("use crate::other::helper as old_fn;"),
            "{alias_src}"
        );
        assert!(
            alias_src.contains("old_fn(3) + crate::target::new_fn(4)"),
            "{alias_src}"
        );
        let target_src = fs::read_to_string(dir.path().join("src/target.rs")).unwrap();
        assert!(
            target_src.contains("pub fn new_fn(x: i32) -> i32"),
            "{target_src}"
        );
        assert!(
            target_src.contains("let outer = new_fn(1);"),
            "{target_src}"
        );
        assert!(target_src.contains("let pre = old_fn(2);"), "{target_src}");
        assert!(
            target_src.contains("fn old_fn(n: i32) -> i32"),
            "{target_src}"
        );
        assert!(
            target_src.contains("if n > 0 { old_fn(n - 1) }"),
            "{target_src}"
        );
        assert!(target_src.contains("pre + old_fn(3)"), "{target_src}");
        assert!(
            target_src.contains("matches!(new_fn(outer), 1..=10 if new_fn(inner) > 0)"),
            "{target_src}"
        );
        assert!(
            target_src.contains("matches!(v, Some(old_fn) if old_fn > 0)"),
            "{target_src}"
        );
        assert!(target_src.contains("vec![new_fn(5); 3]"), "{target_src}");
        assert!(
            target_src.contains("ensure!(new_fn(n) > 0, \"bad\");"),
            "{target_src}"
        );
        let facade_src = fs::read_to_string(dir.path().join("src/facade.rs")).unwrap();
        assert!(
            facade_src.contains("pub use crate::api::new_fn as my_alias;"),
            "{facade_src}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/unrelated_facade.rs")).unwrap(),
            unrelated_facade_orig
        );

        // 7. P1-5: lowercase `my_ctx::new()` & Rust `const limit` shorthand `Cfg { limit }`.
        let index = Index::open(&ws).unwrap();
        let p_ctx = plan_symbol_rename(
            &ws,
            &index,
            "demo::lower_and_shorthand::my_ctx",
            "new_ctx",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &p_ctx).unwrap();
        let index = Index::open(&ws).unwrap();
        let p_lim = plan_symbol_rename(
            &ws,
            &index,
            "demo::lower_and_shorthand::limit",
            "cap",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &p_lim).unwrap();
        let ls_src = fs::read_to_string(dir.path().join("src/lower_and_shorthand.rs")).unwrap();
        assert!(ls_src.contains("pub struct new_ctx;"), "{ls_src}");
        assert!(
            ls_src.contains("pub fn build_ctx() -> new_ctx { new_ctx::new() }"),
            "{ls_src}"
        );
        assert!(ls_src.contains("pub const cap: usize = 64;"), "{ls_src}");
        assert!(
            ls_src.contains("pub struct Cfg { pub limit: usize }"),
            "{ls_src}"
        );
        assert!(
            ls_src.contains("pub fn default_cfg() -> Cfg { Cfg { limit: cap } }"),
            "{ls_src}"
        );
        assert!(
            ls_src.contains("pub fn custom_cfg(limit: usize) -> Cfg { Cfg { limit } }"),
            "{ls_src}"
        );
    }

    #[test]
    fn rename_go_struct_key_ts_alias_destructuring_python_lambda_and_vue_script_comment() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("go")).unwrap();
        fs::create_dir_all(dir.path().join("web")).unwrap();
        fs::create_dir_all(dir.path().join("py")).unwrap();

        // P0-4: Go struct composite literal field key (`Box{Calc: Calc(1)}`) vs map key (`map[int]int{LIMIT: LIMIT}`).
        fs::write(
            dir.path().join("go/main.go"),
            concat!(
                "package main\n\n",
                "type Box struct { Calc int }\n",
                "const LIMIT = 7\n",
                "func Calc(x int) int { return x + 1 }\n",
                "func run() (Box, []Box, map[int]int) {\n",
                "    b := Box{Calc: Calc(1)}\n",
                "    bs := []Box{{Calc: Calc(2)}}\n",
                "    m := map[int]int{LIMIT: LIMIT}\n",
                "    return b, bs, m\n",
                "}\n",
            ),
        )
        .unwrap();

        // P0-5: TS aliased imports/re-exports, pair_pattern/rest_pattern/local const shadows.
        fs::write(
            dir.path().join("web/math.ts"),
            "export function calcTotal(a: number): number { return a + 1; }\nexport function other(): number { return 0; }\n",
        )
        .unwrap();
        let aliased_only_orig = concat!(
            "import { other as calcTotal } from \"./math\";\n",
            "export function run(): number { return calcTotal(); }\n",
        );
        fs::write(dir.path().join("web/aliased.ts"), aliased_only_orig).unwrap();
        let barrel_alias_orig = "export { other as calcTotal } from \"./math\";\n";
        fs::write(dir.path().join("web/barrel.ts"), barrel_alias_orig).unwrap();
        let barrel_consumer_orig = concat!(
            "import { calcTotal } from \"./barrel\";\n",
            "export function viaBarrel(): number { return calcTotal(); }\n",
        );
        fs::write(dir.path().join("web/barrel_user.ts"), barrel_consumer_orig).unwrap();
        fs::write(
            dir.path().join("web/shadows.ts"),
            concat!(
                "import { calcTotal } from \"./math\";\n",
                "export function paramAlias({ x: calcTotal }: { x: number }): number {\n",
                "  return calcTotal + 1;\n",
                "}\n",
                "export function restLocal(arr: number[]): number {\n",
                "  const [...calcTotal] = arr;\n",
                "  return calcTotal.length;\n",
                "}\n",
                "export function objLocal(obj: { x: number }): number {\n",
                "  const { x: calcTotal } = obj;\n",
                "  return calcTotal;\n",
                "}\n",
                "export function realCall(n: number): number {\n",
                "  return calcTotal(n);\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("web/alias_and_ns.ts"),
            concat!(
                "import { other as calcTotal } from \"./math\";\n",
                "import * as mathNs from \"./math\";\n",
                "export function mixed(): number {\n",
                "  return calcTotal() + mathNs.calcTotal(1);\n",
                "}\n",
            ),
        )
        .unwrap();

        // P0-5: Python lambda parameter shadow + aliased import shadow.
        fs::write(
            dir.path().join("py/util.py"),
            "def fetch_user(uid: int) -> int:\n    return uid + 1\ndef other_py(uid: int) -> int:\n    return uid * 2\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("py/lambdas.py"),
            concat!(
                "from py.util import fetch_user\n",
                "fn = lambda fetch_user: fetch_user + 1\n",
                "def call_real(uid: int) -> int:\n",
                "    return fetch_user(uid)\n",
            ),
        )
        .unwrap();
        let py_aliased_only_orig = concat!(
            "from py.util import other_py as fetch_user\n",
            "def keep(uid: int) -> int:\n",
            "    return fetch_user(uid)\n",
        );
        fs::write(dir.path().join("py/aliased_only.py"), py_aliased_only_orig).unwrap();
        fs::write(
            dir.path().join("py/aliased_py.py"),
            concat!(
                "from py.util import other_py as fetch_user\n",
                "import py.util as u\n",
                "def run(uid: int) -> int:\n",
                "    return fetch_user(uid) + u.fetch_user(uid)\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();

        // 1. Go `Calc` -> `Compute` preserves struct field key `Calc:` and renames value `Calc(1)` / `Calc(2)`.
        let go_plan = plan_symbol_rename(&ws, &index, "Calc", "Compute", None, true).unwrap();
        apply_symbol_rename(&ws, &go_plan).unwrap();
        let go_after = fs::read_to_string(dir.path().join("go/main.go")).unwrap();
        assert!(
            go_after.contains("type Box struct { Calc int }"),
            "{go_after}"
        );
        assert!(go_after.contains("func Compute(x int) int"), "{go_after}");
        assert!(
            go_after.contains("b := Box{Calc: Compute(1)}"),
            "{go_after}"
        );
        assert!(
            go_after.contains("bs := []Box{{Calc: Compute(2)}}"),
            "{go_after}"
        );
        // Non-struct composite literal (`map[int]int{LIMIT: LIMIT}`) keeps BOTH key and value renamable.
        let mut go_parser = None;
        let mut go_lang = None;
        let go_sources = BTreeSet::from(["go/main.go".to_owned()]);
        let go_ctx = PolyglotRenameCtx {
            file: "go/main.go",
            def_file: "go/main.go",
            def_kind: "constant",
            def_qualified: "go/main.go::LIMIT",
            old_name: "LIMIT",
            new_name: "CAP",
            allowed_sources: &go_sources,
            allow_bare: true,
            go_import_path: None,
            go_package: Some("main"),
            ts_config: None,
            index: None,
            go_method: None,
            js_member: None,
            py_member: None,
        };
        let map_spans = find_treesitter_identifier_spans(
            &mut go_parser,
            &mut go_lang,
            Grammar::Go,
            &go_after,
            &go_ctx,
        )
        .unwrap();
        assert_eq!(
            map_spans.len(),
            3,
            "const LIMIT + map key + map value: {map_spans:?}"
        );

        // 2. TS `calcTotal` -> `sumValues` ignores `other as calcTotal` files and preserves destructuring/rest shadows.
        let index = Index::open(&ws).unwrap();
        let ts_plan =
            plan_symbol_rename(&ws, &index, "calcTotal", "sumValues", None, true).unwrap();
        assert!(
            !ts_plan.files.iter().any(|f| f.path == "web/aliased.ts"),
            "{:?}",
            ts_plan.files
        );
        assert!(
            !ts_plan.files.iter().any(|f| f.path == "web/barrel.ts"),
            "{:?}",
            ts_plan.files
        );
        assert!(
            !ts_plan.files.iter().any(|f| f.path == "web/barrel_user.ts"),
            "{:?}",
            ts_plan.files
        );
        apply_symbol_rename(&ws, &ts_plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("web/aliased.ts")).unwrap(),
            aliased_only_orig
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("web/barrel.ts")).unwrap(),
            barrel_alias_orig
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("web/barrel_user.ts")).unwrap(),
            barrel_consumer_orig
        );
        let shadows_after = fs::read_to_string(dir.path().join("web/shadows.ts")).unwrap();
        assert!(
            shadows_after.contains("import { sumValues } from \"./math\";"),
            "{shadows_after}"
        );
        assert!(
            shadows_after.contains(
                "paramAlias({ x: calcTotal }: { x: number }): number {\n  return calcTotal + 1;"
            ),
            "{shadows_after}"
        );
        assert!(
            shadows_after.contains("const [...calcTotal] = arr;\n  return calcTotal.length;"),
            "{shadows_after}"
        );
        assert!(
            shadows_after.contains("const { x: calcTotal } = obj;\n  return calcTotal;"),
            "{shadows_after}"
        );
        assert!(
            shadows_after.contains("return sumValues(n);"),
            "{shadows_after}"
        );
        let alias_ns_after = fs::read_to_string(dir.path().join("web/alias_and_ns.ts")).unwrap();
        assert!(
            alias_ns_after.contains("return calcTotal() + mathNs.sumValues(1);"),
            "{alias_ns_after}"
        );

        // 3. P1-1: Vue `<script>` containing `const marker = "<!--"` MUST NOT bypass template guard.
        fs::write(
            dir.path().join("web/Trick.vue"),
            "<script setup lang=\"ts\">\nconst marker = \"<!--\";\nimport { sumValues } from \"./math\";\nconst n = sumValues(1);\n</script>\n<template><div>{{ sumValues(2) }}</div></template>\n",
        )
        .unwrap();
        let index = Index::open(&ws).unwrap();
        let vue_err = plan_symbol_rename(&ws, &index, "sumValues", "totalValue", None, true)
            .unwrap_err()
            .to_string();
        assert!(
            vue_err.contains("template in web/Trick.vue references 'sumValues' outside <script>"),
            "{vue_err}"
        );
        // Real HTML comment outside `<script>` still does not falsely fail.
        fs::write(
            dir.path().join("web/Trick.vue"),
            "<script setup lang=\"ts\">\nimport { sumValues } from \"./math\";\nconst n = sumValues(1);\n</script>\n<template><!-- sumValues(2) --><div>ok</div></template>\n",
        )
        .unwrap();
        let index = Index::open(&ws).unwrap();
        let vue_ok =
            plan_symbol_rename(&ws, &index, "sumValues", "totalValue", None, true).unwrap();
        assert!(vue_ok.files.iter().any(|f| f.path == "web/Trick.vue"));

        // 4. Python `fetch_user` -> `load_account` preserves `lambda fetch_user: fetch_user + 1` and `other_py as fetch_user`.
        let py_plan =
            plan_symbol_rename(&ws, &index, "fetch_user", "load_account", None, true).unwrap();
        assert!(
            !py_plan.files.iter().any(|f| f.path == "py/aliased_only.py"),
            "{:?}",
            py_plan.files
        );
        apply_symbol_rename(&ws, &py_plan).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("py/aliased_only.py")).unwrap(),
            py_aliased_only_orig
        );
        let py_lambda = fs::read_to_string(dir.path().join("py/lambdas.py")).unwrap();
        assert!(
            py_lambda.contains("from py.util import load_account"),
            "{py_lambda}"
        );
        assert!(
            py_lambda.contains("fn = lambda fetch_user: fetch_user + 1"),
            "{py_lambda}"
        );
        assert!(
            py_lambda.contains("return load_account(uid)"),
            "{py_lambda}"
        );
        let py_aliased = fs::read_to_string(dir.path().join("py/aliased_py.py")).unwrap();
        assert!(
            py_aliased.contains("from py.util import other_py as fetch_user"),
            "{py_aliased}"
        );
        assert!(
            py_aliased.contains("return fetch_user(uid) + u.load_account(uid)"),
            "{py_aliased}"
        );
    }

    #[test]
    fn rename_rust_isolates_cross_module_inline_mod_and_fails_closed_on_ambiguous_bare() {
        // 1. P0-3 repro 1: cross-file `alpha::load` vs `beta::load` (+ `beta::fetch`).
        let dir1 = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir1.path().join("src")).unwrap();
        fs::write(
            dir1.path().join("Cargo.toml"),
            "[package]\nname = \"rs2\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir1.path().join("src/alpha.rs"),
            "pub fn load() -> i32 { 1 }\npub fn solo() -> i32 { 7 }\n",
        )
        .unwrap();
        let beta_orig = "pub fn load() -> i32 { 2 }\npub fn fetch() -> i32 { 9 }\n";
        fs::write(dir1.path().join("src/beta.rs"), beta_orig).unwrap();
        fs::write(
            dir1.path().join("src/main.rs"),
            "mod alpha;\nmod beta;\nfn main() { println!(\"{}, {}, {}\", alpha::load(), beta::load(), alpha::solo()); }\n",
        )
        .unwrap();

        let ws1 = test_workspace(dir1.path());
        let idx1 = Index::open(&ws1).unwrap();
        let plan1 =
            plan_symbol_rename(&ws1, &idx1, "rs2_bin::alpha::load", "fetch", None, true).unwrap();
        assert_eq!(plan1.files.len(), 2, "{:?}", plan1.files);
        assert_eq!(plan1.total_replacements(), 2);
        apply_symbol_rename(&ws1, &plan1).unwrap();
        assert!(
            fs::read_to_string(dir1.path().join("src/alpha.rs"))
                .unwrap()
                .contains("pub fn fetch() -> i32 { 1 }")
        );
        assert_eq!(
            fs::read_to_string(dir1.path().join("src/beta.rs")).unwrap(),
            beta_orig
        );
        let main1 = fs::read_to_string(dir1.path().join("src/main.rs")).unwrap();
        assert!(
            main1.contains("alpha::fetch(), beta::load(), alpha::solo()"),
            "{main1}"
        );

        // Benign control: unambiguous `rs2_bin::alpha::solo` -> `single` still succeeds cleanly.
        let idx1 = Index::open(&ws1).unwrap();
        let solo_plan =
            plan_symbol_rename(&ws1, &idx1, "rs2_bin::alpha::solo", "single", None, true).unwrap();
        apply_symbol_rename(&ws1, &solo_plan).unwrap();
        assert!(
            fs::read_to_string(dir1.path().join("src/main.rs"))
                .unwrap()
                .contains("alpha::single()")
        );

        // 2. P0-3 repro 2: single file with inline `mod a` and `mod b` both defining `helper`.
        let dir2 = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir2.path().join("src")).unwrap();
        fs::write(
            dir2.path().join("Cargo.toml"),
            "[package]\nname = \"rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            dir2.path().join("src/main.rs"),
            concat!(
                "mod a {\n",
                "    pub fn helper() -> i32 { 1 }\n",
                "    pub fn self_call() -> i32 { helper() }\n",
                "}\n",
                "mod b {\n",
                "    pub fn helper() -> i32 { 2 }\n",
                "    pub fn self_call() -> i32 { helper() }\n",
                "    pub fn call_a() -> i32 { super::a::helper() }\n",
                "}\n",
                "fn main() {\n",
                "    let _ = (a::helper(), b::helper());\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws2 = test_workspace(dir2.path());
        let idx2 = Index::open(&ws2).unwrap();
        let plan2 =
            plan_symbol_rename(&ws2, &idx2, "rs_bin::a::helper", "assist", None, true).unwrap();
        assert_eq!(plan2.files.len(), 1);
        assert_eq!(plan2.total_replacements(), 4);
        apply_symbol_rename(&ws2, &plan2).unwrap();
        let main2 = fs::read_to_string(dir2.path().join("src/main.rs")).unwrap();
        assert!(
            main2.contains(
                "mod a {\n    pub fn assist() -> i32 { 1 }\n    pub fn self_call() -> i32 { assist() }\n}"
            ),
            "{main2}"
        );
        assert!(
            main2.contains(
                "mod b {\n    pub fn helper() -> i32 { 2 }\n    pub fn self_call() -> i32 { helper() }\n    pub fn call_a() -> i32 { super::a::assist() }\n}"
            ),
            "{main2}"
        );
        assert!(
            main2.contains("let _ = (a::assist(), b::helper());"),
            "{main2}"
        );

        // 3. Fail-closed control: competing defs + ambiguous conditional `use` refuses with 0 writes.
        let dir3 = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir3.path().join("src")).unwrap();
        fs::write(
            dir3.path().join("Cargo.toml"),
            "[package]\nname = \"rs_ambig\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let ambig_main = concat!(
            "mod a { pub fn load() -> i32 { 1 } }\n",
            "mod b { pub fn load() -> i32 { 2 } }\n",
            "#[cfg(feature = \"a\")] use a::load;\n",
            "#[cfg(not(feature = \"a\"))] use b::load;\n",
            "fn main() { let _ = load(); }\n",
        );
        fs::write(dir3.path().join("src/main.rs"), ambig_main).unwrap();
        let ws3 = test_workspace(dir3.path());
        let idx3 = Index::open(&ws3).unwrap();
        let err = plan_symbol_rename(&ws3, &idx3, "rs_ambig_bin::a::load", "fetch", None, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("ambiguous reference to `load`"), "{err}");
        assert!(err.contains("rs_ambig_bin::b::load"), "{err}");
        assert_eq!(
            fs::read_to_string(dir3.path().join("src/main.rs")).unwrap(),
            ambig_main
        );
    }

    #[test]
    fn rename_polyglot_python_and_go_module_qualified_callers_and_isolation() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("pkg")).unwrap();
        fs::create_dir_all(dir.path().join("alpha")).unwrap();
        fs::create_dir_all(dir.path().join("beta")).unwrap();

        // Python P0-4: `import alpha`, `import alpha as al`, `import pkg.gamma`, `from pkg import gamma as gm`,
        // competing `beta.load()`, and a namespace-only caller that defines its own `def load()`.
        fs::write(
            dir.path().join("alpha.py"),
            "def load():\n    return 1\ndef solo():\n    return 5\n",
        )
        .unwrap();
        let py_beta_orig = "def load():\n    return 2\n";
        fs::write(dir.path().join("beta.py"), py_beta_orig).unwrap();
        fs::write(
            dir.path().join("pkg/gamma.py"),
            "def load():\n    return 3\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("main.py"),
            "import alpha\nimport beta\ndef run():\n    return alpha.load() + beta.load() + alpha.solo()\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("aliased.py"),
            "import alpha as al\ndef load():\n    return al.load() + 10\n",
        )
        .unwrap();
        let py_pkg_caller_orig = "import pkg.gamma\nfrom pkg import gamma as gm\ndef run():\n    return pkg.gamma.load() + gm.load()\n";
        fs::write(dir.path().join("pkg_caller.py"), py_pkg_caller_orig).unwrap();

        // Go P0-4: `import "example/alpha"`, `import al "example/alpha"`, same-package `alpha/b.go`,
        // competing `beta/b.go` + `main.go`'s own `func Load()`, plus package-qualified type `al.Cfg`.
        fs::write(dir.path().join("go.mod"), "module example\n\ngo 1.22\n").unwrap();
        fs::write(
            dir.path().join("alpha/a.go"),
            "package alpha\n\nfunc Load() int { return 1 }\ntype Cfg struct{}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("alpha/b.go"),
            "package alpha\n\nfunc SamePkg() int { return Load() + 1 }\n",
        )
        .unwrap();
        let go_beta_orig = "package beta\n\nfunc Load() int { return 2 }\ntype Cfg struct{}\n";
        fs::write(dir.path().join("beta/b.go"), go_beta_orig).unwrap();
        fs::write(
            dir.path().join("main.go"),
            concat!(
                "package main\n\n",
                "import (\n",
                "    \"example/alpha\"\n",
                "    \"example/beta\"\n",
                ")\n\n",
                "func Load() int { return 0 }\n",
                "func main() {\n",
                "    _ = alpha.Load() + beta.Load() + Load()\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("aliased.go"),
            concat!(
                "package main\n\n",
                "import al \"example/alpha\"\n\n",
                "func viaAlias(c al.Cfg) int {\n",
                "    _ = c\n",
                "    return al.Load()\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(dir.path());
        let index = Index::open(&ws).unwrap();

        // 1. Python `alpha.py::load` -> `fetch` updates `alpha.py`, `main.py` (`alpha.load()` only),
        //    and `aliased.py` (`al.load()` only, keeping its own `def load()`), untouched: `beta.py`, `pkg/gamma.py`, `pkg_caller.py`.
        let py_plan =
            plan_symbol_rename(&ws, &index, "alpha.py::load", "fetch", None, true).unwrap();
        apply_symbol_rename(&ws, &py_plan).unwrap();
        assert!(
            fs::read_to_string(dir.path().join("alpha.py"))
                .unwrap()
                .contains("def fetch():")
        );
        assert!(
            fs::read_to_string(dir.path().join("main.py"))
                .unwrap()
                .contains("return alpha.fetch() + beta.load() + alpha.solo()")
        );
        let py_aliased = fs::read_to_string(dir.path().join("aliased.py")).unwrap();
        assert!(py_aliased.contains("def load():"), "{py_aliased}");
        assert!(
            py_aliased.contains("return al.fetch() + 10"),
            "{py_aliased}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("beta.py")).unwrap(),
            py_beta_orig
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("pkg_caller.py")).unwrap(),
            py_pkg_caller_orig
        );

        // 2. Python `pkg/gamma.py::load` -> `pull` updates `import pkg.gamma` and `from pkg import gamma as gm`.
        let index = Index::open(&ws).unwrap();
        let py_pkg_plan =
            plan_symbol_rename(&ws, &index, "pkg/gamma.py::load", "pull", None, true).unwrap();
        apply_symbol_rename(&ws, &py_pkg_plan).unwrap();
        let py_pkg_after = fs::read_to_string(dir.path().join("pkg_caller.py")).unwrap();
        assert!(
            py_pkg_after.contains("return pkg.gamma.pull() + gm.pull()"),
            "{py_pkg_after}"
        );

        // 3. Go `alpha/a.go::Load` -> `Fetch` updates `alpha/a.go`, same-pkg `alpha/b.go`, `main.go` (`alpha.Load()` only),
        //    and `aliased.go` (`al.Load()`), leaving `beta/b.go`, `beta.Load()`, and `main.go`'s `Load()` intact.
        let index = Index::open(&ws).unwrap();
        let go_plan =
            plan_symbol_rename(&ws, &index, "alpha/a.go::Load", "Fetch", None, true).unwrap();
        apply_symbol_rename(&ws, &go_plan).unwrap();
        assert!(
            fs::read_to_string(dir.path().join("alpha/a.go"))
                .unwrap()
                .contains("func Fetch() int { return 1 }")
        );
        assert!(
            fs::read_to_string(dir.path().join("alpha/b.go"))
                .unwrap()
                .contains("func SamePkg() int { return Fetch() + 1 }")
        );
        let go_main = fs::read_to_string(dir.path().join("main.go")).unwrap();
        assert!(
            go_main.contains("func Load() int { return 0 }"),
            "{go_main}"
        );
        assert!(
            go_main.contains("_ = alpha.Fetch() + beta.Load() + Load()"),
            "{go_main}"
        );
        assert!(
            fs::read_to_string(dir.path().join("aliased.go"))
                .unwrap()
                .contains("return al.Fetch()")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("beta/b.go")).unwrap(),
            go_beta_orig
        );

        // 4. Go package-qualified type `alpha/a.go::Cfg` -> `Config` updates `al.Cfg` only.
        let index = Index::open(&ws).unwrap();
        let go_ty_plan =
            plan_symbol_rename(&ws, &index, "alpha/a.go::Cfg", "Config", None, true).unwrap();
        apply_symbol_rename(&ws, &go_ty_plan).unwrap();
        assert!(
            fs::read_to_string(dir.path().join("aliased.go"))
                .unwrap()
                .contains("func viaAlias(c al.Config) int")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("beta/b.go")).unwrap(),
            go_beta_orig
        );

        // 5. Benign control: unambiguous `alpha.py::solo` -> `single` still succeeds cleanly.
        let index = Index::open(&ws).unwrap();
        let solo_plan =
            plan_symbol_rename(&ws, &index, "alpha.py::solo", "single", None, true).unwrap();
        apply_symbol_rename(&ws, &solo_plan).unwrap();
        assert!(
            fs::read_to_string(dir.path().join("main.py"))
                .unwrap()
                .contains("alpha.single()")
        );
    }

    #[test]
    fn rename_rust_q14_preserves_type_qualified_calls_inherent_vs_trait_and_private_super_or_cargoless()
     {
        // P0-1: free-fn rename must never corrupt `Vec::new()`, `File::open()`, or `S::load()`.
        let d1 = tempfile::tempdir().unwrap();
        fs::create_dir_all(d1.path().join("src")).unwrap();
        fs::write(
            d1.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            d1.path().join("src/a.rs"),
            "pub fn new() -> i32 { 1 }\npub fn open() -> i32 { 2 }\npub fn load() -> i32 { 3 }\n",
        )
        .unwrap();
        fs::write(
            d1.path().join("src/lib.rs"),
            concat!(
                "pub mod a;\n",
                "use std::fs::File;\n",
                "use std::prelude::v1::*;\n",
                "pub struct S;\n",
                "impl S { pub fn load() -> i32 { 9 } }\n",
                "pub fn run() -> Vec<i32> {\n",
                "    let mut v = Vec::new();\n",
                "    let _ = File::open(\"x\");\n",
                "    v.push(a::new() + a::open() + a::load() + S::load());\n",
                "    v\n",
                "}\n",
            ),
        )
        .unwrap();
        let ws1 = test_workspace(d1.path());
        for (sym, to) in [
            ("demo::a::new", "create"),
            ("demo::a::open", "init"),
            ("demo::a::load", "fetch"),
        ] {
            let idx = Index::open(&ws1).unwrap();
            let plan = plan_symbol_rename(&ws1, &idx, sym, to, None, true).unwrap();
            apply_symbol_rename(&ws1, &plan).unwrap();
        }
        let lib1 = fs::read_to_string(d1.path().join("src/lib.rs")).unwrap();
        assert!(lib1.contains("let mut v = Vec::new();"), "{lib1}");
        assert!(lib1.contains("let _ = File::open(\"x\");"), "{lib1}");
        assert!(
            lib1.contains("v.push(a::create() + a::init() + a::fetch() + S::load());"),
            "{lib1}"
        );

        // P0-2: inherent method vs `impl Trait for Self` & `<Self as Trait>::method` + cross-mod `Foo::load`.
        let d2 = tempfile::tempdir().unwrap();
        fs::create_dir_all(d2.path().join("src")).unwrap();
        fs::write(
            d2.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            d2.path().join("src/lib.rs"),
            concat!(
                "pub trait Loader {\n",
                "    fn load(&self) -> i32;\n",
                "}\n",
                "pub struct Foo;\n",
                "impl Foo {\n",
                "    pub fn load(&self) -> i32 { 1 }\n",
                "}\n",
                "impl Loader for Foo {\n",
                "    fn load(&self) -> i32 { 2 }\n",
                "}\n",
                "pub fn run(f: &Foo) -> i32 {\n",
                "    f.load() + <Foo as Loader>::load(f)\n",
                "}\n",
                "pub mod a {\n",
                "    pub struct Boxed;\n",
                "    impl Boxed { pub fn ping(&self) -> i32 { 1 } }\n",
                "}\n",
                "pub mod b {\n",
                "    pub struct Boxed;\n",
                "    impl Boxed { pub fn ping(&self) -> i32 { 2 } }\n",
                "}\n",
                "pub fn call_mods(fa: &a::Boxed, fb: &b::Boxed) -> i32 {\n",
                "    fa.ping() + fb.ping() + a::Boxed::ping(fa) + b::Boxed::ping(fb)\n",
                "}\n",
            ),
        )
        .unwrap();
        let ws2 = test_workspace(d2.path());
        let idx2 = Index::open(&ws2).unwrap();
        // Targeting `impl Loader for Foo::load` fails closed.
        let trait_impl_err = plan_symbol_rename(
            &ws2,
            &idx2,
            "demo::Foo::load@src/lib.rs:9",
            "fetch",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(
            trait_impl_err.contains("cannot rename trait implementation"),
            "{trait_impl_err}"
        );
        // Targeting inherent `impl Foo::load` updates ONLY inherent impl & `f.load()`.
        let inh_plan = plan_symbol_rename(
            &ws2,
            &idx2,
            "demo::Foo::load@src/lib.rs:6",
            "fetch",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws2, &inh_plan).unwrap();
        let lib2 = fs::read_to_string(d2.path().join("src/lib.rs")).unwrap();
        assert!(
            lib2.contains("impl Foo {\n    pub fn fetch(&self) -> i32 { 1 }\n}"),
            "{lib2}"
        );
        assert!(
            lib2.contains("trait Loader {\n    fn load(&self) -> i32;\n}"),
            "{lib2}"
        );
        assert!(
            lib2.contains("impl Loader for Foo {\n    fn load(&self) -> i32 { 2 }\n}"),
            "{lib2}"
        );
        assert!(
            lib2.contains("f.fetch() + <Foo as Loader>::load(f)"),
            "{lib2}"
        );

        // Targeting trait `Loader::load` updates trait, trait impl, and UFCS without touching inherent `fetch`.
        let idx2 = Index::open(&ws2).unwrap();
        let tr_plan =
            plan_symbol_rename(&ws2, &idx2, "demo::Loader::load", "pull", None, true).unwrap();
        apply_symbol_rename(&ws2, &tr_plan).unwrap();
        let lib2 = fs::read_to_string(d2.path().join("src/lib.rs")).unwrap();
        assert!(
            lib2.contains("trait Loader {\n    fn pull(&self) -> i32;\n}"),
            "{lib2}"
        );
        assert!(
            lib2.contains("impl Loader for Foo {\n    fn pull(&self) -> i32 { 2 }\n}"),
            "{lib2}"
        );
        assert!(
            lib2.contains("f.fetch() + <Foo as Loader>::pull(f)"),
            "{lib2}"
        );

        // Cross-module same-file `a::Boxed::ping` never touches `b::Boxed::ping`.
        let idx2 = Index::open(&ws2).unwrap();
        let mod_plan =
            plan_symbol_rename(&ws2, &idx2, "demo::a::Boxed::ping", "poke", None, true).unwrap();
        apply_symbol_rename(&ws2, &mod_plan).unwrap();
        let lib2 = fs::read_to_string(d2.path().join("src/lib.rs")).unwrap();
        assert!(
            lib2.contains("impl Boxed { pub fn poke(&self) -> i32 { 1 } }"),
            "{lib2}"
        );
        assert!(
            lib2.contains("impl Boxed { pub fn ping(&self) -> i32 { 2 } }"),
            "{lib2}"
        );
        assert!(
            lib2.contains("fa.poke() + fb.ping() + a::Boxed::poke(fa) + b::Boxed::ping(fb)"),
            "{lib2}"
        );

        // P0-3a: separate-file `use super::f` via parent's private `use a::f`.
        let d3 = tempfile::tempdir().unwrap();
        fs::create_dir_all(d3.path().join("src/outer")).unwrap();
        fs::write(
            d3.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(d3.path().join("src/lib.rs"), "pub mod outer;\n").unwrap();
        fs::write(
            d3.path().join("src/outer/mod.rs"),
            "pub mod a { pub fn f() -> i32 { 1 } }\nuse a::f;\npub mod sub;\n",
        )
        .unwrap();
        fs::write(
            d3.path().join("src/outer/sub.rs"),
            "use super::f;\npub fn call() -> i32 { f() + super::f() }\n",
        )
        .unwrap();
        let ws3 = test_workspace(d3.path());
        let idx3 = Index::open(&ws3).unwrap();
        let sup_plan =
            plan_symbol_rename(&ws3, &idx3, "demo::outer::a::f", "renamed_f", None, true).unwrap();
        apply_symbol_rename(&ws3, &sup_plan).unwrap();
        let outer_mod = fs::read_to_string(d3.path().join("src/outer/mod.rs")).unwrap();
        let outer_sub = fs::read_to_string(d3.path().join("src/outer/sub.rs")).unwrap();
        assert!(
            outer_mod.contains("pub fn renamed_f() -> i32 { 1 }"),
            "{outer_mod}"
        );
        assert!(outer_mod.contains("use a::renamed_f;"), "{outer_mod}");
        assert!(outer_sub.contains("use super::renamed_f;"), "{outer_sub}");
        assert!(
            outer_sub.contains("renamed_f() + super::renamed_f()"),
            "{outer_sub}"
        );

        // P0-3b: Cargo-less repo (`src/alpha.rs` + `src/lib.rs`, no `Cargo.toml`).
        let d4 = tempfile::tempdir().unwrap();
        fs::create_dir_all(d4.path().join("src")).unwrap();
        fs::write(
            d4.path().join("src/alpha.rs"),
            "pub fn load() -> i32 { 1 }\n",
        )
        .unwrap();
        fs::write(
            d4.path().join("src/lib.rs"),
            "pub mod alpha;\npub use alpha::load;\npub fn run() -> i32 { load() + alpha::load() }\n",
        )
        .unwrap();
        let ws4 = test_workspace(d4.path());
        let idx4 = Index::open(&ws4).unwrap();
        let cl_plan =
            plan_symbol_rename(&ws4, &idx4, "load@src/alpha.rs:1", "fetch", None, true).unwrap();
        apply_symbol_rename(&ws4, &cl_plan).unwrap();
        assert!(
            fs::read_to_string(d4.path().join("src/alpha.rs"))
                .unwrap()
                .contains("pub fn fetch() -> i32 { 1 }")
        );
        let cl_lib = fs::read_to_string(d4.path().join("src/lib.rs")).unwrap();
        assert!(cl_lib.contains("pub use alpha::fetch;"), "{cl_lib}");
        assert!(cl_lib.contains("fetch() + alpha::fetch()"), "{cl_lib}");
    }

    #[test]
    fn rename_polyglot_q14_namespace_shadows_go_bare_shadows_and_external_or_sibling_isolation() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bar")).unwrap();
        fs::create_dir_all(dir.path().join("src/utils")).unwrap();

        // P0-4 Python: shadowed namespace param/local vs unshadowed call.
        fs::write(dir.path().join("alpha.py"), "def load():\n    return 1\n").unwrap();
        fs::write(
            dir.path().join("py_shadow.py"),
            concat!(
                "import alpha\n",
                "def g(alpha):\n",
                "    return alpha.load()\n",
                "def k():\n",
                "    alpha = object()\n",
                "    return alpha.load()\n",
                "def h():\n",
                "    return alpha.load()\n",
            ),
        )
        .unwrap();

        // P0-4 Go: shadowed package namespace param/receiver + same-pkg shadowed param/short-var/var/range.
        fs::write(
            dir.path().join("go.mod"),
            "module example.com/demo\n\ngo 1.22\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("bar/bar.go"),
            concat!(
                "package foo\n\n",
                "func Load() int { return 1 }\n",
                "func P(Load int) int { return Load + 1 }\n",
                "func Q() int { Load := 42; return Load }\n",
                "func V() int { var Load = 7; return Load }\n",
                "func Rg(xs []int) int { s := 0; for _, Load := range xs { s += Load }; return s }\n",
                "func R() int { return Load() }\n",
            ),
        )
        .unwrap();
        fs::write(
            dir.path().join("main.go"),
            concat!(
                "package main\n\n",
                "import \"example.com/demo/bar\"\n\n",
                "type Box struct{}\n",
                "func (Box) Load() int { return 9 }\n",
                "func S(foo Box) int { return foo.Load() }\n",
                "func (foo Box) M() int { return foo.Load() }\n",
                "func T() int { return foo.Load() }\n",
            ),
        )
        .unwrap();

        // P0-4 TS namespace shadow + P0-5 TS external `"yaml"` vs `@/` & tsconfig `paths`.
        fs::write(
            dir.path().join("tsconfig.json"),
            "{\n  // JSONC comment\n  \"compilerOptions\": { \"paths\": { \"@u/*\": [\"src/utils/*\"] } },\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/utils/yaml.ts"),
            "export function load(): number { return 1; }\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/ns_shadow.ts"),
            concat!(
                "import * as ns from \"./utils/yaml\";\n",
                "type Loader = { load(): number };\n",
                "export function f(ns: Loader): number { return ns.load(); }\n",
                "export function g(): number { return ns.load(); }\n",
            ),
        )
        .unwrap();
        let ext_ts_orig = concat!(
            "import { load } from \"yaml\";\n",
            "import * as yaml from \"yaml\";\n",
            "export function run(): number { return load() + yaml.load(); }\n",
        );
        fs::write(dir.path().join("src/external_user.ts"), ext_ts_orig).unwrap();
        fs::write(
            dir.path().join("src/alias_user.ts"),
            concat!(
                "import { load } from \"@/utils/yaml\";\n",
                "import { load as l2 } from \"@u/yaml\";\n",
                "export function a(): number { return load() + l2(); }\n",
            ),
        )
        .unwrap();

        // P0-5 Python: sibling packages `services/billing/alpha.py` vs `services/auth/alpha.py`
        // (isolated tempdir with no root `alpha.py` so suffix fallback is exercised directly).
        let svc_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(svc_dir.path().join("services/billing")).unwrap();
        fs::create_dir_all(svc_dir.path().join("services/auth")).unwrap();
        fs::create_dir_all(svc_dir.path().join("services/other")).unwrap();
        fs::write(
            svc_dir.path().join("services/billing/alpha.py"),
            "def load():\n    return 1\n",
        )
        .unwrap();
        fs::write(
            svc_dir.path().join("services/billing/app.py"),
            "import alpha\ndef run():\n    return alpha.load()\n",
        )
        .unwrap();
        let auth_alpha_orig = "def load():\n    return 2\n";
        let auth_app_orig = "import alpha\ndef run():\n    return alpha.load()\n";
        let other_app_orig = "import alpha\ndef run():\n    return alpha.load()\n";
        fs::write(
            svc_dir.path().join("services/auth/alpha.py"),
            auth_alpha_orig,
        )
        .unwrap();
        fs::write(svc_dir.path().join("services/auth/app.py"), auth_app_orig).unwrap();
        fs::write(svc_dir.path().join("services/other/app.py"), other_app_orig).unwrap();

        let ws = test_workspace(dir.path());

        // 1. Python namespace shadow.
        let idx = Index::open(&ws).unwrap();
        let py_plan =
            plan_symbol_rename(&ws, &idx, "load@alpha.py:1", "fetch", None, true).unwrap();
        apply_symbol_rename(&ws, &py_plan).unwrap();
        let py_after = fs::read_to_string(dir.path().join("py_shadow.py")).unwrap();
        assert!(
            py_after.contains("def g(alpha):\n    return alpha.load()"),
            "{py_after}"
        );
        assert!(
            py_after.contains("alpha = object()\n    return alpha.load()"),
            "{py_after}"
        );
        assert!(
            py_after.contains("def h():\n    return alpha.fetch()"),
            "{py_after}"
        );

        // 2. Go namespace + bare shadows.
        let idx = Index::open(&ws).unwrap();
        let go_plan =
            plan_symbol_rename(&ws, &idx, "bar/bar.go::Load", "Fetch", None, true).unwrap();
        apply_symbol_rename(&ws, &go_plan).unwrap();
        let bar_after = fs::read_to_string(dir.path().join("bar/bar.go")).unwrap();
        assert!(
            bar_after.contains("func Fetch() int { return 1 }"),
            "{bar_after}"
        );
        assert!(
            bar_after.contains("func P(Load int) int { return Load + 1 }"),
            "{bar_after}"
        );
        assert!(
            bar_after.contains("func Q() int { Load := 42; return Load }"),
            "{bar_after}"
        );
        assert!(
            bar_after.contains("func V() int { var Load = 7; return Load }"),
            "{bar_after}"
        );
        assert!(
            bar_after.contains("for _, Load := range xs { s += Load }"),
            "{bar_after}"
        );
        assert!(
            bar_after.contains("func R() int { return Fetch() }"),
            "{bar_after}"
        );
        let main_after = fs::read_to_string(dir.path().join("main.go")).unwrap();
        assert!(
            main_after.contains("func S(foo Box) int { return foo.Load() }"),
            "{main_after}"
        );
        assert!(
            main_after.contains("func (foo Box) M() int { return foo.Load() }"),
            "{main_after}"
        );
        assert!(
            main_after.contains("func T() int { return foo.Fetch() }"),
            "{main_after}"
        );

        // 3. TS namespace shadow + external `"yaml"` isolation + `@/` & tsconfig `@u/*` controls.
        let idx = Index::open(&ws).unwrap();
        let ts_plan =
            plan_symbol_rename(&ws, &idx, "src/utils/yaml.ts::load", "fetch", None, true).unwrap();
        apply_symbol_rename(&ws, &ts_plan).unwrap();
        let ns_after = fs::read_to_string(dir.path().join("src/ns_shadow.ts")).unwrap();
        assert!(
            ns_after.contains("export function f(ns: Loader): number { return ns.load(); }"),
            "{ns_after}"
        );
        assert!(
            ns_after.contains("export function g(): number { return ns.fetch(); }"),
            "{ns_after}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/external_user.ts")).unwrap(),
            ext_ts_orig
        );
        let alias_after = fs::read_to_string(dir.path().join("src/alias_user.ts")).unwrap();
        assert!(
            alias_after.contains("import { fetch } from \"@/utils/yaml\";"),
            "{alias_after}"
        );
        assert!(
            alias_after.contains("import { fetch as l2 } from \"@u/yaml\";"),
            "{alias_after}"
        );
        assert!(
            alias_after.contains("return fetch() + l2();"),
            "{alias_after}"
        );

        // 4. Python sibling packages isolation (`services/billing/alpha.py` vs `services/auth/alpha.py`).
        let svc_ws = test_workspace(svc_dir.path());
        let svc_idx = Index::open(&svc_ws).unwrap();
        let svc_plan = plan_symbol_rename(
            &svc_ws,
            &svc_idx,
            "services/billing/alpha.py::load",
            "fetch",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&svc_ws, &svc_plan).unwrap();
        assert!(
            fs::read_to_string(svc_dir.path().join("services/billing/alpha.py"))
                .unwrap()
                .contains("def fetch():")
        );
        assert!(
            fs::read_to_string(svc_dir.path().join("services/billing/app.py"))
                .unwrap()
                .contains("return alpha.fetch()")
        );
        assert_eq!(
            fs::read_to_string(svc_dir.path().join("services/auth/alpha.py")).unwrap(),
            auth_alpha_orig
        );
        assert_eq!(
            fs::read_to_string(svc_dir.path().join("services/auth/app.py")).unwrap(),
            auth_app_orig
        );
        assert_eq!(
            fs::read_to_string(svc_dir.path().join("services/other/app.py")).unwrap(),
            other_app_orig
        );
    }

    #[test]
    fn rename_rejects_reserved_dirs_symlinks_and_fifos() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .expect("git init")
                .success()
        );
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        fs::create_dir_all(root.join(".justless")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        let lib_src = "pub fn old_fn() -> i32 { 1 }\n";
        let reserved_src = "pub fn call() -> i32 { old_fn() }\n";
        fs::write(root.join("src/lib.rs"), lib_src).unwrap();
        fs::write(root.join(".git/hooks/evil.rs"), reserved_src).unwrap();
        fs::write(root.join(".justless/evil.rs"), reserved_src).unwrap();

        let ws = test_workspace(root);
        let idx = Index::open(&ws).unwrap();

        // 1. `--file` inside `.git/` or `.justless/` must be refused at plan time.
        let git_filter = vec!["src/lib.rs".to_owned(), ".git/hooks/evil.rs".to_owned()];
        let err = plan_symbol_rename(&ws, &idx, "old_fn", "new_fn", Some(&git_filter), true)
            .expect_err("--file .git/... must be rejected");
        assert!(
            err.to_string().contains(".git"),
            "unexpected error for .git filter: {err:#}"
        );
        let state_filter = vec!["src/lib.rs".to_owned(), ".justless/evil.rs".to_owned()];
        let err = plan_symbol_rename(&ws, &idx, "old_fn", "new_fn", Some(&state_filter), true)
            .expect_err("--file .justless/... must be rejected");
        assert!(
            err.to_string().contains(".justless"),
            "unexpected error for .justless filter: {err:#}"
        );

        // 2. `apply_symbol_rename` must also reject plans targeting `.git/` or `.justless/`.
        let offset = reserved_src.find("old_fn").unwrap();
        for reserved_rel in [".git/hooks/evil.rs", ".justless/evil.rs"] {
            let crafted = RenamePlan {
                qualified: "old_fn".to_owned(),
                old_name: "old_fn".to_owned(),
                new_name: "new_fn".to_owned(),
                kind: "function".to_owned(),
                definition_file: "src/lib.rs".to_owned(),
                definition_line: 1,
                files: vec![FileRename {
                    path: reserved_rel.to_owned(),
                    revision: revision_for(reserved_rel, reserved_src.as_bytes()),
                    replacements: vec![RenameSpan {
                        bytes: offset..offset + "old_fn".len(),
                        line: 1,
                        column: offset + 1,
                        snippet: reserved_src.trim().to_owned(),
                        replacement: None,
                    }],
                }],
                warnings: Vec::new(),
            };
            assert!(
                apply_symbol_rename(&ws, &crafted).is_err(),
                "apply_symbol_rename must refuse {reserved_rel}"
            );
            assert_eq!(
                fs::read_to_string(root.join(reserved_rel)).unwrap(),
                reserved_src
            );
        }

        // 3. Symlinks and FIFOs (Unix): `--file` symlink, `write_rename_bytes` symlink/FIFO,
        // and FIFO `go.mod` / `tsconfig.json` must fail fast without blocking or following links.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            use std::process::Command;
            use std::sync::mpsc;
            use std::time::Duration;

            let outside = tempfile::tempdir().unwrap();
            let secret = outside.path().join("secret.rs");
            fs::write(&secret, "SECRET\n").unwrap();

            symlink(root.join("src/lib.rs"), root.join("src/alias.rs")).unwrap();
            let sym_filter = vec!["src/lib.rs".to_owned(), "src/alias.rs".to_owned()];
            let err = plan_symbol_rename(&ws, &idx, "old_fn", "new_fn", Some(&sym_filter), true)
                .expect_err("--file symlink must be rejected explicitly");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("symlink") || msg.contains("expected a workspace file or directory"),
                "unexpected error for symlink filter: {msg}"
            );

            let out_link = root.join("src/escape.rs");
            symlink(&secret, &out_link).unwrap();
            assert!(
                write_rename_bytes(&out_link, b"OVERWRITTEN\n").is_err(),
                "write_rename_bytes must refuse symlinks"
            );
            assert_eq!(fs::read_to_string(&secret).unwrap(), "SECRET\n");

            let fifo_write = root.join("src/pipe.rs");
            let go_mod_fifo = root.join("go.mod");
            let tsconfig_fifo = root.join("tsconfig.json");
            for fifo in [&fifo_write, &go_mod_fifo, &tsconfig_fifo] {
                assert!(
                    Command::new("mkfifo")
                        .arg(fifo)
                        .status()
                        .expect("mkfifo")
                        .success()
                );
            }

            let root_owned = root.to_path_buf();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let ws_t = test_workspace(&root_owned);
                let write_res = write_rename_bytes(&root_owned.join("src/pipe.rs"), b"hi");
                let go_res = go_module_import_path(&ws_t, "pkg/foo.go");
                let ts_res = load_js_ts_config(&ws_t);
                let _ = tx.send((write_res.is_err(), go_res.is_none(), ts_res.is_none()));
            });
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok((write_err, go_none, ts_none)) => {
                    assert!(write_err, "write_rename_bytes must refuse a FIFO");
                    assert!(go_none, "go_module_import_path must skip a FIFO go.mod");
                    assert!(ts_none, "load_js_ts_config must skip a FIFO tsconfig.json");
                }
                Err(_) => panic!("rename helper blocked on a FIFO"),
            }
        }
    }

    #[test]
    fn rename_js_ts_top_level_succeeds_past_unrelated_shorthand_destructuring() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/status.ts"),
            concat!(
                "export function status(): number {\n",
                "  return 200;\n",
                "}\n",
                "export function readResp(res: { status: number }): number {\n",
                "  const { status } = res;\n",
                "  return status;\n",
                "}\n",
                "export function readParam({ status }: { status: number }): number {\n",
                "  return status;\n",
                "}\n",
                "export function callOuter(): number {\n",
                "  return status();\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/app.ts"),
            concat!(
                "import { status } from \"./status\";\n",
                "import * as mod from \"./status\";\n",
                "export function handle(res: { status: number }, items: Array<{ status: number }>): number {\n",
                "  const { status } = res;\n",
                "  let total = status;\n",
                "  for (const { status } of items) {\n",
                "    total += status;\n",
                "  }\n",
                "  return total + mod.status();\n",
                "}\n",
                "export function unpackNs(): number {\n",
                "  const { status } = mod;\n",
                "  return status();\n",
                "}\n",
                "export function direct(): number {\n",
                "  return status();\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let index = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(
            &ws,
            &index,
            "src/status.ts::status",
            "healthCode",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let status_after = fs::read_to_string(root.join("src/status.ts")).unwrap();
        let app_after = fs::read_to_string(root.join("src/app.ts")).unwrap();
        assert_eq!(
            status_after,
            concat!(
                "export function healthCode(): number {\n",
                "  return 200;\n",
                "}\n",
                "export function readResp(res: { status: number }): number {\n",
                "  const { status } = res;\n",
                "  return status;\n",
                "}\n",
                "export function readParam({ status }: { status: number }): number {\n",
                "  return status;\n",
                "}\n",
                "export function callOuter(): number {\n",
                "  return healthCode();\n",
                "}\n",
            )
        );
        assert_eq!(
            app_after,
            concat!(
                "import { healthCode } from \"./status\";\n",
                "import * as mod from \"./status\";\n",
                "export function handle(res: { status: number }, items: Array<{ status: number }>): number {\n",
                "  const { status } = res;\n",
                "  let total = status;\n",
                "  for (const { status } of items) {\n",
                "    total += status;\n",
                "  }\n",
                "  return total + mod.healthCode();\n",
                "}\n",
                "export function unpackNs(): number {\n",
                "  const { healthCode: status } = mod;\n",
                "  return status();\n",
                "}\n",
                "export function direct(): number {\n",
                "  return healthCode();\n",
                "}\n",
            )
        );
    }

    #[test]
    fn rename_js_ts_member_renames_only_proven_owner_receivers_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let order_orig = concat!(
            "export class OrderService {\n",
            "  save(): number {\n",
            "    return 1;\n",
            "  }\n",
            "  run(): number {\n",
            "    const fn = () => this.save();\n",
            "    return this.save() + fn();\n",
            "  }\n",
            "}\n",
            "export class OtherService {\n",
            "  save(): number {\n",
            "    return 2;\n",
            "  }\n",
            "  run(): number {\n",
            "    return this.save();\n",
            "  }\n",
            "}\n",
            "export function save(): number {\n",
            "  return 3;\n",
            "}\n",
        );
        let caller_orig = concat!(
            "import { OrderService, OtherService } from \"./order\";\n",
            "import * as ord from \"./order\";\n",
            "\n",
            "class Controller {\n",
            "  private svc: OrderService;\n",
            "  constructor(private readonly other: OtherService) {\n",
            "    this.svc = new OrderService();\n",
            "  }\n",
            "  go(param: OrderService, nullable?: OrderService): number {\n",
            "    const local = new OrderService();\n",
            "    const otherLocal = new OtherService();\n",
            "    const plain = { save: 1 };\n",
            "    return this.svc.save()\n",
            "      + this.other.save()\n",
            "      + param.save()\n",
            "      + (nullable ? nullable.save() : 0)\n",
            "      + local.save()\n",
            "      + new ord.OrderService().save()\n",
            "      + otherLocal.save()\n",
            "      + plain.save;\n",
            "  }\n",
            "}\n",
        );
        fs::write(root.join("src/order.ts"), order_orig).unwrap();
        fs::write(root.join("src/caller.ts"), caller_orig).unwrap();

        let ws = test_workspace(&root);
        let index = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(
            &ws,
            &index,
            "src/order.ts::OrderService::save",
            "persist",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let order_after = fs::read_to_string(root.join("src/order.ts")).unwrap();
        let caller_after = fs::read_to_string(root.join("src/caller.ts")).unwrap();
        assert_eq!(
            order_after,
            concat!(
                "export class OrderService {\n",
                "  persist(): number {\n",
                "    return 1;\n",
                "  }\n",
                "  run(): number {\n",
                "    const fn = () => this.persist();\n",
                "    return this.persist() + fn();\n",
                "  }\n",
                "}\n",
                "export class OtherService {\n",
                "  save(): number {\n",
                "    return 2;\n",
                "  }\n",
                "  run(): number {\n",
                "    return this.save();\n",
                "  }\n",
                "}\n",
                "export function save(): number {\n",
                "  return 3;\n",
                "}\n",
            )
        );
        assert_eq!(
            caller_after,
            concat!(
                "import { OrderService, OtherService } from \"./order\";\n",
                "import * as ord from \"./order\";\n",
                "\n",
                "class Controller {\n",
                "  private svc: OrderService;\n",
                "  constructor(private readonly other: OtherService) {\n",
                "    this.svc = new OrderService();\n",
                "  }\n",
                "  go(param: OrderService, nullable?: OrderService): number {\n",
                "    const local = new OrderService();\n",
                "    const otherLocal = new OtherService();\n",
                "    const plain = { save: 1 };\n",
                "    return this.svc.persist()\n",
                "      + this.other.save()\n",
                "      + param.persist()\n",
                "      + (nullable ? nullable.persist() : 0)\n",
                "      + local.persist()\n",
                "      + new ord.OrderService().persist()\n",
                "      + otherLocal.save()\n",
                "      + plain.save;\n",
                "  }\n",
                "}\n",
            )
        );

        // Ambiguous untyped receiver in any candidate file must fail closed with 0 files modified.
        let untyped_orig = "export function dyn(x: any) {\n  return x.persist();\n}\n";
        fs::write(root.join("src/untyped.ts"), untyped_orig).unwrap();
        let index = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &index,
            "src/order.ts::OrderService::persist",
            "commit",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("x.persist"), "{err}");
        assert!(err.contains("src/untyped.ts:2"), "{err}");
        assert_eq!(
            fs::read_to_string(root.join("src/order.ts")).unwrap(),
            order_after
        );
        assert_eq!(
            fs::read_to_string(root.join("src/untyped.ts")).unwrap(),
            untyped_orig
        );
        fs::remove_file(root.join("src/untyped.ts")).unwrap();

        // Shorthand destructuring on an owner-typed value fails closed.
        let destruct_orig = concat!(
            "import { OrderService } from \"./order\";\n",
            "export function bad(svc: OrderService) {\n",
            "  const { persist } = svc;\n",
            "  return persist;\n",
            "}\n",
        );
        fs::write(root.join("src/destruct_owner.ts"), destruct_orig).unwrap();
        let index = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &index,
            "src/order.ts::OrderService::persist",
            "commit",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("shorthand destructuring"), "{err}");
        fs::remove_file(root.join("src/destruct_owner.ts")).unwrap();
    }

    #[test]
    fn rename_python_member_renames_only_proven_owner_receivers_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/__init__.py"), "").unwrap();
        let order_orig = concat!(
            "class OrderService:\n",
            "    def save(self) -> int:\n",
            "        return 1\n",
            "\n",
            "    def run(self) -> int:\n",
            "        return self.save()\n",
            "\n",
            "\n",
            "class OtherService:\n",
            "    def save(self) -> int:\n",
            "        return 2\n",
            "\n",
            "    def run(self) -> int:\n",
            "        return self.save()\n",
            "\n",
            "\n",
            "def save() -> int:\n",
            "    return 3\n",
        );
        let caller_orig = concat!(
            "from typing import Optional\n",
            "from pkg.order import OrderService, OtherService\n",
            "import pkg.order as ord_mod\n",
            "\n",
            "\n",
            "class Controller:\n",
            "    def __init__(self, svc: OrderService, other: OtherService):\n",
            "        self.svc = svc\n",
            "        self.other = other\n",
            "\n",
            "    def go(self, opt: Optional[OrderService]) -> int:\n",
            "        local = OrderService()\n",
            "        other_local = OtherService()\n",
            "        total = self.svc.save() + self.other.save() + local.save() + other_local.save()\n",
            "        total += ord_mod.OrderService().save() + ord_mod.save()\n",
            "        if opt is not None:\n",
            "            total += opt.save()\n",
            "        return total\n",
        );
        fs::write(root.join("pkg/order.py"), order_orig).unwrap();
        fs::write(root.join("pkg/caller.py"), caller_orig).unwrap();

        let ws = test_workspace(&root);
        let index = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(
            &ws,
            &index,
            "pkg/order.py::OrderService::save",
            "persist",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let order_after = fs::read_to_string(root.join("pkg/order.py")).unwrap();
        let caller_after = fs::read_to_string(root.join("pkg/caller.py")).unwrap();
        assert_eq!(
            order_after,
            concat!(
                "class OrderService:\n",
                "    def persist(self) -> int:\n",
                "        return 1\n",
                "\n",
                "    def run(self) -> int:\n",
                "        return self.persist()\n",
                "\n",
                "\n",
                "class OtherService:\n",
                "    def save(self) -> int:\n",
                "        return 2\n",
                "\n",
                "    def run(self) -> int:\n",
                "        return self.save()\n",
                "\n",
                "\n",
                "def save() -> int:\n",
                "    return 3\n",
            )
        );
        assert_eq!(
            caller_after,
            concat!(
                "from typing import Optional\n",
                "from pkg.order import OrderService, OtherService\n",
                "import pkg.order as ord_mod\n",
                "\n",
                "\n",
                "class Controller:\n",
                "    def __init__(self, svc: OrderService, other: OtherService):\n",
                "        self.svc = svc\n",
                "        self.other = other\n",
                "\n",
                "    def go(self, opt: Optional[OrderService]) -> int:\n",
                "        local = OrderService()\n",
                "        other_local = OtherService()\n",
                "        total = self.svc.persist() + self.other.save() + local.persist() + other_local.save()\n",
                "        total += ord_mod.OrderService().persist() + ord_mod.save()\n",
                "        if opt is not None:\n",
                "            total += opt.persist()\n",
                "        return total\n",
            )
        );

        // Ambiguous untyped receiver must fail closed with 0 files modified.
        let untyped_orig = "def dyn(obj):\n    return obj.persist()\n";
        fs::write(root.join("pkg/untyped.py"), untyped_orig).unwrap();
        let index = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &index,
            "pkg/order.py::OrderService::persist",
            "commit",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("obj.persist"), "{err}");
        assert!(err.contains("pkg/untyped.py:2"), "{err}");
        assert_eq!(
            fs::read_to_string(root.join("pkg/order.py")).unwrap(),
            order_after
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/untyped.py")).unwrap(),
            untyped_orig
        );
        fs::remove_file(root.join("pkg/untyped.py")).unwrap();

        // Subclass overriding the renamed method must also fail closed.
        let sub_orig = concat!(
            "from pkg.order import OrderService\n",
            "class SubOrder(OrderService):\n",
            "    def persist(self) -> int:\n",
            "        return 9\n",
        );
        fs::write(root.join("pkg/sub.py"), sub_orig).unwrap();
        let index = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &index,
            "pkg/order.py::OrderService::persist",
            "commit",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("SubOrder"), "{err}");
        assert!(err.contains("overrides"), "{err}");
    }

    #[test]
    fn rename_js_ts_interface_implements_and_reassigned_let_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/repo.ts"),
            concat!(
                "export interface Repo {\n",
                "  save(): void;\n",
                "}\n",
                "export class MemRepo implements Repo {\n",
                "  save(): void {}\n",
                "}\n",
            ),
        )
        .unwrap();
        let ws = test_workspace(&root);
        let index = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &index,
            "src/repo.ts::MemRepo::save",
            "persist",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Repo"), "{err}");

        // Reassigned untyped `let` variable must fail closed rather than trusting its first init.
        fs::write(
            root.join("src/solo.ts"),
            concat!(
                "export class Solo {\n",
                "  save(): number { return 1; }\n",
                "}\n",
                "export class Other {\n",
                "  save(): number { return 2; }\n",
                "}\n",
                "declare function makeUnknown(): any;\n",
                "export function f(): number {\n",
                "  let x = new Other();\n",
                "  x = makeUnknown();\n",
                "  return x.save();\n",
                "}\n",
            ),
        )
        .unwrap();
        let index = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &index,
            "src/solo.ts::Solo::save",
            "persist",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("x.save"), "{err}");
    }

    #[test]
    fn rename_rust_super_glob_submodules_inherit_parent_mod_and_use_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src/proxy")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "pub mod proxy;\n").unwrap();
        fs::write(
            root.join("src/proxy/child.rs"),
            concat!(
                "#[derive(Default)]\n",
                "pub struct Target;\n",
                "pub fn helper() -> i32 { 1 }\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/proxy.rs"),
            concat!(
                "mod child;\n",
                "use child as alias_child;\n",
                "pub fn outer() -> (child::Target, i32) {\n",
                "    (child::Target::default(), alias_child::helper())\n",
                "}\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n",
                "    #[test]\n",
                "    fn uses_parent_mod_and_use_alias() {\n",
                "        let _a = child::Target::default();\n",
                "        let _b: child::Target = alias_child::Target::default();\n",
                "        let _c = child::helper() + alias_child::helper();\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let struct_plan = plan_symbol_rename(
            &ws,
            &idx,
            "demo::proxy::child::Target",
            "Renamed",
            None,
            true,
        )
        .unwrap();
        assert_eq!(struct_plan.files.len(), 2, "{:?}", struct_plan.files);
        assert_eq!(struct_plan.total_replacements(), 6);
        apply_symbol_rename(&ws, &struct_plan).unwrap();

        let idx = Index::open(&ws).unwrap();
        let fn_plan = plan_symbol_rename(
            &ws,
            &idx,
            "demo::proxy::child::helper",
            "assist",
            None,
            true,
        )
        .unwrap();
        assert_eq!(fn_plan.files.len(), 2, "{:?}", fn_plan.files);
        assert_eq!(fn_plan.total_replacements(), 4);
        apply_symbol_rename(&ws, &fn_plan).unwrap();

        let proxy_after = fs::read_to_string(root.join("src/proxy.rs")).unwrap();
        let child_after = fs::read_to_string(root.join("src/proxy/child.rs")).unwrap();
        assert!(
            justless_syntax::rust_syntax::parse_file(&proxy_after).is_ok(),
            "renamed proxy.rs must parse cleanly:\n{proxy_after}"
        );
        assert!(
            justless_syntax::rust_syntax::parse_file(&child_after).is_ok(),
            "renamed child.rs must parse cleanly:\n{child_after}"
        );
        assert!(
            proxy_after.contains("pub fn outer() -> (child::Renamed, i32)"),
            "{proxy_after}"
        );
        assert!(
            proxy_after.contains("(child::Renamed::default(), alias_child::assist())"),
            "{proxy_after}"
        );
        assert!(
            proxy_after.contains("let _a = child::Renamed::default();"),
            "{proxy_after}"
        );
        assert!(
            proxy_after.contains("let _b: child::Renamed = alias_child::Renamed::default();"),
            "{proxy_after}"
        );
        assert!(
            proxy_after.contains("let _c = child::assist() + alias_child::assist();"),
            "{proxy_after}"
        );
    }

    #[test]
    fn rename_rust_super_paths_nested_globs_and_submodule_shadowing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "pub struct Target;\n",
                "pub mod child {\n",
                "    pub struct ChildTarget;\n",
                "}\n",
                "use child as c_alias;\n",
                "mod a {\n",
                "    use super::*;\n",
                "    pub mod b {\n",
                "        use super::*;\n",
                "        pub fn nested() -> (Target, child::ChildTarget, c_alias::ChildTarget) {\n",
                "            (super::super::Target, super::super::child::ChildTarget, super::super::c_alias::ChildTarget)\n",
                "        }\n",
                "    }\n",
                "    pub fn direct() -> (super::Target, super::child::ChildTarget) {\n",
                "        (super::Target, super::child::ChildTarget)\n",
                "    }\n",
                "}\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n",
                "    struct Target;\n",
                "    #[test]\n",
                "    fn shadows_struct_and_local_while_keeping_super() {\n",
                "        let _shadow_ty: Target = Target;\n",
                "        let _outer: super::Target = super::Target;\n",
                "        let _child: super::child::ChildTarget = child::ChildTarget;\n",
                "    }\n",
                "    mod local_shadow {\n",
                "        use super::super::*;\n",
                "        #[allow(non_snake_case)]\n",
                "        pub fn run() {\n",
                "            let Target = 42;\n",
                "            let _v = Target;\n",
                "            let _t: Target = super::super::Target;\n",
                "        }\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let p1 = plan_symbol_rename(&ws, &idx, "demo::Target", "Renamed", None, true).unwrap();
        apply_symbol_rename(&ws, &p1).unwrap();

        let idx = Index::open(&ws).unwrap();
        let p2 = plan_symbol_rename(
            &ws,
            &idx,
            "demo::child::ChildTarget",
            "RenamedChild",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &p2).unwrap();

        let after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(
            justless_syntax::rust_syntax::parse_file(&after).is_ok(),
            "renamed lib.rs must parse cleanly:\n{after}"
        );
        // Outer and nested `use super::*;` / `super::super::...` all updated:
        assert!(after.contains("pub struct Renamed;\n"), "{after}");
        assert!(
            after.contains(
                "pub fn nested() -> (Renamed, child::RenamedChild, c_alias::RenamedChild)"
            ),
            "{after}"
        );
        assert!(
            after.contains("(super::super::Renamed, super::super::child::RenamedChild, super::super::c_alias::RenamedChild)"),
            "{after}"
        );
        assert!(
            after.contains("pub fn direct() -> (super::Renamed, super::child::RenamedChild)"),
            "{after}"
        );
        // Shadowing `struct Target;` inside `mod tests` is untouched, while `super::Target` & `child::ChildTarget` update:
        assert!(after.contains("    struct Target;\n"), "{after}");
        assert!(
            after.contains("let _shadow_ty: Target = Target;"),
            "{after}"
        );
        assert!(
            after.contains("let _outer: super::Renamed = super::Renamed;"),
            "{after}"
        );
        assert!(
            after.contains("let _child: super::child::RenamedChild = child::RenamedChild;"),
            "{after}"
        );
        // `let Target = 42;` shadows value namespace (`_v = Target`), while type (`_t: Renamed`) & qualified `super::super::Renamed` update:
        assert!(
            after.contains("let Target = 42;\n            let _v = Target;"),
            "{after}"
        );
        assert!(
            after.contains("let _t: Renamed = super::super::Renamed;"),
            "{after}"
        );
    }

    #[test]
    fn rename_rust_macro_invocation_skips_shadowed_or_unimported_bare_but_refuses_real_refs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub mod label;\npub mod history;\npub mod discover;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/label.rs"),
            concat!(
                "pub fn label(words: &[&str]) -> String {\n",
                "    words.join(\" \")\n",
                "}\n",
                "pub fn shadowed_in_def_mod(entries: Vec<(&str, usize)>) -> Vec<usize> {\n",
                "    entries.into_iter().map(|(label, e)| {\n",
                "        let _ = opaque_json!({ \"label\": label });\n",
                "        e\n",
                "    }).collect()\n",
                "}\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n",
                "    #[test]\n",
                "    fn checks_assert_eq() {\n",
                "        assert_eq!(label(&[\"git\"]), \"git\");\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/history.rs"),
            "pub use crate::label::label;\n",
        )
        .unwrap();
        let discover_ok = concat!(
            "pub fn run(words: &[&str], entries: Vec<(&str, usize)>) -> String {\n",
            "    let _ = opaque_json!({\n",
            "        \"plan\": entries.into_iter().map(|(label, e)| opaque_json!({\n",
            "            \"label\": label,\n",
            "            \"count\": e,\n",
            "        })).collect::<Vec<_>>(),\n",
            "    });\n",
            "    assert_eq!(crate::history::label(words), \"git\");\n",
            "    crate::history::label(words)\n",
            "}\n",
        );
        fs::write(root.join("src/discover.rs"), discover_ok).unwrap();

        let ws = test_workspace(&root);
        // 1. Benign case: shadowed closure param in def mod + unimported bare `label` inside
        //    nested `opaque_json!` in `discover.rs` MUST succeed without false abort, AND
        //    `assert_eq!(label(...))` / `assert_eq!(crate::history::label(...))` are renamed!
        let idx = Index::open(&ws).unwrap();
        let plan =
            plan_symbol_rename(&ws, &idx, "demo::label::label", "cmd_label", None, true).unwrap();
        assert_eq!(plan.files.len(), 3, "{:?}", plan.files);
        apply_symbol_rename(&ws, &plan).unwrap();

        let label_after = fs::read_to_string(root.join("src/label.rs")).unwrap();
        let history_after = fs::read_to_string(root.join("src/history.rs")).unwrap();
        let discover_after = fs::read_to_string(root.join("src/discover.rs")).unwrap();
        assert!(
            label_after.contains("pub fn cmd_label(words: &[&str])"),
            "{label_after}"
        );
        assert!(
            label_after.contains("assert_eq!(cmd_label(&[\"git\"]), \"git\");"),
            "{label_after}"
        );
        assert!(
            label_after.contains("opaque_json!({ \"label\": label })"),
            "{label_after}"
        );
        assert!(
            history_after.contains("pub use crate::label::cmd_label;"),
            "{history_after}"
        );
        assert!(
            discover_after.contains("assert_eq!(crate::history::cmd_label(words), \"git\");"),
            "{discover_after}"
        );
        assert!(
            discover_after.contains("crate::history::cmd_label(words)"),
            "{discover_after}"
        );
        assert!(
            discover_after.contains("\"label\": label,"),
            "{discover_after}"
        );

        // 2. Soundness check A: unshadowed in-scope bare call inside opaque macro MUST refuse.
        fs::write(
            root.join("src/label.rs"),
            format!(
                "{label_after}\npub fn real_bare_macro() {{ let _ = opaque_json!({{ \"x\": cmd_label(&[]) }}); }}\n"
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &idx,
            "demo::label::cmd_label",
            "cmd_label_v2",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("opaque_json!"), "{err}");
        fs::write(root.join("src/label.rs"), &label_after).unwrap();

        // 3. Soundness check B: qualified path via re-export inside opaque macro MUST refuse
        //    even in a file that never imported bare `cmd_label` AND even with a local shadow!
        fs::write(
            root.join("src/discover.rs"),
            concat!(
                "use crate::history;\n",
                "pub fn real_qual_macro(cmd_label: &str) {\n",
                "    let _ = cmd_label;\n",
                "    let _ = opaque_json!({ \"x\": history::cmd_label(&[\"git\"]) });\n",
                "}\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &idx,
            "demo::label::cmd_label",
            "cmd_label_v2",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("opaque_json!"), "{err}");
        assert!(err.contains("src/discover.rs:4"), "{err}");

        // 4. Soundness check C: leading-colon path after a keyword (`return ::demo::history::cmd_label`)
        //    inside an opaque macro MUST also refuse.
        fs::write(
            root.join("src/discover.rs"),
            concat!(
                "pub fn real_global_macro() -> String {\n",
                "    opaque_block!(return ::demo::history::cmd_label(&[\"git\"]))\n",
                "}\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &idx,
            "demo::label::cmd_label",
            "cmd_label_v2",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("opaque_block!"), "{err}");
    }

    #[test]
    fn rename_rust_macro_dot_access_skips_free_fn_but_refuses_method() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "pub struct Entry { pub target: i32 }\n",
                "pub fn target() -> i32 { 1 }\n",
                "pub fn use_dot_in_macro(entry: &Entry) -> i32 {\n",
                "    let _ = opaque_json!({ \"val\": entry.target });\n",
                "    target()\n",
                "}\n",
                "pub struct Svc;\n",
                "impl Svc {\n",
                "    pub fn compute(&self) -> i32 { 2 }\n",
                "}\n",
                "pub fn call_method_in_macro(svc: &Svc) {\n",
                "    let _ = opaque_json!({ \"val\": svc.compute() });\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        // 1. Free function `target`: `entry.target` inside `opaque_json!` is field access,
        //    NOT a call to free fn `target`, so rename succeeds cleanly!
        let idx = Index::open(&ws).unwrap();
        let fn_plan =
            plan_symbol_rename(&ws, &idx, "demo::target", "target_fn", None, true).unwrap();
        apply_symbol_rename(&ws, &fn_plan).unwrap();
        let after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(after.contains("pub fn target_fn() -> i32 { 1 }"), "{after}");
        assert!(
            after.contains("opaque_json!({ \"val\": entry.target })"),
            "{after}"
        );
        assert!(after.contains("    target_fn()\n"), "{after}");

        // 2. Method `Svc::compute`: `svc.compute()` inside `opaque_json!` COULD call `Svc::compute`,
        //    so rename MUST soundly refuse!
        let idx = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(&ws, &idx, "demo::Svc::compute", "run_compute", None, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("opaque_json!"), "{err}");
        assert!(err.contains("src/lib.rs:12"), "{err}");
    }

    #[test]
    fn rename_rust_cross_crate_reexport_chain_updates_downstream_and_super_imports() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("crates/core_pkg/src")).unwrap();
        fs::create_dir_all(root.join("crates/mid_pkg/src/source")).unwrap();
        fs::create_dir_all(root.join("crates/app_pkg/src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/core_pkg\", \"crates/mid_pkg\", \"crates/app_pkg\"]\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/core_pkg/Cargo.toml"),
            "[package]\nname = \"core_pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(root.join("crates/core_pkg/src/lib.rs"), "pub mod text;\n").unwrap();
        fs::write(
            root.join("crates/core_pkg/src/text.rs"),
            "pub fn fmt_size(n: u64) -> String { n.to_string() }\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/mid_pkg/Cargo.toml"),
            "[package]\nname = \"mid_pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(root.join("crates/mid_pkg/src/lib.rs"), "pub mod source;\n").unwrap();
        fs::write(
            root.join("crates/mid_pkg/src/source/mod.rs"),
            "pub mod sub;\npub use core_pkg::text::fmt_size;\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/mid_pkg/src/source/sub.rs"),
            "use super::fmt_size;\npub fn render(n: u64) -> String { fmt_size(n) }\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/app_pkg/Cargo.toml"),
            "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/app_pkg/src/lib.rs"),
            concat!(
                "use mid_pkg::source::fmt_size;\n",
                "pub fn show(n: u64) -> String { fmt_size(n) }\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n",
                "    #[test]\n",
                "    fn works() { assert_eq!(fmt_size(7), \"7\"); }\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(
            &ws,
            &idx,
            "core_pkg::text::fmt_size",
            "human_size",
            None,
            true,
        )
        .unwrap();
        assert_eq!(plan.files.len(), 4, "{:?}", plan.files);
        apply_symbol_rename(&ws, &plan).unwrap();

        let core_after = fs::read_to_string(root.join("crates/core_pkg/src/text.rs")).unwrap();
        let mid_mod_after =
            fs::read_to_string(root.join("crates/mid_pkg/src/source/mod.rs")).unwrap();
        let mid_sub_after =
            fs::read_to_string(root.join("crates/mid_pkg/src/source/sub.rs")).unwrap();
        let app_after = fs::read_to_string(root.join("crates/app_pkg/src/lib.rs")).unwrap();
        assert!(
            core_after.contains("pub fn human_size(n: u64)"),
            "{core_after}"
        );
        assert!(
            mid_mod_after.contains("pub use core_pkg::text::human_size;"),
            "{mid_mod_after}"
        );
        assert!(
            mid_sub_after.contains(
                "use super::human_size;\npub fn render(n: u64) -> String { human_size(n) }"
            ),
            "{mid_sub_after}"
        );
        assert!(
            app_after.contains("use mid_pkg::source::human_size;"),
            "{app_after}"
        );
        assert!(
            app_after.contains("pub fn show(n: u64) -> String { human_size(n) }"),
            "{app_after}"
        );
        assert!(
            app_after.contains("assert_eq!(human_size(7), \"7\");"),
            "{app_after}"
        );
    }

    #[test]
    fn rename_tsx_jsx_components_member_tags_intrinsic_html_and_props() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/cards.tsx"),
            concat!(
                "export function OrderCard(props: { title: string }) {\n",
                "  return <div><span>{props.title}</span></div>;\n",
                "}\n",
                "export function div(a: number, b: number): number {\n",
                "  return a / b;\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/other.tsx"),
            "export function OrderCard(props: { title: string }) {\n  return <span>{props.title}</span>;\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/page.tsx"),
            concat!(
                "import { OrderCard, div } from \"./cards\";\n",
                "import * as Components from \"./cards\";\n",
                "import * as Other from \"./other\";\n",
                "\n",
                "export function Page() {\n",
                "  return (\n",
                "    <div OrderCard={OrderCard} xml:OrderCard=\"keep\">\n",
                "      <OrderCard title=\"self\" />\n",
                "      <OrderCard title=\"pair\"><span>{div(8, 2)}</span></OrderCard>\n",
                "      <Components.OrderCard title=\"ns-self\" />\n",
                "      <Components.OrderCard title=\"ns-pair\"><div>ok</div></Components.OrderCard>\n",
                "      <Other.OrderCard title=\"other\" />\n",
                "      <svg:OrderCard />\n",
                "    </div>\n",
                "  );\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(
            &ws,
            &idx,
            "src/cards.tsx::OrderCard",
            "InvoiceCard",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let cards_after = fs::read_to_string(root.join("src/cards.tsx")).unwrap();
        let page_after = fs::read_to_string(root.join("src/page.tsx")).unwrap();
        let other_after = fs::read_to_string(root.join("src/other.tsx")).unwrap();
        assert!(
            cards_after.contains("export function InvoiceCard(props: { title: string })"),
            "{cards_after}"
        );
        assert_eq!(
            page_after,
            concat!(
                "import { InvoiceCard, div } from \"./cards\";\n",
                "import * as Components from \"./cards\";\n",
                "import * as Other from \"./other\";\n",
                "\n",
                "export function Page() {\n",
                "  return (\n",
                "    <div OrderCard={InvoiceCard} xml:OrderCard=\"keep\">\n",
                "      <InvoiceCard title=\"self\" />\n",
                "      <InvoiceCard title=\"pair\"><span>{div(8, 2)}</span></InvoiceCard>\n",
                "      <Components.InvoiceCard title=\"ns-self\" />\n",
                "      <Components.InvoiceCard title=\"ns-pair\"><div>ok</div></Components.InvoiceCard>\n",
                "      <Other.OrderCard title=\"other\" />\n",
                "      <svg:OrderCard />\n",
                "    </div>\n",
                "  );\n",
                "}\n",
            )
        );
        assert!(
            other_after.contains("export function OrderCard"),
            "{other_after}"
        );

        // Guard: renaming a JSX component tag to lowercase must fail closed without touching files.
        let idx = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &idx,
            "src/cards.tsx::InvoiceCard",
            "invoiceCard",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("intrinsic HTML elements"), "{err}");
        assert_eq!(
            fs::read_to_string(root.join("src/page.tsx")).unwrap(),
            page_after
        );

        // Renaming a lowercase helper `div` -> `divide` must NEVER touch intrinsic `<div>` tags.
        let idx = Index::open(&ws).unwrap();
        let div_plan =
            plan_symbol_rename(&ws, &idx, "src/cards.tsx::div", "divide", None, true).unwrap();
        apply_symbol_rename(&ws, &div_plan).unwrap();
        let cards_div = fs::read_to_string(root.join("src/cards.tsx")).unwrap();
        let page_div = fs::read_to_string(root.join("src/page.tsx")).unwrap();
        assert!(
            cards_div.contains("export function divide(a: number, b: number)"),
            "{cards_div}"
        );
        assert!(
            cards_div.contains("return <div><span>{props.title}</span></div>;"),
            "{cards_div}"
        );
        assert!(
            page_div.contains("import { InvoiceCard, divide } from \"./cards\";"),
            "{page_div}"
        );
        assert!(
            page_div.contains("<span>{divide(8, 2)}</span>"),
            "{page_div}"
        );
        assert!(
            page_div.contains("<div OrderCard={InvoiceCard}")
                && page_div.contains("<div>ok</div>")
                && page_div.contains("</div>"),
            "{page_div}"
        );
    }

    #[test]
    fn rename_ts_import_type_barrels_aliases_local_exports_tsconfig_and_nodenext() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("tsconfig.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"],"@models":["src/types.ts"]}}}"#,
        )
        .unwrap();
        fs::write(
            root.join("src/types.ts"),
            concat!(
                "export interface Order {\n",
                "  id: string;\n",
                "}\n",
                "function formatOrder(order: Order): string {\n",
                "  return order.id;\n",
                "}\n",
                "export { formatOrder };\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/other.ts"),
            "export interface Order {\n  code: number;\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/barrel.ts"),
            concat!(
                "export type { Order } from \"./types.js\";\n",
                "export { Order as LegacyOrder } from \"./types.js\";\n",
                "import { formatOrder } from \"@models\";\n",
                "export { formatOrder };\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/consumer.ts"),
            concat!(
                "import type { Order } from \"./barrel.js\";\n",
                "import { type Order as AliasedOrder, formatOrder } from \"@/barrel\";\n",
                "import type * as Types from \"@/types.js\";\n",
                "import type * as Other from \"./other\";\n",
                "\n",
                "export function render(a: Order, b: AliasedOrder, c: Types.Order, d: Other.Order): string {\n",
                "  return formatOrder(a) + b.id + c.id + String(d.code);\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/alias_only.ts"),
            concat!(
                "import { Order as LegacyOrder } from \"@models\";\n",
                "type Order = number;\n",
                "export function check(a: LegacyOrder, b: Order): [LegacyOrder, Order] {\n",
                "  return [a, b];\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        // 1. Rename interface `Order` -> `Invoice` across NodeNext `.js`, `import type`,
        //    `export type`, `Types.Order` (`nested_type_identifier`), and `@models` fixed alias.
        let idx = Index::open(&ws).unwrap();
        let order_plan =
            plan_symbol_rename(&ws, &idx, "src/types.ts::Order", "Invoice", None, true).unwrap();
        apply_symbol_rename(&ws, &order_plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("src/types.ts")).unwrap(),
            concat!(
                "export interface Invoice {\n",
                "  id: string;\n",
                "}\n",
                "function formatOrder(order: Invoice): string {\n",
                "  return order.id;\n",
                "}\n",
                "export { formatOrder };\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/barrel.ts")).unwrap(),
            concat!(
                "export type { Invoice } from \"./types.js\";\n",
                "export { Invoice as LegacyOrder } from \"./types.js\";\n",
                "import { formatOrder } from \"@models\";\n",
                "export { formatOrder };\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/consumer.ts")).unwrap(),
            concat!(
                "import type { Invoice } from \"./barrel.js\";\n",
                "import { type Invoice as AliasedOrder, formatOrder } from \"@/barrel\";\n",
                "import type * as Types from \"@/types.js\";\n",
                "import type * as Other from \"./other\";\n",
                "\n",
                "export function render(a: Invoice, b: AliasedOrder, c: Types.Invoice, d: Other.Order): string {\n",
                "  return formatOrder(a) + b.id + c.id + String(d.code);\n",
                "}\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/alias_only.ts")).unwrap(),
            concat!(
                "import { Invoice as LegacyOrder } from \"@models\";\n",
                "type Order = number;\n",
                "export function check(a: LegacyOrder, b: Order): [LegacyOrder, Order] {\n",
                "  return [a, b];\n",
                "}\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/other.ts")).unwrap(),
            "export interface Order {\n  code: number;\n}\n"
        );

        // 2. Rename `formatOrder` -> `renderOrder` through local `export { formatOrder }`
        //    and two-step barrel `import { formatOrder } from "@models"; export { formatOrder };`.
        let idx = Index::open(&ws).unwrap();
        let fmt_plan = plan_symbol_rename(
            &ws,
            &idx,
            "src/types.ts::formatOrder",
            "renderOrder",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &fmt_plan).unwrap();

        assert!(
            fs::read_to_string(root.join("src/types.ts"))
                .unwrap()
                .contains("function renderOrder(order: Invoice): string {\n  return order.id;\n}\nexport { renderOrder };"),
        );
        assert!(
            fs::read_to_string(root.join("src/barrel.ts"))
                .unwrap()
                .contains("import { renderOrder } from \"@models\";\nexport { renderOrder };"),
        );
        let consumer_after = fs::read_to_string(root.join("src/consumer.ts")).unwrap();
        assert!(
            consumer_after.contains(
                "import { type Invoice as AliasedOrder, renderOrder } from \"@/barrel\";"
            ),
            "{consumer_after}"
        );
        assert!(
            consumer_after.contains("return renderOrder(a) + b.id + c.id + String(d.code);"),
            "{consumer_after}"
        );
    }

    #[test]
    fn rename_python_decorators_relative_imports_aliases_classmethod_and_super() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("pkg/sub")).unwrap();
        fs::create_dir_all(root.join("models")).unwrap();

        // Part A: Decorators, relative imports, and alias preservation.
        fs::write(
            root.join("pkg/__init__.py"),
            "from .utils import my_decorator, helper\n",
        )
        .unwrap();
        fs::write(
            root.join("pkg/utils.py"),
            concat!(
                "def my_decorator(fn=None, *, arg=0):\n",
                "    return fn\n",
                "\n",
                "\n",
                "def helper(x):\n",
                "    return x + 1\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("pkg/app.py"),
            concat!(
                "from . import my_decorator, helper\n",
                "from .utils import helper as h\n",
                "\n",
                "\n",
                "@my_decorator\n",
                "def alpha():\n",
                "    return helper(1) + h(2)\n",
                "\n",
                "\n",
                "@my_decorator(arg=1)\n",
                "def beta():\n",
                "    return helper(3)\n",
            ),
        )
        .unwrap();
        fs::write(root.join("pkg/sub/__init__.py"), "").unwrap();
        fs::write(
            root.join("pkg/sub/worker.py"),
            concat!(
                "import pkg\n",
                "from ..utils import my_decorator as dec, helper\n",
                "from .. import utils\n",
                "\n",
                "\n",
                "@pkg.my_decorator\n",
                "def one():\n",
                "    return helper(1)\n",
                "\n",
                "\n",
                "@utils.my_decorator(arg=2)\n",
                "def two():\n",
                "    return 2\n",
                "\n",
                "\n",
                "@dec\n",
                "def three():\n",
                "    return 3\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("pkg/alias_shadow.py"),
            concat!(
                "from pkg import helper as h\n",
                "\n",
                "\n",
                "def helper():\n",
                "    return 99\n",
                "\n",
                "\n",
                "def run():\n",
                "    return h(1) + helper()\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let dec_plan = plan_symbol_rename(
            &ws,
            &idx,
            "pkg/utils.py::my_decorator",
            "audit_wrap",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &dec_plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("pkg/app.py")).unwrap(),
            concat!(
                "from . import audit_wrap, helper\n",
                "from .utils import helper as h\n",
                "\n",
                "\n",
                "@audit_wrap\n",
                "def alpha():\n",
                "    return helper(1) + h(2)\n",
                "\n",
                "\n",
                "@audit_wrap(arg=1)\n",
                "def beta():\n",
                "    return helper(3)\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/sub/worker.py")).unwrap(),
            concat!(
                "import pkg\n",
                "from ..utils import audit_wrap as dec, helper\n",
                "from .. import utils\n",
                "\n",
                "\n",
                "@pkg.audit_wrap\n",
                "def one():\n",
                "    return helper(1)\n",
                "\n",
                "\n",
                "@utils.audit_wrap(arg=2)\n",
                "def two():\n",
                "    return 2\n",
                "\n",
                "\n",
                "@dec\n",
                "def three():\n",
                "    return 3\n",
            )
        );

        let idx = Index::open(&ws).unwrap();
        let helper_plan =
            plan_symbol_rename(&ws, &idx, "pkg/utils.py::helper", "compute", None, true).unwrap();
        apply_symbol_rename(&ws, &helper_plan).unwrap();

        assert!(
            fs::read_to_string(root.join("pkg/app.py"))
                .unwrap()
                .contains("from . import audit_wrap, compute\nfrom .utils import compute as h\n"),
        );
        assert!(
            fs::read_to_string(root.join("pkg/app.py"))
                .unwrap()
                .contains("return compute(1) + h(2)"),
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/alias_shadow.py")).unwrap(),
            concat!(
                "from pkg import compute as h\n",
                "\n",
                "\n",
                "def helper():\n",
                "    return 99\n",
                "\n",
                "\n",
                "def run():\n",
                "    return h(1) + helper()\n",
            )
        );

        // Part B: `@classmethod` (`cls.validate()`) and `super().validate()` in subclasses.
        fs::write(root.join("models/__init__.py"), "").unwrap();
        fs::write(
            root.join("models/base.py"),
            concat!(
                "class Base:\n",
                "    @classmethod\n",
                "    def validate(cls, x: int) -> bool:\n",
                "        return x > 0\n",
                "\n",
                "    @classmethod\n",
                "    def check_cls(cls, x: int) -> bool:\n",
                "        return cls.validate(x)\n",
                "\n",
                "    def run(self, x: int) -> bool:\n",
                "        return self.validate(x)\n",
                "\n",
                "\n",
                "class Unrelated:\n",
                "    def validate(self, x: int) -> bool:\n",
                "        return False\n",
                "\n",
                "\n",
                "class UnrelatedChild(Unrelated):\n",
                "    def go(self, x: int) -> bool:\n",
                "        return super().validate(x)\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("models/sub.py"),
            concat!(
                "from .base import Base\n",
                "\n",
                "\n",
                "class Child(Base):\n",
                "    def check(self, x: int) -> bool:\n",
                "        return super().validate(x) and super(Child, self).validate(x)\n",
                "\n",
                "    @classmethod\n",
                "    def check_from_cls(cls, x: int) -> bool:\n",
                "        return cls.validate(x) and super().validate(x)\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("models/mod_sub.py"),
            concat!(
                "from . import base\n",
                "\n",
                "\n",
                "class ModChild(base.Base):\n",
                "    def check(self, x: int) -> bool:\n",
                "        return super().validate(x)\n",
            ),
        )
        .unwrap();

        let idx = Index::open(&ws).unwrap();
        let mplan = plan_symbol_rename(
            &ws,
            &idx,
            "models/base.py::Base::validate",
            "verify",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &mplan).unwrap();

        let base_after = fs::read_to_string(root.join("models/base.py")).unwrap();
        let sub_after = fs::read_to_string(root.join("models/sub.py")).unwrap();
        let mod_sub_after = fs::read_to_string(root.join("models/mod_sub.py")).unwrap();
        assert_eq!(
            base_after,
            concat!(
                "class Base:\n",
                "    @classmethod\n",
                "    def verify(cls, x: int) -> bool:\n",
                "        return x > 0\n",
                "\n",
                "    @classmethod\n",
                "    def check_cls(cls, x: int) -> bool:\n",
                "        return cls.verify(x)\n",
                "\n",
                "    def run(self, x: int) -> bool:\n",
                "        return self.verify(x)\n",
                "\n",
                "\n",
                "class Unrelated:\n",
                "    def validate(self, x: int) -> bool:\n",
                "        return False\n",
                "\n",
                "\n",
                "class UnrelatedChild(Unrelated):\n",
                "    def go(self, x: int) -> bool:\n",
                "        return super().validate(x)\n",
            )
        );
        assert_eq!(
            sub_after,
            concat!(
                "from .base import Base\n",
                "\n",
                "\n",
                "class Child(Base):\n",
                "    def check(self, x: int) -> bool:\n",
                "        return super().verify(x) and super(Child, self).verify(x)\n",
                "\n",
                "    @classmethod\n",
                "    def check_from_cls(cls, x: int) -> bool:\n",
                "        return cls.verify(x) and super().verify(x)\n",
            )
        );
        assert_eq!(
            mod_sub_after,
            concat!(
                "from . import base\n",
                "\n",
                "\n",
                "class ModChild(base.Base):\n",
                "    def check(self, x: int) -> bool:\n",
                "        return super().verify(x)\n",
            )
        );

        // Multiple inheritance `super().verify()` must fail closed (MRO could hit Mixin).
        fs::write(
            root.join("models/multi.py"),
            concat!(
                "from .base import Base\n",
                "\n",
                "\n",
                "class Mixin:\n",
                "    pass\n",
                "\n",
                "\n",
                "class Multi(Mixin, Base):\n",
                "    def check(self, x: int) -> bool:\n",
                "        return super().verify(x)\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &idx,
            "models/base.py::Base::verify",
            "ensure_valid",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("super().verify"), "{err}");
        assert!(err.contains("models/multi.py:10"), "{err}");
        assert_eq!(
            fs::read_to_string(root.join("models/base.py")).unwrap(),
            base_after
        );
    }

    #[test]
    fn rename_go_same_package_multifile_tests_and_struct_embedding() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("server")).unwrap();
        fs::create_dir_all(root.join("cmd")).unwrap();
        fs::write(root.join("go.mod"), "module example.com/app\n\ngo 1.22\n").unwrap();
        fs::write(
            root.join("server/server.go"),
            concat!(
                "package server\n",
                "\n",
                "type Server struct{}\n",
                "\n",
                "func NewServer() (*Server, error) {\n",
                "\treturn &Server{}, nil\n",
                "}\n",
                "\n",
                "func (s *Server) Save() error {\n",
                "\treturn nil\n",
                "}\n",
                "\n",
                "func Start() error {\n",
                "\treturn nil\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("server/app.go"),
            concat!(
                "package server\n",
                "\n",
                "type App struct {\n",
                "\t*Server\n",
                "}\n",
                "\n",
                "type ShadowApp struct {\n",
                "\t*Server\n",
                "}\n",
                "\n",
                "func (a *ShadowApp) Save() error {\n",
                "\treturn a.Server.Save()\n",
                "}\n",
                "\n",
                "type Other struct{}\n",
                "\n",
                "func (o *Other) Save() error {\n",
                "\treturn nil\n",
                "}\n",
                "\n",
                "func Run() error {\n",
                "\t_ = Start()\n",
                "\ts := &Server{}\n",
                "\t_ = s.Save()\n",
                "\ts2, _ := NewServer()\n",
                "\t_ = s2.Save()\n",
                "\tapp := &App{Server: s}\n",
                "\t_ = app.Save()\n",
                "\t_ = app.Server.Save()\n",
                "\tsh := &ShadowApp{Server: s}\n",
                "\t_ = sh.Save()\n",
                "\treturn (&Other{}).Save()\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("server/internal_test.go"),
            concat!(
                "package server\n",
                "\n",
                "func TestInternal() {\n",
                "\t_ = Start()\n",
                "\ts := &Server{}\n",
                "\t_ = s.Save()\n",
                "\tapp := &App{Server: s}\n",
                "\t_ = app.Save()\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("server/server_test.go"),
            concat!(
                "package server_test\n",
                "\n",
                "import srv \"example.com/app/server\"\n",
                "\n",
                "type Server struct{}\n",
                "\n",
                "func (s *Server) Save() error { return nil }\n",
                "\n",
                "func TestExternal() {\n",
                "\t_ = srv.Start()\n",
                "\ts, _ := srv.NewServer()\n",
                "\t_ = s.Save()\n",
                "\tapp := &srv.App{Server: s}\n",
                "\t_ = app.Save()\n",
                "\t_ = (&Server{}).Save()\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("cmd/main.go"),
            concat!(
                "package main\n",
                "\n",
                "import \"example.com/app/server\"\n",
                "\n",
                "type Wrapper struct {\n",
                "\t*server.Server\n",
                "}\n",
                "\n",
                "func main() {\n",
                "\tw := &Wrapper{Server: &server.Server{}}\n",
                "\t_ = w.Save()\n",
                "\t_ = w.Server.Save()\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);

        // 1. Rename package-level function `Start` -> `Boot` across same-package files,
        //    internal test (`package server`), and external test (`package server_test`).
        let idx = Index::open(&ws).unwrap();
        let fn_plan =
            plan_symbol_rename(&ws, &idx, "server/server.go::Start", "Boot", None, true).unwrap();
        apply_symbol_rename(&ws, &fn_plan).unwrap();

        assert!(
            fs::read_to_string(root.join("server/app.go"))
                .unwrap()
                .contains("_ = Boot()"),
        );
        assert!(
            fs::read_to_string(root.join("server/internal_test.go"))
                .unwrap()
                .contains("_ = Boot()"),
        );
        assert!(
            fs::read_to_string(root.join("server/server_test.go"))
                .unwrap()
                .contains("_ = srv.Boot()"),
        );

        // 2. Same-package collision: renaming `Boot` -> `Run` (defined in `server/app.go`) fails closed.
        let idx = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(&ws, &idx, "server/server.go::Boot", "Run", None, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("name collision"), "{err}");
        assert!(err.contains("Go package `server`"), "{err}");

        // 3. Rename method `Server.Save` -> `Persist` across receiver vars, constructors,
        //    same-package & cross-package struct embedding, while preserving shadowing & unrelated types.
        let idx = Index::open(&ws).unwrap();
        let mplan = plan_symbol_rename(
            &ws,
            &idx,
            "server/server.go::Save@server/server.go:9",
            "Persist",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &mplan).unwrap();

        let server_after = fs::read_to_string(root.join("server/server.go")).unwrap();
        let app_after = fs::read_to_string(root.join("server/app.go")).unwrap();
        let internal_after = fs::read_to_string(root.join("server/internal_test.go")).unwrap();
        let external_after = fs::read_to_string(root.join("server/server_test.go")).unwrap();
        let main_after = fs::read_to_string(root.join("cmd/main.go")).unwrap();

        assert!(
            server_after.contains("func (s *Server) Persist() error"),
            "{server_after}"
        );
        assert!(
            app_after
                .contains("func (a *ShadowApp) Save() error {\n\treturn a.Server.Persist()\n}"),
            "{app_after}"
        );
        assert!(
            app_after.contains("func (o *Other) Save() error"),
            "{app_after}"
        );
        assert!(
            app_after.contains("_ = s.Persist()\n\ts2, _ := NewServer()\n\t_ = s2.Persist()\n\tapp := &App{Server: s}\n\t_ = app.Persist()\n\t_ = app.Server.Persist()\n\tsh := &ShadowApp{Server: s}\n\t_ = sh.Save()\n\treturn (&Other{}).Save()"),
            "{app_after}"
        );
        assert!(
            internal_after
                .contains("_ = s.Persist()\n\tapp := &App{Server: s}\n\t_ = app.Persist()"),
            "{internal_after}"
        );
        assert!(
            external_after.contains("func (s *Server) Save() error { return nil }")
                && external_after.contains("_ = s.Persist()\n\tapp := &srv.App{Server: s}\n\t_ = app.Persist()\n\t_ = (&Server{}).Save()"),
            "{external_after}"
        );
        assert!(
            main_after.contains("_ = w.Persist()\n\t_ = w.Server.Persist()"),
            "{main_after}"
        );

        // 4. Shallower external embed potentially shadowing deeper `*Server` must fail closed.
        fs::write(
            root.join("server/ambig.go"),
            concat!(
                "package server\n",
                "\n",
                "import \"sync\"\n",
                "\n",
                "type Inner struct { *Server }\n",
                "type Risky struct {\n",
                "\tsync.Mutex\n",
                "\t*Inner\n",
                "}\n",
                "\n",
                "func CallRisky(r *Risky) error {\n",
                "\treturn r.Persist()\n",
                "}\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let err = plan_symbol_rename(
            &ws,
            &idx,
            "server/server.go::Persist@server/server.go:9",
            "Commit",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("r.Persist"), "{err}");
        assert!(err.contains("server/ambig.go:12"), "{err}");
        assert_eq!(
            fs::read_to_string(root.join("server/server.go")).unwrap(),
            server_after
        );
    }

    #[test]
    fn rename_rust_struct_field_shorthand_pat_modifiers_and_owner_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "pub mod other;\n",
                "pub struct Config {\n",
                "    pub bar: i32,\n",
                "    pub keep: i32,\n",
                "}\n",
                "impl Config {\n",
                "    pub fn get(&self) -> i32 { self.bar }\n",
                "}\n",
                "impl std::fmt::Display for Config {\n",
                "    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n",
                "        write!(f, \"{}\", self.bar)\n",
                "    }\n",
                "}\n",
                "pub fn build(bar: i32, keep: i32) -> Config {\n",
                "    Config { bar, keep }\n",
                "}\n",
                "pub fn destructure(mut cfg: Config) -> i32 {\n",
                "    let a = cfg.bar;\n",
                "    let Config { bar, .. } = cfg;\n",
                "    let Config { mut bar, keep: _ } = Config { bar: a, keep: 0 };\n",
                "    bar += 1;\n",
                "    let r = match &cfg {\n",
                "        Config { ref bar, .. } => *bar,\n",
                "    };\n",
                "    let m = match &mut cfg {\n",
                "        Config { ref mut bar, .. } => *bar,\n",
                "    };\n",
                "    a + bar + r + m\n",
                "}\n",
            ),
        )
        .unwrap();
        let other_orig = concat!(
            "pub struct Other { pub bar: i32 }\n",
            "pub fn use_other(bar: i32) -> i32 {\n",
            "    let o = Other { bar };\n",
            "    let Other { bar } = o;\n",
            "    o.bar + bar\n",
            "}\n",
        );
        fs::write(root.join("src/other.rs"), other_orig).unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();

        // Collision with existing sibling field `keep` fails closed without writing.
        let coll = plan_symbol_rename(&ws, &idx, "demo::Config::bar", "keep", None, true)
            .unwrap_err()
            .to_string();
        assert!(coll.contains("name collision"), "{coll}");

        // Rename `Config::bar` -> `new_bar`: expands every shorthand literal & pattern cleanly
        // without corrupting local variables or `Other`'s `bar` field.
        let plan =
            plan_symbol_rename(&ws, &idx, "demo::Config::bar", "new_bar", None, true).unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let lib_after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
        assert!(lib_after.contains("pub new_bar: i32,"), "{lib_after}");
        assert!(lib_after.contains("self.new_bar"), "{lib_after}");
        assert!(
            lib_after.contains("write!(f, \"{}\", self.new_bar)"),
            "{lib_after}"
        );
        assert!(
            lib_after.contains("Config { new_bar: bar, keep }"),
            "{lib_after}"
        );
        assert!(lib_after.contains("let a = cfg.new_bar;"), "{lib_after}");
        assert!(
            lib_after.contains("let Config { new_bar: bar, .. } = cfg;"),
            "{lib_after}"
        );
        assert!(
            lib_after.contains(
                "let Config { new_bar: mut bar, keep: _ } = Config { new_bar: a, keep: 0 };"
            ),
            "{lib_after}"
        );
        assert!(
            lib_after.contains("Config { new_bar: ref bar, .. } => *bar,"),
            "{lib_after}"
        );
        assert!(
            lib_after.contains("Config { new_bar: ref mut bar, .. } => *bar,"),
            "{lib_after}"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/other.rs")).unwrap(),
            other_orig
        );

        // Ambiguous receiver `.new_bar` when `Other` also defines `new_bar` fails closed.
        fs::write(
            root.join("src/other.rs"),
            "pub struct Other { pub new_bar: i32 }\nfn mystery() -> crate::Config { crate::Config { new_bar: 1, keep: 2 } }\npub fn ambig() -> i32 { mystery().new_bar }\n",
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let ambig = plan_symbol_rename(&ws, &idx, "demo::Config::new_bar", "val", None, true)
            .unwrap_err()
            .to_string();
        assert!(ambig.contains("ambiguous field access"), "{ambig}");
    }

    #[test]
    fn rename_rust_enum_variant_across_match_patterns_and_use_imports() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub mod status;\npub mod other;\npub mod user;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/status.rs"),
            concat!(
                "pub enum Status {\n",
                "    Active,\n",
                "    Pending(i32),\n",
                "    Detailed { code: i32 },\n",
                "    Idle,\n",
                "}\n",
                "impl Status {\n",
                "    pub fn is_active(&self) -> bool {\n",
                "        matches!(self, Self::Active)\n",
                "    }\n",
                "    pub fn detail(code: i32) -> Self {\n",
                "        Self::Detailed { code }\n",
                "    }\n",
                "}\n",
            ),
        )
        .unwrap();
        let other_orig = concat!(
            "pub enum OtherEnum { Active, Done }\n",
            "pub fn check(o: OtherEnum) -> bool {\n",
            "    use OtherEnum::Active;\n",
            "    matches!(o, Active | OtherEnum::Active)\n",
            "}\n",
        );
        fs::write(root.join("src/other.rs"), other_orig).unwrap();
        fs::write(
            root.join("src/user.rs"),
            concat!(
                "use crate::status::Status;\n",
                "use crate::status::Status::Active;\n",
                "pub mod aliased {\n",
                "    use crate::status::Status::{Active as Act, Idle};\n",
                "    pub fn mk() -> (crate::status::Status, crate::status::Status) { (Act, Idle) }\n",
                "}\n",
                "pub mod globbed {\n",
                "    use crate::status::Status::*;\n",
                "    pub fn code(s: crate::status::Status) -> i32 {\n",
                "        if let Active = s { return 1; }\n",
                "        let Active = s else { return 0; };\n",
                "        match Active {\n",
                "            Active => 2,\n",
                "            Idle => 3,\n",
                "        }\n",
                "    }\n",
                "}\n",
                "pub mod unimported_catchall {\n",
                "    #[allow(non_snake_case)]\n",
                "    pub fn catch(n: i32) -> i32 {\n",
                "        match n {\n",
                "            Active => Active + 1,\n",
                "        }\n",
                "    }\n",
                "}\n",
                "pub fn inspect(s: Status) -> i32 {\n",
                "    match s {\n",
                "        Active => 1,\n",
                "        Status::Idle => 0,\n",
                "    }\n",
                "}\n",
                "pub fn qual() -> Status { Status::Active }\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();

        // Collision with sibling variant `Idle` fails closed.
        let coll = plan_symbol_rename(
            &ws,
            &idx,
            "demo::status::Status::Active",
            "Idle",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(coll.contains("name collision"), "{coll}");

        let plan = plan_symbol_rename(
            &ws,
            &idx,
            "demo::status::Status::Active",
            "Running",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let status_after = fs::read_to_string(root.join("src/status.rs")).unwrap();
        assert!(status_after.contains("    Running,\n"), "{status_after}");
        assert!(
            status_after.contains("matches!(self, Self::Running)"),
            "{status_after}"
        );
        let user_after = fs::read_to_string(root.join("src/user.rs")).unwrap();
        assert!(
            user_after.contains("use crate::status::Status::Running;"),
            "{user_after}"
        );
        assert!(
            user_after.contains("use crate::status::Status::{Running as Act, Idle};"),
            "{user_after}"
        );
        assert!(
            user_after.contains("if let Running = s { return 1; }"),
            "{user_after}"
        );
        assert!(
            user_after.contains("let Running = s else { return 0; };"),
            "{user_after}"
        );
        assert!(
            user_after.contains("match Running {\n            Running => 2,"),
            "{user_after}"
        );
        assert!(
            user_after.contains("Active => Active + 1,"),
            "unimported catch-all pattern must stay untouched: {user_after}"
        );
        assert!(
            user_after.contains("match s {\n        Running => 1,"),
            "{user_after}"
        );
        assert!(
            user_after.contains("pub fn qual() -> Status { Status::Running }"),
            "{user_after}"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/other.rs")).unwrap(),
            other_orig
        );

        // Also rename struct variant `Status::Detailed` -> `Verbose` across match & constructor.
        fs::write(
            root.join("src/user.rs"),
            format!(
                "{user_after}\npub fn read_detail(s: Status) -> i32 {{\n    use crate::status::Status::Detailed;\n    match s {{\n        Detailed {{ code }} => code,\n        Status::Pending(n) => n,\n        _ => 0,\n    }}\n}}\n"
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let detail_plan = plan_symbol_rename(
            &ws,
            &idx,
            "demo::status::Status::Detailed",
            "Verbose",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &detail_plan).unwrap();
        let status_v = fs::read_to_string(root.join("src/status.rs")).unwrap();
        assert!(status_v.contains("Verbose { code: i32 },"), "{status_v}");
        assert!(status_v.contains("Self::Verbose { code }"), "{status_v}");
        let user_v = fs::read_to_string(root.join("src/user.rs")).unwrap();
        assert!(
            user_v.contains("use crate::status::Status::Verbose;"),
            "{user_v}"
        );
        assert!(user_v.contains("Verbose { code } => code,"), "{user_v}");
    }

    #[test]
    fn rename_rust_trait_method_updates_cross_file_and_integration_test_impls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub mod greeter;\npub mod user;\npub use greeter::Greeter;\n",
        )
        .unwrap();
        fs::write(
            root.join("src/greeter.rs"),
            concat!(
                "pub trait Greeter {\n",
                "    fn greet(&self) -> &'static str;\n",
                "    fn twice(&self) -> String { format!(\"{}{}\", self.greet(), self.greet()) }\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/user.rs"),
            concat!(
                "use crate::greeter::Greeter;\n",
                "pub struct User;\n",
                "impl Greeter for User {\n",
                "    fn greet(&self) -> &'static str { \"hi\" }\n",
                "}\n",
                "pub struct Bot;\n",
                "impl Bot {\n",
                "    pub fn greet(&self) -> &'static str { \"beep\" }\n",
                "}\n",
                "pub fn call_all<G: Greeter>(u: &User, b: &Bot, g: &G, d: &dyn Greeter) -> usize {\n",
                "    u.greet().len() + <User as Greeter>::greet(u).len() + g.greet().len() + d.greet().len() + b.greet().len()\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("tests/it.rs"),
            concat!(
                "use demo::Greeter;\n",
                "struct TestUser;\n",
                "impl Greeter for TestUser {\n",
                "    fn greet(&self) -> &'static str { \"test\" }\n",
                "}\n",
                "#[test]\n",
                "fn works() {\n",
                "    let t = TestUser;\n",
                "    assert_eq!(t.greet(), \"test\");\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(
            &ws,
            &idx,
            "demo::greeter::Greeter::greet",
            "say_hello",
            None,
            true,
        )
        .unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let greeter_after = fs::read_to_string(root.join("src/greeter.rs")).unwrap();
        assert!(
            greeter_after.contains("fn say_hello(&self) -> &'static str;"),
            "{greeter_after}"
        );
        assert!(
            greeter_after.contains("format!(\"{}{}\", self.say_hello(), self.say_hello())"),
            "{greeter_after}"
        );
        let user_after = fs::read_to_string(root.join("src/user.rs")).unwrap();
        assert!(
            user_after.contains("impl Greeter for User {\n    fn say_hello(&self)"),
            "{user_after}"
        );
        assert!(
            user_after.contains("impl Bot {\n    pub fn greet(&self)"),
            "unrelated inherent Bot::greet must stay untouched: {user_after}"
        );
        assert!(
            user_after.contains("u.say_hello().len() + <User as Greeter>::say_hello(u).len() + g.say_hello().len() + d.say_hello().len() + b.greet().len()"),
            "{user_after}"
        );
        let test_after = fs::read_to_string(root.join("tests/it.rs")).unwrap();
        assert!(
            test_after.contains("impl Greeter for TestUser {\n    fn say_hello(&self)"),
            "{test_after}"
        );
        assert!(
            test_after.contains("assert_eq!(t.say_hello(), \"test\");"),
            "{test_after}"
        );
    }

    #[test]
    fn rename_ts_object_shorthand_and_named_import_aliasing_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/a.ts"),
            concat!(
                "export const foo = () => 42;\n",
                "export function old(x: number): number { return x + foo(); }\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/other.ts"),
            "export function newName(): number { return 100; }\n",
        )
        .unwrap();
        fs::write(
            root.join("src/shorthand.ts"),
            concat!(
                "import { foo } from './a';\n",
                "export const obj = { foo };\n",
                "export const explicit = { foo: foo };\n",
                "export function shadowed(foo: number) { return { foo }; }\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/aliased.ts"),
            "import { old as local } from './a';\nexport const r = local(1);\n",
        )
        .unwrap();
        fs::write(
            root.join("src/self_aliased.ts"),
            "import { old as old } from './a';\nexport const r = old(1);\n",
        )
        .unwrap();
        fs::write(
            root.join("src/collide_import.ts"),
            concat!(
                "import { old } from './a';\n",
                "import { newName } from './other';\n",
                "export const r = old(1) + newName();\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/collide_param.ts"),
            concat!(
                "import { old } from './a';\n",
                "export function run(newName: number): number {\n",
                "  return old(1) + newName;\n",
                "}\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/collide_const.ts"),
            concat!(
                "import { old } from './a';\n",
                "const newName = 10;\n",
                "export const r = old(1) + newName;\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/clean.ts"),
            concat!(
                "import { old } from './a';\n",
                "export function run(): number { return old(1); }\n",
                "export function unrelated(newName: number): number { return newName; }\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);

        // 1. Object property shorthand `{ foo }` -> `{ foo: newFoo }` preserves key.
        let idx = Index::open(&ws).unwrap();
        let foo_plan =
            plan_symbol_rename(&ws, &idx, "src/a.ts::foo", "newFoo", None, true).unwrap();
        apply_symbol_rename(&ws, &foo_plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/shorthand.ts")).unwrap(),
            concat!(
                "import { newFoo } from './a';\n",
                "export const obj = { foo: newFoo };\n",
                "export const explicit = { foo: newFoo };\n",
                "export function shadowed(foo: number) { return { foo }; }\n",
            )
        );

        // 2. Named import aliasing (`old as local`, `old as old`, collision -> `newName as old`,
        //    and clean consumer -> `import { newName }`).
        let idx = Index::open(&ws).unwrap();
        let old_plan =
            plan_symbol_rename(&ws, &idx, "src/a.ts::old", "newName", None, true).unwrap();
        apply_symbol_rename(&ws, &old_plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("src/aliased.ts")).unwrap(),
            "import { newName as local } from './a';\nexport const r = local(1);\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/self_aliased.ts")).unwrap(),
            "import { newName as old } from './a';\nexport const r = old(1);\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("src/collide_import.ts")).unwrap(),
            concat!(
                "import { newName as old } from './a';\n",
                "import { newName } from './other';\n",
                "export const r = old(1) + newName();\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/collide_param.ts")).unwrap(),
            concat!(
                "import { newName as old } from './a';\n",
                "export function run(newName: number): number {\n",
                "  return old(1) + newName;\n",
                "}\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/collide_const.ts")).unwrap(),
            concat!(
                "import { newName as old } from './a';\n",
                "const newName = 10;\n",
                "export const r = old(1) + newName;\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/clean.ts")).unwrap(),
            concat!(
                "import { newName } from './a';\n",
                "export function run(): number { return newName(1); }\n",
                "export function unrelated(newName: number): number { return newName; }\n",
            )
        );
    }

    #[test]
    fn rename_python_kwargs_global_keyword_pattern_and_import_aliasing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/__init__.py"), "").unwrap();
        fs::write(root.join("pkg/other.py"), "bar = 50\n").unwrap();
        fs::write(
            root.join("pkg/a.py"),
            concat!(
                "class Point:\n",
                "    def __init__(self, foo):\n",
                "        self.foo = foo\n",
                "\n",
                "def fn(foo=0):\n",
                "    return foo\n",
                "\n",
                "foo = 10\n",
                "\n",
                "def call_it():\n",
                "    return fn(foo=foo)\n",
                "\n",
                "def with_default(foo=foo):\n",
                "    return fn(foo=foo)\n",
                "\n",
                "def with_global():\n",
                "    global foo\n",
                "    foo += 1\n",
                "    return fn(foo=foo)\n",
                "\n",
                "def shadowed():\n",
                "    foo = 99\n",
                "    return fn(foo=foo)\n",
                "\n",
                "def match_pat(p):\n",
                "    match p:\n",
                "        case Point(foo=val):\n",
                "            return val + foo\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("pkg/collide.py"),
            concat!(
                "from pkg.a import foo, fn\n",
                "from pkg.other import bar\n",
                "def run():\n",
                "    return fn(foo=foo) + bar\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("pkg/clean.py"),
            concat!(
                "from pkg.a import foo, fn\n",
                "def run():\n",
                "    return fn(foo=foo)\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(&ws, &idx, "pkg/a.py::foo", "bar", None, true).unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        let a_after = fs::read_to_string(root.join("pkg/a.py")).unwrap();
        assert!(a_after.contains("bar = 10\n"), "{a_after}");
        assert!(
            a_after.contains("def call_it():\n    return fn(foo=bar)\n"),
            "{a_after}"
        );
        assert!(
            a_after.contains("def with_default(foo=bar):\n    return fn(foo=foo)\n"),
            "{a_after}"
        );
        assert!(
            a_after.contains(
                "def with_global():\n    global bar\n    bar += 1\n    return fn(foo=bar)\n"
            ),
            "{a_after}"
        );
        assert!(
            a_after.contains("def shadowed():\n    foo = 99\n    return fn(foo=foo)\n"),
            "{a_after}"
        );
        assert!(
            a_after.contains("case Point(foo=val):\n            return val + bar\n"),
            "{a_after}"
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/collide.py")).unwrap(),
            concat!(
                "from pkg.a import bar as foo, fn\n",
                "from pkg.other import bar\n",
                "def run():\n",
                "    return fn(foo=foo) + bar\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/clean.py")).unwrap(),
            concat!(
                "from pkg.a import bar, fn\n",
                "def run():\n",
                "    return fn(foo=bar)\n",
            )
        );
    }

    #[test]
    fn rename_go_composite_literal_keys_nested_elided_map_key_and_select_shadow() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("go.mod"), "module example.com/app\n\ngo 1.22\n").unwrap();
        fs::write(
            root.join("main.go"),
            concat!(
                "package main\n\n",
                "type S struct {\n",
                "\tfoo int\n",
                "\tFoo int\n",
                "}\n\n",
                "type Key struct { foo int }\n\n",
                "func foo() int { return 7 }\n\n",
                "func useAll(ch <-chan int) {\n",
                "\t_ = S{foo: foo(), Foo: foo()}\n",
                "\t_ = []S{{foo: foo()}}\n",
                "\t_ = []*S{{foo: foo()}}\n",
                "\t_ = map[string][]S{\"a\": {{foo: foo()}}}\n",
                "\t_ = [][]S{{{foo: foo()}}}\n",
                "\t_ = map[Key]map[int]int{{foo: foo()}: {foo(): foo()}}\n",
                "\tselect {\n",
                "\tcase foo := <-ch:\n",
                "\t\t_ = S{foo: foo}\n",
                "\t}\n",
                "\tfunc() {\n",
                "\t\tfoo := 1\n",
                "\t\t_ = S{foo: foo}\n",
                "\t}()\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let plan = plan_symbol_rename(&ws, &idx, "main.go::foo", "bar", None, true).unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("main.go")).unwrap(),
            concat!(
                "package main\n\n",
                "type S struct {\n",
                "\tfoo int\n",
                "\tFoo int\n",
                "}\n\n",
                "type Key struct { foo int }\n\n",
                "func bar() int { return 7 }\n\n",
                "func useAll(ch <-chan int) {\n",
                "\t_ = S{foo: bar(), Foo: bar()}\n",
                "\t_ = []S{{foo: bar()}}\n",
                "\t_ = []*S{{foo: bar()}}\n",
                "\t_ = map[string][]S{\"a\": {{foo: bar()}}}\n",
                "\t_ = [][]S{{{foo: bar()}}}\n",
                "\t_ = map[Key]map[int]int{{foo: bar()}: {bar(): bar()}}\n",
                "\tselect {\n",
                "\tcase foo := <-ch:\n",
                "\t\t_ = S{foo: foo}\n",
                "\t}\n",
                "\tfunc() {\n",
                "\t\tfoo := 1\n",
                "\t\t_ = S{foo: foo}\n",
                "\t}()\n",
                "}\n",
            )
        );

        // Also verify renaming a local variable `foo` in `S{Foo: foo, foo: foo}` updates ONLY values.
        let local_go = "package main\ntype S struct { Foo int; foo int }\nfunc f() S {\n\tfoo := 1\n\treturn S{Foo: foo, foo: foo}\n}\n";
        let mut parser = None;
        let mut lang = None;
        let sources = BTreeSet::from(["local.go".to_owned()]);
        let ctx = PolyglotRenameCtx {
            file: "local.go",
            def_file: "local.go",
            def_kind: "local",
            def_qualified: "local.go::foo",
            old_name: "foo",
            new_name: "val",
            allowed_sources: &sources,
            allow_bare: true,
            go_import_path: None,
            go_package: Some("main"),
            ts_config: None,
            index: None,
            go_method: None,
            js_member: None,
            py_member: None,
        };
        let spans =
            find_treesitter_identifier_spans(&mut parser, &mut lang, Grammar::Go, local_go, &ctx)
                .unwrap();
        // `foo := 1`, `: foo` (for Foo), and `: foo` (for foo) — NEVER the struct field keys `foo:` or `struct { foo int }`.
        assert_eq!(spans.len(), 3, "{spans:?}");
        for (r, _) in &spans {
            assert_eq!(&local_go[r.clone()], "foo");
            assert_ne!(
                local_go.as_bytes().get(r.end),
                Some(&b':'),
                "must not rename field key"
            );
        }
    }

    #[test]
    fn rename_polyglot_named_arguments_and_shadowing_across_kotlin_swift_dart_java_cpp_csharp_ruby_php_zig()
     {
        let make_ws = |file: &str, src: &str| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            fs::write(root.join(file), src).unwrap();
            let ws = test_workspace(&root);
            let idx = Index::open(&ws).unwrap();
            (dir, root, ws, idx)
        };

        // 1. Kotlin: named argument `greet(foo = foo)` + param/local shadowing + member access + comments/strings.
        {
            let (_dir, root, ws, idx) = make_ws(
                "app.kt",
                concat!(
                    "// foo comment\n",
                    "val foo = 10\n",
                    "class Holder(val foo: Int)\n",
                    "fun greet(foo: Int): Int {\n",
                    "    return foo * 2\n",
                    "}\n",
                    "fun run(h: Holder): Int {\n",
                    "    val a = greet(foo = foo)\n",
                    "    val tag = \"foo\"\n",
                    "    val foo = foo + 1\n",
                    "    return a + foo + h.foo + tag.length\n",
                    "}\n",
                ),
            );
            let kt_plan = plan_symbol_rename(&ws, &idx, "app.kt::foo", "bar", None, true).unwrap();
            let kt_preview = render_rename_plan(&kt_plan, true);
            assert!(
                kt_preview.contains("greet(foo = foo)")
                    && kt_preview.contains("→")
                    && kt_preview.contains("greet(foo = bar)"),
                "dry-run preview must show exact before → after for Kotlin named arg:\n{kt_preview}"
            );
            let kt_json = rename_plan_json(&kt_plan, true);
            assert!(
                kt_json["files"][0]["occurrences"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(
                        |o| o["before"].as_str().unwrap().contains("greet(foo = foo)")
                            && o["after"].as_str().unwrap().contains("greet(foo = bar)")
                    ),
                "JSON plan must include exact before/after previews: {kt_json}"
            );
            apply_symbol_rename(&ws, &kt_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("app.kt")).unwrap(),
                concat!(
                    "// foo comment\n",
                    "val bar = 10\n",
                    "class Holder(val foo: Int)\n",
                    "fun greet(foo: Int): Int {\n",
                    "    return foo * 2\n",
                    "}\n",
                    "fun run(h: Holder): Int {\n",
                    "    val a = greet(foo = bar)\n",
                    "    val tag = \"foo\"\n",
                    "    val foo = bar + 1\n",
                    "    return a + foo + h.foo + tag.length\n",
                    "}\n",
                )
            );
        }

        // 2. Swift: named argument `greet(foo: foo)` + tuple label `(foo: foo)` + param/local shadowing + member.
        {
            let (_dir, root, ws, idx) = make_ws(
                "app.swift",
                concat!(
                    "// foo comment\n",
                    "let foo = 10\n",
                    "func greet(foo: Int) -> Int {\n",
                    "    return foo * 2\n",
                    "}\n",
                    "func run() -> Int {\n",
                    "    let a = greet(foo: foo)\n",
                    "    let pair = (foo: foo, other: 1)\n",
                    "    let tag = \"foo\"\n",
                    "    let foo = foo + 1\n",
                    "    return a + pair.foo + foo + tag.count\n",
                    "}\n",
                ),
            );
            let swift_plan =
                plan_symbol_rename(&ws, &idx, "app.swift::foo", "bar", None, true).unwrap();
            apply_symbol_rename(&ws, &swift_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("app.swift")).unwrap(),
                concat!(
                    "// foo comment\n",
                    "let bar = 10\n",
                    "func greet(foo: Int) -> Int {\n",
                    "    return foo * 2\n",
                    "}\n",
                    "func run() -> Int {\n",
                    "    let a = greet(foo: bar)\n",
                    "    let pair = (foo: bar, other: 1)\n",
                    "    let tag = \"foo\"\n",
                    "    let foo = bar + 1\n",
                    "    return a + pair.foo + foo + tag.count\n",
                    "}\n",
                )
            );
        }

        // 3. Dart: named argument `greet(foo: foo)` + param/local shadowing + member access.
        {
            let (_dir, root, ws, idx) = make_ws(
                "app.dart",
                concat!(
                    "// foo comment\n",
                    "final int foo = 10;\n",
                    "int greet({required int foo}) {\n",
                    "  return foo * 2;\n",
                    "}\n",
                    "class Box { int foo = 3; }\n",
                    "int run(Box b) {\n",
                    "  final a = greet(foo: foo);\n",
                    "  final tag = 'foo';\n",
                    "  final foo = foo + 1;\n",
                    "  return a + foo + b.foo + tag.length;\n",
                    "}\n",
                ),
            );
            let dart_plan =
                plan_symbol_rename(&ws, &idx, "app.dart::foo", "bar", None, true).unwrap();
            apply_symbol_rename(&ws, &dart_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("app.dart")).unwrap(),
                concat!(
                    "// foo comment\n",
                    "final int bar = 10;\n",
                    "int greet({required int foo}) {\n",
                    "  return foo * 2;\n",
                    "}\n",
                    "class Box { int foo = 3; }\n",
                    "int run(Box b) {\n",
                    "  final a = greet(foo: bar);\n",
                    "  final tag = 'foo';\n",
                    "  final foo = bar + 1;\n",
                    "  return a + foo + b.foo + tag.length;\n",
                    "}\n",
                )
            );
        }

        // 4. Java: annotation key `@Tag(foo = 1)` + parameter shadowing + `App.foo(2)` static call.
        {
            let (_dir, root, ws, idx) = make_ws(
                "App.java",
                concat!(
                    "@interface Tag { int foo(); }\n",
                    "public class App {\n",
                    "    static int foo(int x) { return x + 1; }\n",
                    "    @Tag(foo = 1)\n",
                    "    static int run(int foo) {\n",
                    "        String s = \"foo\";\n",
                    "        return foo + App.foo(2) + s.length();\n",
                    "    }\n",
                    "    static int call() {\n",
                    "        return foo(3);\n",
                    "    }\n",
                    "}\n",
                ),
            );
            let java_plan =
                plan_symbol_rename(&ws, &idx, "App.java::App::foo", "bar", None, true).unwrap();
            apply_symbol_rename(&ws, &java_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("App.java")).unwrap(),
                concat!(
                    "@interface Tag { int foo(); }\n",
                    "public class App {\n",
                    "    static int bar(int x) { return x + 1; }\n",
                    "    @Tag(foo = 1)\n",
                    "    static int run(int foo) {\n",
                    "        String s = \"foo\";\n",
                    "        return foo + App.bar(2) + s.length();\n",
                    "    }\n",
                    "    static int call() {\n",
                    "        return bar(3);\n",
                    "    }\n",
                    "}\n",
                )
            );
        }

        // 5. C++: designated initializer `{ .foo = foo(1) }`, field access, local shadowing, OtherNs::foo.
        {
            let (_dir, root, ws, idx) = make_ws(
                "app.cpp",
                concat!(
                    "namespace OtherNs { int foo(int x) { return x; } }\n",
                    "struct Point { int foo; };\n",
                    "int foo(int x) { return x + 1; }\n",
                    "int run(Point p) {\n",
                    "    Point q = { .foo = foo(1) };\n",
                    "    int a = p.foo + q.foo + OtherNs::foo(2);\n",
                    "    {\n",
                    "        int foo = foo(3);\n",
                    "        a += foo;\n",
                    "    }\n",
                    "    return a + foo(4);\n",
                    "}\n",
                ),
            );
            let cpp_plan =
                plan_symbol_rename(&ws, &idx, "app.cpp::foo@app.cpp:3", "bar", None, true).unwrap();
            apply_symbol_rename(&ws, &cpp_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("app.cpp")).unwrap(),
                concat!(
                    "namespace OtherNs { int foo(int x) { return x; } }\n",
                    "struct Point { int foo; };\n",
                    "int bar(int x) { return x + 1; }\n",
                    "int run(Point p) {\n",
                    "    Point q = { .foo = bar(1) };\n",
                    "    int a = p.foo + q.foo + OtherNs::foo(2);\n",
                    "    {\n",
                    "        int foo = bar(3);\n",
                    "        a += foo;\n",
                    "    }\n",
                    "    return a + bar(4);\n",
                    "}\n",
                )
            );
        }

        // 6. C#: named argument `Take(foo: foo(2))`, object initializer `new Box { foo = foo(1) }`, local shadow.
        {
            let (_dir, root, ws, idx) = make_ws(
                "App.cs",
                concat!(
                    "public class Box { public int foo; }\n",
                    "public class Calc {\n",
                    "    static int foo(int x) { return x + 1; }\n",
                    "    static int Take(int foo) { return foo; }\n",
                    "    static int Run() {\n",
                    "        var b = new Box { foo = foo(1) };\n",
                    "        var t = Take(foo: foo(2));\n",
                    "        var foo = Calc.foo(3);\n",
                    "        return t + foo;\n",
                    "    }\n",
                    "}\n",
                ),
            );
            let cs_plan =
                plan_symbol_rename(&ws, &idx, "App.cs::Calc::foo", "bar", None, true).unwrap();
            apply_symbol_rename(&ws, &cs_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("App.cs")).unwrap(),
                concat!(
                    "public class Box { public int foo; }\n",
                    "public class Calc {\n",
                    "    static int bar(int x) { return x + 1; }\n",
                    "    static int Take(int foo) { return foo; }\n",
                    "    static int Run() {\n",
                    "        var b = new Box { foo = bar(1) };\n",
                    "        var t = Take(foo: bar(2));\n",
                    "        var foo = Calc.bar(3);\n",
                    "        return t + foo;\n",
                    "    }\n",
                    "}\n",
                )
            );
        }

        // 7. Ruby: keyword arg `take(foo: foo)` and hash `{ foo: foo }` and local shadowing.
        {
            let (_dir, root, ws, idx) = make_ws(
                "app.rb",
                concat!(
                    "def foo\n",
                    "  10\n",
                    "end\n",
                    "def take(foo: 1)\n",
                    "  foo\n",
                    "end\n",
                    "def run(obj)\n",
                    "  h = { foo: foo }\n",
                    "  a = take(foo: foo)\n",
                    "  sym = :foo\n",
                    "  a + h[:foo] + obj.foo\n",
                    "end\n",
                ),
            );
            let rb_plan = plan_symbol_rename(&ws, &idx, "app.rb::foo", "bar", None, true).unwrap();
            apply_symbol_rename(&ws, &rb_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("app.rb")).unwrap(),
                concat!(
                    "def bar\n",
                    "  10\n",
                    "end\n",
                    "def take(foo: 1)\n",
                    "  foo\n",
                    "end\n",
                    "def run(obj)\n",
                    "  h = { foo: bar }\n",
                    "  a = take(foo: bar)\n",
                    "  sym = :foo\n",
                    "  a + h[:foo] + obj.foo\n",
                    "end\n",
                )
            );
        }

        // 8. PHP: PHP 8 named argument `take(foo: foo())` + `$foo` variable exclusion.
        {
            let (_dir, root, ws, idx) = make_ws(
                "app.php",
                concat!(
                    "<?php\n",
                    "function foo() { return 10; }\n",
                    "function take($foo) { return $foo; }\n",
                    "function run($obj) {\n",
                    "    $foo = take(foo: foo());\n",
                    "    return $foo + $obj->foo;\n",
                    "}\n",
                ),
            );
            let php_plan =
                plan_symbol_rename(&ws, &idx, "app.php::foo", "bar", None, true).unwrap();
            apply_symbol_rename(&ws, &php_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("app.php")).unwrap(),
                concat!(
                    "<?php\n",
                    "function bar() { return 10; }\n",
                    "function take($foo) { return $foo; }\n",
                    "function run($obj) {\n",
                    "    $foo = take(foo: bar());\n",
                    "    return $foo + $obj->foo;\n",
                    "}\n",
                )
            );
        }

        // 9. Zig: struct field initializer `.{ .foo = foo }`, field access `p.foo`, enum `.foo`, local shadow.
        {
            let (_dir, root, ws, idx) = make_ws(
                "app.zig",
                concat!(
                    "const Point = struct { foo: i32 };\n",
                    "const foo: i32 = 10;\n",
                    "fn run(p: Point) i32 {\n",
                    "    const q = Point{ .foo = foo };\n",
                    "    var a = p.foo + q.foo;\n",
                    "    {\n",
                    "        const foo = foo + 1;\n",
                    "        a += foo;\n",
                    "    }\n",
                    "    return a + foo;\n",
                    "}\n",
                ),
            );
            let zig_plan =
                plan_symbol_rename(&ws, &idx, "app.zig::foo", "bar", None, true).unwrap();
            apply_symbol_rename(&ws, &zig_plan).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("app.zig")).unwrap(),
                concat!(
                    "const Point = struct { foo: i32 };\n",
                    "const bar: i32 = 10;\n",
                    "fn run(p: Point) i32 {\n",
                    "    const q = Point{ .foo = bar };\n",
                    "    var a = p.foo + q.foo;\n",
                    "    {\n",
                    "        const foo = bar + 1;\n",
                    "        a += foo;\n",
                    "    }\n",
                    "    return a + bar;\n",
                    "}\n",
                )
            );
        }
    }

    #[test]
    fn rename_polyglot_fails_closed_on_cross_file_and_unproven_receivers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let a_orig = "fun helper(x: Int): Int = x + 1\nfun local(): Int = helper(2)\n";
        let b_orig = "fun caller(): Int = helper(3)\n";
        let c_orig = "// helper mentioned only in a comment\nfun other(): Int = 0\n";
        fs::write(root.join("A.kt"), a_orig).unwrap();
        fs::write(root.join("B.kt"), b_orig).unwrap();
        fs::write(root.join("C.kt"), c_orig).unwrap();

        // Java file with an unproven member receiver call `other.ping()`.
        fs::write(
            root.join("Unproven.java"),
            concat!(
                "public class Unproven {\n",
                "    void ping() {}\n",
                "    void run(Object other) { other.ping(); }\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();

        // 1. Cross-file Kotlin rename MUST fail closed, naming `B.kt`, and NOT naming comment-only `C.kt`.
        let err = plan_symbol_rename(&ws, &idx, "A.kt::helper", "assist", None, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cross-file rename"), "{err}");
        assert!(err.contains("B.kt"), "{err}");
        assert!(
            !err.contains("C.kt"),
            "comment-only file should not be listed: {err}"
        );
        assert_eq!(fs::read_to_string(root.join("A.kt")).unwrap(), a_orig);
        assert_eq!(fs::read_to_string(root.join("B.kt")).unwrap(), b_orig);

        // 2. Explicit `--file A.kt` permits same-file rename AND emits manual-review warning for `B.kt`.
        let only_a = vec!["A.kt".to_owned()];
        let plan =
            plan_symbol_rename(&ws, &idx, "A.kt::helper", "assist", Some(&only_a), true).unwrap();
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].path, "A.kt");
        assert!(
            plan.warnings.iter().any(|w| w.contains("B.kt")),
            "same-file override must warn about cross-file callers: {:?}",
            plan.warnings
        );
        let preview = render_rename_plan(&plan, true);
        assert!(preview.contains("needs_manual_review (1):"), "{preview}");
        assert!(preview.contains("B.kt"), "{preview}");
        let json = rename_plan_json(&plan, true);
        assert_eq!(json["needs_manual_review"].as_array().unwrap().len(), 1);
        apply_symbol_rename(&ws, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("A.kt")).unwrap(),
            "fun assist(x: Int): Int = x + 1\nfun local(): Int = assist(2)\n"
        );
        assert_eq!(fs::read_to_string(root.join("B.kt")).unwrap(), b_orig);

        // 3. Unproven receiver call `other.ping()` in Java MUST fail closed.
        let recv_err = plan_symbol_rename(
            &ws,
            &idx,
            "Unproven.java::Unproven::ping",
            "pong",
            None,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(
            recv_err.contains("cannot prove receiver type"),
            "{recv_err}"
        );

        // 4. Unproven receiver member access `b.foo` in C# when renaming `Calc::foo` MUST fail closed.
        fs::write(
            root.join("Unproven.cs"),
            concat!(
                "public class Box { public int foo; }\n",
                "public class Calc {\n",
                "    static int foo(int x) { return x; }\n",
                "    static int Run() { var b = new Box { foo = 1 }; return b.foo; }\n",
                "}\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let cs_recv_err =
            plan_symbol_rename(&ws, &idx, "Unproven.cs::Calc::foo", "bar", None, true)
                .unwrap_err()
                .to_string();
        assert!(
            cs_recv_err.contains("cannot prove receiver type"),
            "{cs_recv_err}"
        );
    }

    #[test]
    fn rename_ts_preserves_import_export_aliases_shorthand_require_defaults_and_rejects_barrel_collisions()
     {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/mod.ts"),
            concat!(
                "function Foo(): number { return 7; }\n",
                "function Helper(): number { return 1; }\n",
                "export { Foo };\n",
                "export { Foo as PublicFoo, Helper as ExistingAlias };\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/barrel.ts"),
            concat!(
                "export { Foo } from './mod';\n",
                "export { Foo as Bar } from './mod';\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/consumer.ts"),
            concat!(
                "import { Foo as LocalFoo } from './mod';\n",
                "import { Foo } from './barrel';\n",
                "export const bag = { Foo };\n",
                "export const sum = LocalFoo() + Foo();\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/collide.ts"),
            concat!(
                "import { Foo } from './mod';\n",
                "const RenamedFoo = 10;\n",
                "export const val = Foo() + RenamedFoo;\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/cjs.js"),
            concat!(
                "const { Foo = () => 0 } = require('./mod');\n",
                "module.exports = { run: () => Foo() };\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();

        // 1. Export alias collision in definition file MUST fail closed with 0 files modified.
        let alias_err =
            plan_symbol_rename(&ws, &idx, "src/mod.ts::Foo", "ExistingAlias", None, true)
                .unwrap_err()
                .to_string();
        assert!(alias_err.contains("name collision"), "{alias_err}");

        // 2. Clean rename preserves `LocalFoo`, `PublicFoo`, `Bar`, expands `{ Foo }` -> `{ Foo: RenamedFoo }`,
        //    aliases colliding consumer `import { RenamedFoo as Foo }`, and updates CJS default destructuring.
        let plan =
            plan_symbol_rename(&ws, &idx, "src/mod.ts::Foo", "RenamedFoo", None, true).unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("src/mod.ts")).unwrap(),
            concat!(
                "function RenamedFoo(): number { return 7; }\n",
                "function Helper(): number { return 1; }\n",
                "export { RenamedFoo };\n",
                "export { RenamedFoo as PublicFoo, Helper as ExistingAlias };\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/barrel.ts")).unwrap(),
            concat!(
                "export { RenamedFoo } from './mod';\n",
                "export { RenamedFoo as Bar } from './mod';\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/consumer.ts")).unwrap(),
            concat!(
                "import { RenamedFoo as LocalFoo } from './mod';\n",
                "import { RenamedFoo } from './barrel';\n",
                "export const bag = { Foo: RenamedFoo };\n",
                "export const sum = LocalFoo() + RenamedFoo();\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/collide.ts")).unwrap(),
            concat!(
                "import { RenamedFoo as Foo } from './mod';\n",
                "const RenamedFoo = 10;\n",
                "export const val = Foo() + RenamedFoo;\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/cjs.js")).unwrap(),
            concat!(
                "const { RenamedFoo: Foo = () => 0 } = require('./mod');\n",
                "module.exports = { run: () => Foo() };\n",
            )
        );

        // 3. Barrel export collision (`export const Taken = 1;` alongside `export { RenamedFoo } from './mod'`)
        //    MUST fail closed cleanly without creating duplicate exports.
        fs::write(
            root.join("src/barrel.ts"),
            concat!(
                "export { RenamedFoo } from './mod';\n",
                "export const Taken = 1;\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let barrel_err =
            plan_symbol_rename(&ws, &idx, "src/mod.ts::RenamedFoo", "Taken", None, true)
                .unwrap_err()
                .to_string();
        assert!(barrel_err.contains("name collision"), "{barrel_err}");
        assert!(barrel_err.contains("barrel"), "{barrel_err}");
    }

    #[test]
    fn rename_rust_self_group_use_pub_use_attrs_macro_strings_self_type_and_local_capture() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            concat!(
                "pub mod mod_a;\n",
                "pub mod other;\n",
                "pub mod consumer;\n",
                "pub use crate::mod_a::{self, OldName};\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("src/mod_a.rs"),
            concat!(
                "/// OldName documentation comment\n",
                "#[doc = \"OldName\"]\n",
                "#[serde(rename = \"OldName\")]\n",
                "pub struct OldName {\n",
                "    pub v: i32,\n",
                "}\n",
                "impl OldName {\n",
                "    pub fn build(v: i32) -> Self {\n",
                "        Self { v }\n",
                "    }\n",
                "}\n",
                "pub fn helper() -> i32 { 1 }\n",
            ),
        )
        .unwrap();
        fs::write(root.join("src/other.rs"), "pub struct CollideType;\n").unwrap();
        fs::write(
            root.join("src/consumer.rs"),
            concat!(
                "use crate::mod_a::{self, OldName};\n",
                "macro_rules! tag { ($s:literal) => { $s }; }\n",
                "// OldName line comment\n",
                "pub fn run() -> (OldName, mod_a::OldName, &'static str) {\n",
                "    println!(\"OldName\");\n",
                "    (OldName::build(1), mod_a::OldName::build(2), tag!(\"OldName\"))\n",
                "}\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();

        // 1. Rename `OldName` -> `NewName`: updates `{self, OldName}`, `pub use`, bare & `mod_a::OldName`,
        //    preserves `Self`, attributes (`#[serde(rename = "OldName")]`, `#[doc = "OldName"]`),
        //    comments, and plain macro string tokens (`println!("OldName")`, `tag!("OldName")`).
        let plan =
            plan_symbol_rename(&ws, &idx, "demo::mod_a::OldName", "NewName", None, true).unwrap();
        apply_symbol_rename(&ws, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            concat!(
                "pub mod mod_a;\n",
                "pub mod other;\n",
                "pub mod consumer;\n",
                "pub use crate::mod_a::{self, NewName};\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/mod_a.rs")).unwrap(),
            concat!(
                "/// OldName documentation comment\n",
                "#[doc = \"OldName\"]\n",
                "#[serde(rename = \"OldName\")]\n",
                "pub struct NewName {\n",
                "    pub v: i32,\n",
                "}\n",
                "impl NewName {\n",
                "    pub fn build(v: i32) -> Self {\n",
                "        Self { v }\n",
                "    }\n",
                "}\n",
                "pub fn helper() -> i32 { 1 }\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("src/consumer.rs")).unwrap(),
            concat!(
                "use crate::mod_a::{self, NewName};\n",
                "macro_rules! tag { ($s:literal) => { $s }; }\n",
                "// OldName line comment\n",
                "pub fn run() -> (NewName, mod_a::NewName, &'static str) {\n",
                "    println!(\"OldName\");\n",
                "    (NewName::build(1), mod_a::NewName::build(2), tag!(\"OldName\"))\n",
                "}\n",
            )
        );

        // 2. Colliding local binding captures value rename -> fails closed cleanly.
        fs::write(
            root.join("src/consumer.rs"),
            concat!(
                "use crate::mod_a::helper;\n",
                "pub fn check() -> i32 {\n",
                "    let target_fn = 10;\n",
                "    helper() + target_fn\n",
                "}\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let local_err =
            plan_symbol_rename(&ws, &idx, "demo::mod_a::helper", "target_fn", None, true)
                .unwrap_err()
                .to_string();
        assert!(
            local_err.contains("name collision") && local_err.contains("local binding"),
            "{local_err}"
        );

        // 3. Colliding generic type parameter captures type rename -> fails closed cleanly.
        fs::write(
            root.join("src/consumer.rs"),
            concat!(
                "use crate::mod_a::{self, NewName};\n",
                "pub fn wrap<TargetTy>(_x: TargetTy) -> NewName {\n",
                "    NewName::build(1)\n",
                "}\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let tp_err = plan_symbol_rename(&ws, &idx, "demo::mod_a::NewName", "TargetTy", None, true)
            .unwrap_err()
            .to_string();
        assert!(
            tp_err.contains("name collision") && tp_err.contains("type parameter"),
            "{tp_err}"
        );

        // 4. Same-scope competing `use` import collision -> fails closed cleanly.
        fs::write(
            root.join("src/consumer.rs"),
            concat!(
                "use crate::mod_a::{self, NewName};\n",
                "use crate::other::CollideType;\n",
                "pub fn use_both() -> (NewName, CollideType) {\n",
                "    (NewName::build(1), CollideType)\n",
                "}\n",
            ),
        )
        .unwrap();
        let idx = Index::open(&ws).unwrap();
        let use_err =
            plan_symbol_rename(&ws, &idx, "demo::mod_a::NewName", "CollideType", None, true)
                .unwrap_err()
                .to_string();
        assert!(
            use_err.contains("name collision") && use_err.contains("already imported"),
            "{use_err}"
        );
    }

    #[test]
    fn rename_python_aliases_kwargs_params_and_all_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/__init__.py"), "").unwrap();
        fs::write(
            root.join("pkg/mod.py"),
            concat!(
                "__all__ = [\"OldName\", \"keep\"]\n",
                "__all__ += [f\"OldName\"]\n",
                "\n",
                "def OldName(x=1):\n",
                "    return x\n",
                "\n",
                "def keep(OldName=0):\n",
                "    return OldName\n",
                "\n",
                "def call_kw(a, /, OldName=OldName):\n",
                "    return keep(OldName=OldName)\n",
                "\n",
                "def outer_kw():\n",
                "    return keep(OldName=OldName())\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("pkg/aliased.py"),
            concat!(
                "from pkg.mod import (\n",
                "    OldName as local_alias,\n",
                "    keep,\n",
                ")\n",
                "__all__ = [\"OldName\"]\n",
                "\n",
                "def run():\n",
                "    return keep(OldName=local_alias())\n",
            ),
        )
        .unwrap();
        fs::write(
            root.join("pkg/param_collide.py"),
            concat!(
                "from pkg.mod import OldName\n",
                "def val(NewName):\n",
                "    return OldName() + NewName\n",
            ),
        )
        .unwrap();

        let ws = test_workspace(&root);
        let idx = Index::open(&ws).unwrap();
        let plan =
            plan_symbol_rename(&ws, &idx, "pkg/mod.py::OldName", "NewName", None, true).unwrap();

        // Warnings note updated `__all__`, dynamic `__all__`, and unrewritten `__all__` in aliased file.
        assert!(
            plan.warnings.iter().any(|w| w.contains("pkg/mod.py:L1")
                && w.contains("__all__")
                && w.contains("OldName")),
            "expected __all__ update warning for pkg/mod.py: {:?}",
            plan.warnings
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("pkg/mod.py:L2") && w.contains("dynamically")),
            "expected dynamic __all__ warning for pkg/mod.py: {:?}",
            plan.warnings
        );
        assert!(
            plan.warnings.iter().any(|w| w.contains("pkg/aliased.py")
                && w.contains("__all__")
                && w.contains("not rewritten")),
            "expected unrewritten __all__ warning for aliased file: {:?}",
            plan.warnings
        );

        apply_symbol_rename(&ws, &plan).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("pkg/mod.py")).unwrap(),
            concat!(
                "__all__ = [\"NewName\", \"keep\"]\n",
                "__all__ += [f\"OldName\"]\n",
                "\n",
                "def NewName(x=1):\n",
                "    return x\n",
                "\n",
                "def keep(OldName=0):\n",
                "    return OldName\n",
                "\n",
                "def call_kw(a, /, OldName=NewName):\n",
                "    return keep(OldName=OldName)\n",
                "\n",
                "def outer_kw():\n",
                "    return keep(OldName=NewName())\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/aliased.py")).unwrap(),
            concat!(
                "from pkg.mod import (\n",
                "    NewName as local_alias,\n",
                "    keep,\n",
                ")\n",
                "__all__ = [\"OldName\"]\n",
                "\n",
                "def run():\n",
                "    return keep(OldName=local_alias())\n",
            )
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/param_collide.py")).unwrap(),
            concat!(
                "from pkg.mod import NewName as OldName\n",
                "def val(NewName):\n",
                "    return OldName() + NewName\n",
            )
        );
    }
}
