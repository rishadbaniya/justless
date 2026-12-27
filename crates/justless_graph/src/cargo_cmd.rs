//! Pure leaf helpers for Cargo workspace/test command formatting and compact
//! symbol name clipping, shared by `impact`, `map`, and `review` without
//! introducing intra-crate import cycles.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use crate::index::{Definition, Index};
use justless_core::view_util::truncate_utf8_cow;
use justless_core::workspace::Workspace;

pub(crate) fn clip_name(text: &str, max_bytes: usize) -> Cow<'_, str> {
    truncate_utf8_cow(text, max_bytes)
}

pub(crate) fn quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:=@%+,-".contains(&b))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

pub(crate) fn is_valid_ident(word: &str) -> bool {
    !word.is_empty()
        && word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn has_nextest_config(workspace: &Workspace, index: &Index, package: &Path) -> bool {
    package.ancestors().any(|dir| {
        let candidate = dir.join(".config/nextest.toml");
        candidate
            .to_str()
            .is_some_and(|rel| index.files.contains_key(rel))
            || workspace.root.join(&candidate).is_file()
    })
}

fn normalize_cargo_rel(path: &str) -> String {
    let mut trimmed = path.trim();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed = trimmed.trim_end_matches('/');
    if trimmed == "." {
        String::new()
    } else {
        trimmed.to_owned()
    }
}

fn segment_glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![false; t.len() + 1];
    dp[0] = true;
    for &pc in &p {
        let mut next = vec![false; t.len() + 1];
        if pc == '*' {
            let mut any = false;
            for j in 0..=t.len() {
                any |= dp[j];
                next[j] = any;
            }
        } else {
            for j in 0..t.len() {
                if dp[j] && (pc == '?' || pc == t[j]) {
                    next[j + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[t.len()]
}

fn cargo_glob_matches(pattern: &str, path: &str) -> bool {
    let pat = normalize_cargo_rel(pattern);
    let rel = normalize_cargo_rel(path);
    if pat.is_empty() {
        return rel.is_empty();
    }
    let p_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    let r_segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    let mut dp = vec![false; r_segs.len() + 1];
    dp[0] = true;
    for &ps in &p_segs {
        let mut next = vec![false; r_segs.len() + 1];
        if ps == "**" {
            let mut any = false;
            for j in 0..=r_segs.len() {
                any |= dp[j];
                next[j] = any;
            }
        } else {
            for j in 0..r_segs.len() {
                if dp[j] && segment_glob_matches(ps, r_segs[j]) {
                    next[j + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[r_segs.len()]
}

fn parse_cargo_toml(path: &Path) -> Option<toml_edit::ImDocument<String>> {
    let text = justless_core::text::read_regular_to_string(path).ok()?;
    toml_edit::ImDocument::parse(text).ok()
}

fn toml_string_array(table: &toml_edit::Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Cached Cargo workspace metadata loaded from the root `Cargo.toml` so
/// workspace members emit `cargo test -p <pkg>` while standalone / excluded /
/// nested-workspace crates safely fall back to `--manifest-path`.
pub(crate) struct CargoWorkspaceInfo {
    is_workspace: bool,
    members: Vec<String>,
    exclude: Vec<String>,
    root_package: Option<String>,
    member_names: HashMap<String, Option<String>>,
    nested_workspaces: HashMap<String, bool>,
    file_texts: HashMap<String, Option<String>>,
}

impl CargoWorkspaceInfo {
    pub(crate) fn load(workspace: &Workspace, index: &Index) -> Self {
        let mut info = Self {
            is_workspace: false,
            members: Vec::new(),
            exclude: Vec::new(),
            root_package: None,
            member_names: HashMap::new(),
            nested_workspaces: HashMap::new(),
            file_texts: HashMap::new(),
        };
        let has_root =
            index.files.contains_key("Cargo.toml") || workspace.root.join("Cargo.toml").is_file();
        if !has_root {
            return info;
        }
        let Some(doc) = parse_cargo_toml(&workspace.root.join("Cargo.toml")) else {
            return info;
        };
        if let Some(ws_table) = doc.get("workspace").and_then(|item| item.as_table()) {
            info.is_workspace = true;
            info.members = toml_string_array(ws_table, "members");
            info.exclude = toml_string_array(ws_table, "exclude");
        }
        info.root_package = doc
            .get("package")
            .and_then(|item| item.as_table())
            .and_then(|pkg| pkg.get("name"))
            .and_then(|name| name.as_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        info
    }

    fn has_own_workspace(&mut self, workspace: &Workspace, index: &Index, dir: &str) -> bool {
        if let Some(&cached) = self.nested_workspaces.get(dir) {
            return cached;
        }
        let manifest_rel = join_rel(dir, "Cargo.toml");
        let is_ws = (index.files.contains_key(&manifest_rel)
            || workspace.root.join(&manifest_rel).is_file())
            && parse_cargo_toml(&workspace.root.join(&manifest_rel))
                .is_some_and(|doc| doc.get("workspace").and_then(|w| w.as_table()).is_some());
        self.nested_workspaces.insert(dir.to_owned(), is_ws);
        is_ws
    }

    fn is_excluded(&self, rel: &str) -> bool {
        if self.exclude.is_empty() {
            return false;
        }
        let mut cur = rel;
        loop {
            if self.exclude.iter().any(|pat| cargo_glob_matches(pat, cur)) {
                return true;
            }
            match cur.rsplit_once('/') {
                Some((parent, _)) => cur = parent,
                None => return false,
            }
        }
    }

    fn package_for_member(
        &mut self,
        workspace: &Workspace,
        index: &Index,
        package: &Path,
    ) -> Option<String> {
        if !self.is_workspace {
            return None;
        }
        if package.as_os_str().is_empty() {
            return self.root_package.clone();
        }
        let rel = normalize_cargo_rel(package.to_str()?);
        if let Some(cached) = self.member_names.get(&rel) {
            return cached.clone();
        }
        // Reject packages living inside a nested independent `[workspace]`,
        // packages excluded by `[workspace].exclude`, or crates not matched by
        // `[workspace].members`.
        let mut parent = rel.as_str();
        while let Some((up, _)) = parent.rsplit_once('/') {
            if self.has_own_workspace(workspace, index, up) {
                self.member_names.insert(rel, None);
                return None;
            }
            parent = up;
        }
        if self.is_excluded(&rel) || !self.members.iter().any(|pat| cargo_glob_matches(pat, &rel)) {
            self.member_names.insert(rel, None);
            return None;
        }
        let manifest = workspace.root.join(&rel).join("Cargo.toml");
        let name = parse_cargo_toml(&manifest).and_then(|doc| {
            // A crate defining its own `[workspace]` is a nested workspace root,
            // not a member of the outer workspace.
            if doc.get("workspace").and_then(|w| w.as_table()).is_some() {
                return None;
            }
            doc.get("package")?
                .as_table()?
                .get("name")?
                .as_str()
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        });
        self.member_names.insert(rel, name.clone());
        name
    }

    fn is_parameterized_rust_test(&mut self, workspace: &Workspace, def: &Definition) -> bool {
        let text = self
            .file_texts
            .entry(def.location.file.clone())
            .or_insert_with(|| {
                justless_core::text::read_regular_to_string(
                    &workspace.root.join(&def.location.file),
                )
                .ok()
            });
        let Some(text) = text.as_deref() else {
            return false;
        };
        let from = def.location.start.saturating_sub(1);
        let to = def.declaration.max(def.location.start);
        text.lines()
            .skip(from)
            .take(to.saturating_sub(from))
            .any(|line| line.contains("rstest") || line.contains("test_case"))
    }
}

fn is_valid_rust_test_path(filter: &str) -> bool {
    !filter.is_empty()
        && filter.split("::").all(|seg| {
            let ident = seg.strip_prefix("r#").unwrap_or(seg);
            is_valid_ident(ident)
        })
}

/// Resolved Cargo test command prefix and filter for a single Rust test
/// definition, shared by `review` and `affected`.
pub(crate) struct CargoTestCmd {
    pub(crate) nextest: bool,
    pub(crate) prefix: String,
    pub(crate) filter: String,
    pub(crate) exact_safe: bool,
    /// True when the prefix targets a workspace package (`-p <pkg>`) or an
    /// explicit manifest (`--manifest-path <path>`), as opposed to a bare
    /// single-package root `cargo test`.
    pub(crate) scoped: bool,
}

pub(crate) fn cargo_test_cmd(
    workspace: &Workspace,
    index: &Index,
    ws_info: &mut CargoWorkspaceInfo,
    def: &Definition,
) -> Option<CargoTestCmd> {
    let file = Path::new(&def.location.file);
    if file.extension()? != "rs" {
        return None;
    }
    let (target, filter) = def.qualified.split_once("::")?;
    if target == "crate" {
        return None;
    }
    let package = file.ancestors().skip(1).find(|dir| {
        dir.join("Cargo.toml")
            .to_str()
            .is_some_and(|m| index.files.contains_key(m))
    })?;
    let nextest = has_nextest_config(workspace, index, package);
    let mut cmd = if nextest {
        "cargo nextest run"
    } else {
        "cargo test"
    }
    .to_owned();
    let mut scoped = false;
    if let Some(pkg_name) = ws_info.package_for_member(workspace, index, package) {
        cmd.push_str(&format!(" -p {}", quote(&pkg_name)));
        scoped = true;
    } else if !package.as_os_str().is_empty() {
        cmd.push_str(&format!(
            " --manifest-path {}",
            quote(package.join("Cargo.toml").to_str()?)
        ));
        scoped = true;
    }
    let relative = file.strip_prefix(package).ok()?;
    let stem = relative.file_stem()?.to_str()?;
    if relative.parent() == Some(Path::new("tests")) && target.ends_with(&format!("_test_{stem}")) {
        cmd.push_str(&format!(" --test {}", quote(stem)));
    } else if let Ok(under_tests) = relative.strip_prefix("tests")
        && let Some(dir_name) = under_tests
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
        && under_tests.components().count() >= 2
        && target.ends_with(&format!("_test_{dir_name}"))
    {
        cmd.push_str(&format!(" --test {}", quote(dir_name)));
    }
    let exact_safe =
        is_valid_rust_test_path(filter) && !ws_info.is_parameterized_rust_test(workspace, def);
    Some(CargoTestCmd {
        nextest,
        prefix: cmd,
        filter: quote(filter),
        exact_safe,
        scoped,
    })
}

/// Formats a grouped `cargo test` / `cargo nextest run` command line.
pub(crate) fn format_cargo_command(
    nextest: bool,
    prefix: &str,
    filters: &[String],
    exact: bool,
) -> String {
    if !nextest && exact {
        format!("{prefix} -- {} --exact", filters.join(" "))
    } else if filters.len() == 1 {
        format!("{prefix} {}", filters[0])
    } else {
        format!("{prefix} -- {}", filters.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_quote_glob_and_format_behave_consistently() {
        assert_eq!(clip_name("short", 10), "short");
        assert!(clip_name("abcdefghij", 6).ends_with('…'));
        assert_eq!(quote("plain_name"), "plain_name");
        assert_eq!(quote("has space's"), "'has space'\\''s'");
        assert!(cargo_glob_matches("crates/*", "crates/justless_graph"));
        assert!(cargo_glob_matches("crates/**", "crates/a/b"));
        assert!(!cargo_glob_matches("crates/*", "tests/cli"));
        assert_eq!(
            format_cargo_command(false, "cargo test -p demo", &["t1".into()], true),
            "cargo test -p demo -- t1 --exact"
        );
        assert_eq!(
            format_cargo_command(false, "cargo test -p demo", &["t1".into()], false),
            "cargo test -p demo t1"
        );
        assert_eq!(
            format_cargo_command(
                true,
                "cargo nextest run -p demo",
                &["t1".into(), "t2".into()],
                true
            ),
            "cargo nextest run -p demo -- t1 t2"
        );
    }
}
