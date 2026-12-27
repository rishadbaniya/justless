//! Zero-semantic-loss dependency tree and graph deduplicator.
//!
//! Compacts verbose dependency listings from `cargo tree` (forward, `-i`
//! inverted, and `-d` duplicates), `npm ls`, `pnpm list`/`ls`, `yarn list`,
//! `pipdeptree`, `uv tree`, `uv pip tree`, `poetry show --tree`,
//! `composer show --tree`, `mix deps.tree`, `swift package show-dependencies`,
//! `dotnet list [<PROJ>] package`, `go mod graph`, `mvn dependency:tree`,
//! `gradle dependencies`, and `dart pub deps` / `flutter pub deps`.
//!
//! Contracts preserved:
//! - Fail closed (return `None`) on JSON, custom tables, machine-oriented
//!   flags, unrecognized output, or when the compacted report is not strictly
//!   smaller than `stdout` within `budget`.
//! - Preserve 100% of error, conflict, unmet, missing, extraneous, and invalid
//!   problem lines at the top with exact `[stdout:line]` pointers.
//! - Detect and highlight every multi-version duplicate package with all
//!   versions and first-seen `[stdout:line]` pointers.
//! - Attach exact `[stdout:A-B]` line ranges to every collapsed subtree,
//!   reverse path group, or graph hub so the caller can expand verbatim with
//!   `justless log`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;

use justless_core::view_util::{fit_smaller, stdout_tag, strip_ansi_cow};

/// Whether `words` invoke a supported dependency-tree or dependency-graph command
/// in a display-oriented mode (unwrapping safe command wrappers and `cargo +toolchain`).
pub fn is_supported(words: &[&str]) -> bool {
    unwrap_deptree_command(words).is_some()
}

/// Command-slice wrapper around [`format`] for `capture.rs` and `postroute.rs`.
pub fn format_words(words: &[&str], stdout: &str, budget: usize) -> Option<String> {
    let (tool, args) = unwrap_deptree_command(words)?;
    format(&tool, &args, stdout, budget)
}

fn unwrap_deptree_command(words: &[&str]) -> Option<(String, Vec<String>)> {
    let owned = justless_shell::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool_slice = justless_shell::filters::unwrap_tool(&refs);
    let (&program, mut rest) = tool_slice.split_first()?;
    let base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    if base == "cargo"
        && let Some((&first, tail)) = rest.split_first()
        && first.starts_with('+')
        && first.len() > 1
    {
        rest = tail;
    }
    let args: Vec<String> = rest.iter().map(|s| (*s).to_owned()).collect();
    detect_tool(program, &args)?;
    Some((program.to_owned(), args))
}

/// Maximum lines allowed in a single input before refusing to allocate unbounded
/// graph state.
const MAX_LINES: usize = 250_000;

/// Entry point: compact dependency tree or graph `stdout` for `tool` + `args`
/// within `budget` UTF-8 bytes. Returns `None` if the invocation/output is not
/// a supported dependency tree/graph or cannot be made strictly smaller than
/// `stdout` within `budget`.
pub fn format(tool: &str, args: &[String], stdout: &str, budget: usize) -> Option<String> {
    if budget == 0 || stdout.is_empty() {
        return None;
    }
    let raw_len = stdout.len();
    let stdout = stdout.strip_prefix('\u{feff}').unwrap_or(stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() || looks_like_json(trimmed) {
        return None;
    }
    let kind = detect_tool(tool, args)?;

    let report = match kind {
        ToolKind::GoModGraph => {
            let graph = parse_go_mod_graph(stdout)?;
            render_go_graph(&graph, raw_len, budget)?
        }
        ToolKind::CargoTree {
            inverted,
            duplicates_mode,
        } => {
            let tree = parse_cargo_tree(stdout, inverted, duplicates_mode)?;
            if inverted {
                render_inverted_tree(&tree, raw_len, budget)?
            } else {
                render_forward_tree(&tree, raw_len, budget)?
            }
        }
        ToolKind::NpmLs
        | ToolKind::PnpmList
        | ToolKind::PnpmWhy
        | ToolKind::YarnList
        | ToolKind::BunPmLs => {
            let tree = parse_js_tree(stdout, kind)?;
            render_forward_tree(&tree, raw_len, budget)?
        }
        ToolKind::Pipdeptree { reverse } => {
            let tree = parse_pipdeptree(stdout, reverse)?;
            if reverse {
                render_inverted_tree(&tree, raw_len, budget)?
            } else {
                render_forward_tree(&tree, raw_len, budget)?
            }
        }
        ToolKind::UvTree { pip, inverted } => {
            let tree = parse_uv_tree(stdout, pip, inverted)?;
            if inverted {
                render_inverted_tree(&tree, raw_len, budget)?
            } else {
                render_forward_tree(&tree, raw_len, budget)?
            }
        }
        ToolKind::MvnDependencyTree => {
            let tree = parse_mvn_tree(stdout)?;
            render_forward_tree(&tree, raw_len, budget)?
        }
        ToolKind::GradleDependencies => {
            let tree = parse_gradle_tree(stdout)?;
            render_forward_tree(&tree, raw_len, budget)?
        }
        ToolKind::PubDeps { is_flutter } => {
            let tree = parse_pub_deps(stdout, is_flutter)?;
            render_forward_tree(&tree, raw_len, budget)?
        }
        ToolKind::PoetryShowTree => {
            let tree = parse_poetry_tree(stdout)?;
            render_forward_tree(&tree, raw_len, budget)?
        }
        ToolKind::ComposerShowTree => {
            let tree = parse_composer_tree(stdout)?;
            render_forward_tree(&tree, raw_len, budget)?
        }
        ToolKind::MixDepsTree => {
            let tree = parse_mix_tree(stdout)?;
            render_forward_tree(&tree, raw_len, budget)?
        }
        ToolKind::SwiftShowDependencies => {
            let tree = parse_swift_deps(stdout)?;
            render_forward_tree(&tree, raw_len, budget)?
        }
        ToolKind::DotnetListPackage => {
            let pkgs = parse_dotnet_packages(stdout)?;
            render_dotnet_packages(&pkgs, raw_len, budget)?
        }
    };

    fit_smaller(report, raw_len, budget)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolKind {
    CargoTree {
        inverted: bool,
        duplicates_mode: bool,
    },
    NpmLs,
    PnpmList,
    PnpmWhy,
    YarnList,
    BunPmLs,
    Pipdeptree {
        reverse: bool,
    },
    UvTree {
        pip: bool,
        inverted: bool,
    },
    GoModGraph,
    MvnDependencyTree,
    GradleDependencies,
    PubDeps {
        is_flutter: bool,
    },
    PoetryShowTree,
    ComposerShowTree,
    MixDepsTree,
    SwiftShowDependencies,
    DotnetListPackage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DisplayStyle {
    Cargo,
    Js,
    Pip,
    Uv,
    Maven,
    Gradle,
    Pub,
    Poetry,
    Composer,
    Mix,
    Swift,
}

#[derive(Clone, Debug)]
struct TreeNode {
    name: String,
    version: String,
    requested_version: Option<String>,
    section: Option<String>,
    deduped: bool,
    proc_macro: bool,
    constraint: bool,
    status_tag: Option<String>,
    workspace_path: Option<String>,
    line: usize,
    subtree_last_line: usize,
    children: Vec<usize>,
}

impl TreeNode {
    fn new(name: impl Into<String>, version: impl Into<String>, line: usize) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            requested_version: None,
            section: None,
            deduped: false,
            proc_macro: false,
            constraint: false,
            status_tag: None,
            workspace_path: None,
            line,
            subtree_last_line: line,
            children: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct ProblemLine {
    text: String,
    line: usize,
}

#[derive(Clone, Debug)]
struct ParsedTree {
    tool_label: String,
    style: DisplayStyle,
    roots: Vec<usize>,
    nodes: Vec<TreeNode>,
    problems: Vec<ProblemLine>,
    config_roots: bool,
    package_forest: bool,
    project_title: Option<String>,
    empty_configs: usize,
    tree_lines: usize,
    max_depth: usize,
}

#[derive(Clone, Debug)]
struct GoEdge {
    parent_name: String,
    parent_ver: Option<String>,
    child_name: String,
    child_ver: Option<String>,
    line: usize,
}

#[derive(Clone, Debug)]
struct ParsedGoGraph {
    roots: Vec<String>,
    edges: Vec<GoEdge>,
    problems: Vec<ProblemLine>,
}

// ---------------------------------------------------------------------------
// Tool & flag detection
// ---------------------------------------------------------------------------

fn detect_tool(tool: &str, args: &[String]) -> Option<ToolKind> {
    let mut words: Vec<&str> = tool.split_whitespace().collect();
    words.extend(args.iter().map(String::as_str));
    let (&raw_prog, mut rest) = words.split_first()?;
    let mut prog = normalize_program(raw_prog)?;

    // Unwrap `python -m pipdeptree` / `python3 -m pipdeptree`.
    if matches!(prog.as_str(), "python" | "python3")
        && let ["-m", "pipdeptree", tail @ ..] = rest
    {
        prog = "pipdeptree".to_owned();
        rest = tail;
    }

    match prog.as_str() {
        "cargo" => detect_cargo_tree(rest),
        "npm" => detect_npm_ls(rest),
        "pnpm" => detect_pnpm_list(rest),
        "yarn" => detect_yarn_list(rest),
        "bun" => detect_bun_pm_ls(rest),
        "pipdeptree" => detect_pipdeptree(rest),
        "uv" => detect_uv_tree(rest),
        "go" => detect_go_mod_graph(rest),
        "mvn" | "mvnw" | "mvnd" => detect_mvn_tree(rest),
        "gradle" | "gradlew" => detect_gradle_deps(rest),
        "dart" => detect_pub_deps(rest, false),
        "flutter" => detect_pub_deps(rest, true),
        "poetry" => justless_shell::known::is_poetry_show_tree_args(rest, false)
            .then_some(ToolKind::PoetryShowTree),
        "composer" | "composer.phar" => {
            justless_shell::known::is_composer_show_tree_args(rest, false, true)
                .then_some(ToolKind::ComposerShowTree)
        }
        "mix" => justless_shell::known::is_mix_deps_tree_args(rest, true)
            .then_some(ToolKind::MixDepsTree),
        "swift" => justless_shell::known::is_swift_show_dependencies_args(rest, false, true)
            .then_some(ToolKind::SwiftShowDependencies),
        "dotnet" => justless_shell::known::is_dotnet_list_package_args(rest, false, true)
            .then_some(ToolKind::DotnetListPackage),
        _ => None,
    }
}

fn normalize_program(raw: &str) -> Option<String> {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw);
    let base = base.rsplit('\\').next().unwrap_or(base);
    let lower = base.to_ascii_lowercase();
    let stripped = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    (!stripped.is_empty()).then(|| stripped.to_owned())
}

fn detect_cargo_tree(mut rest: &[&str]) -> Option<ToolKind> {
    while let Some((&arg, tail)) = rest.split_first() {
        if arg == "tree" {
            rest = tail;
            return parse_cargo_tree_flags(rest);
        }
        if arg.starts_with('+')
            || matches!(
                arg,
                "-q" | "--quiet" | "-v" | "--verbose" | "--offline" | "--locked" | "--frozen"
            )
            || arg.starts_with("--color=")
            || arg.starts_with("--manifest-path=")
            || arg.starts_with("--config=")
        {
            rest = tail;
        } else if matches!(
            arg,
            "--color" | "--manifest-path" | "--config" | "-Z" | "-C"
        ) && !tail.is_empty()
        {
            rest = &tail[1..];
        } else {
            return None;
        }
    }
    None
}

fn parse_cargo_tree_flags(args: &[&str]) -> Option<ToolKind> {
    let mut inverted = false;
    let mut duplicates_mode = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        if arg == "--prefix" {
            if args.get(i + 1).copied() == Some("none") {
                return None;
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--prefix=") {
            if val == "none" {
                return None;
            }
            i += 1;
            continue;
        }
        if arg == "-f" || arg == "--format" {
            if let Some(&fmt) = args.get(i + 1)
                && is_non_tree_cargo_format(fmt)
            {
                return None;
            }
            i += 2;
            continue;
        }
        if let Some(fmt) = arg.strip_prefix("--format=") {
            if is_non_tree_cargo_format(fmt) {
                return None;
            }
            i += 1;
            continue;
        }
        if arg == "--json" || arg == "--message-format=json" {
            return None;
        }
        if arg == "--invert" {
            inverted = true;
            if args.get(i + 1).is_some_and(|v| !v.starts_with('-')) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if arg.starts_with("--invert=") {
            inverted = true;
            i += 1;
            continue;
        }
        if arg == "-i" {
            inverted = true;
            if args.get(i + 1).is_some_and(|v| !v.starts_with('-')) {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if arg.starts_with("-i") && !arg.starts_with("--") {
            inverted = true;
            i += 1;
            continue;
        }
        if arg == "-d" || arg == "--duplicates" {
            duplicates_mode = true;
            inverted = true;
            i += 1;
            continue;
        }
        // Combined short flags like `-di` or `-id`.
        if arg.starts_with('-')
            && !arg.starts_with("--")
            && arg.len() > 2
            && arg[1..]
                .bytes()
                .all(|b| matches!(b, b'd' | b'i' | b'q' | b'v'))
        {
            if arg.contains('d') {
                duplicates_mode = true;
                inverted = true;
            }
            if arg.contains('i') {
                inverted = true;
            }
            i += 1;
            continue;
        }
        if matches!(
            arg,
            "-p" | "--package"
                | "-e"
                | "--edges"
                | "--depth"
                | "--target"
                | "--charset"
                | "--manifest-path"
                | "--prune"
                | "-F"
                | "--features"
                | "--color"
                | "--exclude"
        ) {
            i += 2;
            continue;
        }
        i += 1;
    }
    Some(ToolKind::CargoTree {
        inverted,
        duplicates_mode,
    })
}

fn is_non_tree_cargo_format(fmt: &str) -> bool {
    fmt.contains('\t')
        || fmt.contains("\\t")
        || fmt.contains('|')
        || fmt.contains(',')
        || !fmt.contains("{p}")
}

fn detect_npm_ls(args: &[&str]) -> Option<ToolKind> {
    let args = justless_shell::filters::js_workspace_args("npm", args)?;
    let (&sub, rest) = args.split_first()?;
    if !matches!(sub, "ls" | "list") {
        return None;
    }
    if has_js_machine_flag(rest) {
        return None;
    }
    Some(ToolKind::NpmLs)
}

fn detect_pnpm_list(args: &[&str]) -> Option<ToolKind> {
    let args = justless_shell::filters::js_workspace_args("pnpm", args)?;
    let (&sub, tail) = args.split_first()?;
    let kind = match sub {
        "list" | "ls" => ToolKind::PnpmList,
        "why" => ToolKind::PnpmWhy,
        _ => return None,
    };
    if has_js_machine_flag(tail) {
        return None;
    }
    Some(kind)
}

fn is_safe_rel_cwd(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with(['/', '\\', '~'])
        || (path.len() >= 2 && path.as_bytes()[1] == b':')
    {
        return false;
    }
    path.split(['/', '\\']).all(|seg| seg != "..")
}

fn detect_bun_pm_ls(mut args: &[&str]) -> Option<ToolKind> {
    while let Some((&arg, tail)) = args.split_first() {
        if arg == "pm" {
            break;
        }
        if arg == "--cwd" {
            let dir = *tail.first()?;
            if !is_safe_rel_cwd(dir) {
                return None;
            }
            args = &tail[1..];
        } else if let Some(dir) = arg.strip_prefix("--cwd=") {
            if !is_safe_rel_cwd(dir) {
                return None;
            }
            args = tail;
        } else {
            return None;
        }
    }
    let ["pm", "ls", tail @ ..] = args else {
        return None;
    };
    if tail.iter().any(|&a| {
        matches!(a, "-h" | "--help" | "-V" | "--version" | "--json" | "-j")
            || a.starts_with("--json=")
    }) {
        return None;
    }
    Some(ToolKind::BunPmLs)
}

fn detect_yarn_list(args: &[&str]) -> Option<ToolKind> {
    let args = justless_shell::filters::js_workspace_args("yarn", args)?;
    let (&sub, rest) = args.split_first()?;
    if !matches!(sub, "list" | "ls") {
        return None;
    }
    if rest
        .iter()
        .any(|&a| matches!(a, "--json" | "-j" | "--ndjson") || a.starts_with("--json="))
    {
        return None;
    }
    Some(ToolKind::YarnList)
}

fn detect_uv_tree(mut args: &[&str]) -> Option<ToolKind> {
    while let Some((&arg, tail)) = args.split_first() {
        if matches!(arg, "tree" | "pip") {
            break;
        }
        if matches!(
            arg,
            "-q" | "--quiet"
                | "-v"
                | "--verbose"
                | "--offline"
                | "--no-progress"
                | "--no-config"
                | "--native-tls"
                | "--no-cache"
                | "-n"
                | "--managed-python"
                | "--no-managed-python"
                | "--no-python-downloads"
        ) || arg.starts_with("--directory=")
            || arg.starts_with("--project=")
            || arg.starts_with("--config-file=")
            || arg.starts_with("--cache-dir=")
            || arg.starts_with("--color=")
        {
            args = tail;
        } else if matches!(
            arg,
            "--directory" | "--project" | "--config-file" | "--cache-dir" | "--color"
        ) && !tail.is_empty()
        {
            args = &tail[1..];
        } else {
            return None;
        }
    }
    let (pip, tail) = match args {
        ["tree", tail @ ..] => (false, tail),
        ["pip", "tree", tail @ ..] => (true, tail),
        _ => return None,
    };
    let mut inverted = false;
    for &arg in tail {
        if arg == "--" {
            break;
        }
        let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
        if matches!(
            flag,
            "-h" | "--help" | "-V" | "--version" | "--json" | "--outdated" | "--show-sizes"
        ) {
            return None;
        }
        if flag == "--invert" {
            inverted = true;
        }
    }
    Some(ToolKind::UvTree { pip, inverted })
}

fn has_js_machine_flag(args: &[&str]) -> bool {
    args.iter().any(|&a| {
        matches!(
            a,
            "--json" | "-j" | "--parseable" | "-p" | "--long" | "-l" | "--ndjson" | "--yaml"
        ) || a.starts_with("--json=")
            || a.starts_with("--parseable=")
            || a.starts_with("--long=")
    })
}

fn detect_pipdeptree(args: &[&str]) -> Option<ToolKind> {
    let mut reverse = false;
    for &arg in args {
        if matches!(
            arg,
            "--json" | "--json-tree" | "-j" | "--graph-output" | "--mermaid" | "--freeze" | "-f"
        ) || arg.starts_with("--graph-output=")
            || arg.starts_with("--json")
        {
            return None;
        }
        if matches!(arg, "-r" | "--reverse") {
            reverse = true;
        }
    }
    Some(ToolKind::Pipdeptree { reverse })
}

fn detect_go_mod_graph(mut args: &[&str]) -> Option<ToolKind> {
    while let Some((&arg, tail)) = args.split_first() {
        if arg == "-C" && !tail.is_empty() {
            args = &tail[1..];
        } else {
            break;
        }
    }
    let ["mod", "graph", tail @ ..] = args else {
        return None;
    };
    if tail.iter().any(|&a| {
        matches!(a, "-json" | "--json") || a.starts_with("-f") || a.starts_with("--format")
    }) {
        return None;
    }
    Some(ToolKind::GoModGraph)
}

fn detect_mvn_tree(args: &[&str]) -> Option<ToolKind> {
    let mut has_goal = false;
    for &arg in args {
        if let Some(val) = arg.strip_prefix("-DoutputType=")
            && !val.eq_ignore_ascii_case("text")
        {
            return None;
        }
        if arg == "dependency:tree" || (arg.ends_with(":tree") && arg.contains("dependency")) {
            has_goal = true;
        }
    }
    has_goal.then_some(ToolKind::MvnDependencyTree)
}

fn detect_gradle_deps(args: &[&str]) -> Option<ToolKind> {
    let mut has_task = false;
    for &arg in args {
        if matches!(arg, "--json" | "-j") {
            return None;
        }
        if !arg.starts_with('-') && (arg == "dependencies" || arg.ends_with(":dependencies")) {
            has_task = true;
        }
    }
    has_task.then_some(ToolKind::GradleDependencies)
}

fn detect_pub_deps(mut args: &[&str], is_flutter: bool) -> Option<ToolKind> {
    // Allow safe leading flags before `pub` (e.g. `flutter --no-color pub deps`).
    let mut saw_pub = false;
    while let Some((&arg, tail)) = args.split_first() {
        if arg == "pub" {
            saw_pub = true;
            args = tail;
            break;
        }
        if matches!(
            arg,
            "--no-color"
                | "--color"
                | "--suppress-analytics"
                | "--disable-analytics"
                | "--no-version-check"
                | "-v"
                | "--verbose"
        ) || arg.starts_with("--directory=")
        {
            args = tail;
        } else if matches!(arg, "-C" | "--directory") && !tail.is_empty() {
            args = &tail[1..];
        } else {
            return None;
        }
    }
    if !saw_pub {
        return None;
    }
    // Skip `pub` options before `deps` (e.g. `dart pub -C packages/app deps`).
    let mut saw_deps = false;
    while let Some((&arg, tail)) = args.split_first() {
        if arg == "deps" {
            saw_deps = true;
            args = tail;
            break;
        }
        if matches!(arg, "--no-color" | "--color" | "-v" | "--verbose")
            || arg.starts_with("--directory=")
        {
            args = tail;
        } else if matches!(arg, "-C" | "--directory") && !tail.is_empty() {
            args = &tail[1..];
        } else {
            return None;
        }
    }
    if !saw_deps {
        return None;
    }
    // Reject machine/non-tree output modes (`--json`, `--executables`, `--style=compact`/`list`, `-h`).
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        if arg == "--" {
            break;
        }
        if matches!(arg, "--json" | "-h" | "--help" | "--executables") {
            return None;
        }
        if let Some(style) = arg
            .strip_prefix("--style=")
            .or_else(|| arg.strip_prefix("-s="))
        {
            if style != "tree" {
                return None;
            }
            i += 1;
            continue;
        }
        if matches!(arg, "-s" | "--style") {
            if args.get(i + 1).copied() != Some("tree") {
                return None;
            }
            i += 2;
            continue;
        }
        if matches!(arg, "-C" | "--directory") {
            i += 2;
            continue;
        }
        i += 1;
    }
    Some(ToolKind::PubDeps { is_flutter })
}

// ---------------------------------------------------------------------------
// Generic text helpers
// ---------------------------------------------------------------------------

fn looks_like_json(trimmed: &str) -> bool {
    if trimmed.starts_with('{') {
        return true;
    }
    if trimmed.starts_with('[')
        && !trimmed.starts_with("[INFO]")
        && !trimmed.starts_with("[WARNING]")
        && !trimmed.starts_with("[ERROR]")
        && !trimmed.starts_with("[build-dependencies]")
        && !trimmed.starts_with("[dev-dependencies]")
        && !trimmed.starts_with("[dependencies]")
        && (trimmed.starts_with("[{")
            || trimmed.starts_with("[\"")
            || trimmed.starts_with("[]")
            || serde_json::from_str::<serde_json::Value>(trimmed).is_ok())
    {
        return true;
    }
    false
}

/// Parse leading tree gutter (`' '`, `'│'`, `'|'`) + branch connector
/// (`├── `, `└── `, `├─┬ `, `└─┬ `, `├─ `, `└─ `, `+--- `, `\--- `, `+-- `,
/// `|-- `, `` `-- ``, `\-- `, `+- `, `\- `, or optionally indented `- `).
/// Returns `(connector_char_col, remainder_after_connector)`.
fn split_tree_prefix(line: &str, allow_dash_bullet: bool) -> Option<(usize, &str)> {
    let mut char_col = 0usize;
    let mut byte_pos = 0usize;
    for (idx, ch) in line.char_indices() {
        if matches!(ch, ' ' | '│' | '|') {
            // Check if `|` starts an ASCII branch connector (`|-- ` or `|- `).
            if ch == '|' && ascii_branch_len(&line[idx..]).is_some() {
                byte_pos = idx;
                break;
            }
            char_col += 1;
            byte_pos = idx + ch.len_utf8();
        } else {
            byte_pos = idx;
            break;
        }
    }
    let tail = &line[byte_pos..];
    if tail.is_empty() {
        return None;
    }
    if let Some(len) = utf8_branch_len(tail) {
        return Some((char_col, &tail[len..]));
    }
    if let Some(len) = ascii_branch_len(tail) {
        return Some((char_col, &tail[len..]));
    }
    if allow_dash_bullet
        && char_col >= 2
        && let Some(rest) = tail.strip_prefix("- ")
    {
        return Some((char_col, rest));
    }
    None
}

fn utf8_branch_len(s: &str) -> Option<usize> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !matches!(first, '├' | '└') {
        return None;
    }
    let mut dashes = 0usize;
    let mut saw_tee = false;
    for (idx, ch) in chars {
        match ch {
            '─' if !saw_tee && dashes < 4 => dashes += 1,
            '┬' if dashes >= 1 && !saw_tee => saw_tee = true,
            ' ' if dashes >= 1 => return Some(idx + 1),
            _ => return None,
        }
    }
    None
}

fn ascii_branch_len(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let first = *bytes.first()?;
    if !matches!(first, b'+' | b'|' | b'`' | b'\\' | b'\'') {
        return None;
    }
    let mut dashes = 0usize;
    let mut i = 1;
    while i < bytes.len() && bytes[i] == b'-' && dashes < 4 {
        dashes += 1;
        i += 1;
    }
    let min_dashes = if first == b'\'' { 2 } else { 1 };
    if dashes >= min_dashes && bytes.get(i) == Some(&b' ') {
        Some(i + 1)
    } else {
        None
    }
}

/// Strip leading gutter characters (`' '`, `'│'`, `'|'`) and return `(gutter_char_width, remainder)`.
fn strip_gutter(line: &str) -> (usize, &str) {
    let mut char_col = 0usize;
    let mut byte_pos = 0usize;
    for (idx, ch) in line.char_indices() {
        if matches!(ch, ' ' | '│' | '|') {
            char_col += 1;
            byte_pos = idx + ch.len_utf8();
        } else {
            byte_pos = idx;
            break;
        }
    }
    (char_col, &line[byte_pos..])
}

/// Natural version comparison (`v0.9.0` < `v0.10.0` < `v1.0.109` < `v2.0.87`).
fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let a_s = a
        .strip_prefix('v')
        .or_else(|| a.strip_prefix('V'))
        .unwrap_or(a);
    let b_s = b
        .strip_prefix('v')
        .or_else(|| b.strip_prefix('V'))
        .unwrap_or(b);
    let mut ai = version_chunks(a_s);
    let mut bi = version_chunks(b_s);
    loop {
        match (ai.next(), bi.next()) {
            (Some(ac), Some(bc)) => {
                let ord = match (ac, bc) {
                    (VerChunk::Num(an), VerChunk::Num(bn)) => an.cmp(&bn),
                    (VerChunk::Num(_), VerChunk::Text(_)) => std::cmp::Ordering::Greater,
                    (VerChunk::Text(_), VerChunk::Num(_)) => std::cmp::Ordering::Less,
                    (VerChunk::Text(at), VerChunk::Text(bt)) => at.cmp(bt),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (None, None) => return a.cmp(b),
        }
    }
}

enum VerChunk<'a> {
    Num(u64),
    Text(&'a str),
}

fn version_chunks(s: &str) -> impl Iterator<Item = VerChunk<'_>> {
    let mut rest = s;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let first_digit = rest.as_bytes()[0].is_ascii_digit();
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_digit() == first_digit)
            .count();
        let (head, tail) = rest.split_at(len);
        rest = tail;
        if first_digit {
            match head.parse::<u64>() {
                Ok(n) => Some(VerChunk::Num(n)),
                Err(_) => Some(VerChunk::Text(head)),
            }
        } else {
            Some(VerChunk::Text(head))
        }
    })
}

#[derive(Default)]
struct TreeBuilder {
    nodes: Vec<TreeNode>,
    roots: Vec<usize>,
    stack: Vec<(isize, usize)>,
    active_sections: HashMap<usize, String>,
    problems: Vec<ProblemLine>,
    tree_lines: usize,
    connector_lines: usize,
    unparsed: usize,
    max_depth: usize,
}

impl TreeBuilder {
    /// Pop one frame from `self.stack`, propagating its finalized `subtree_last_line`
    /// to its immediate parent in O(1) so tree construction stays strict O(N) even at
    /// depth 1,000+.
    #[inline]
    fn pop_one(&mut self) {
        if let Some((_, popped_idx)) = self.stack.pop() {
            self.active_sections.remove(&popped_idx);
            let child_last = self.nodes[popped_idx].subtree_last_line;
            if let Some(&(_, parent_idx)) = self.stack.last()
                && child_last > self.nodes[parent_idx].subtree_last_line
            {
                self.nodes[parent_idx].subtree_last_line = child_last;
            }
        }
    }

    fn clear_stack(&mut self) {
        while !self.stack.is_empty() {
            self.pop_one();
        }
        self.active_sections.clear();
    }

    fn problem(&mut self, text: impl Into<String>, line: usize) {
        self.problems.push(ProblemLine {
            text: text.into(),
            line,
        });
    }

    fn pop_to(&mut self, col: isize) {
        while let Some(&(top_col, _)) = self.stack.last() {
            if top_col >= col {
                self.pop_one();
            } else {
                break;
            }
        }
    }

    fn set_section(&mut self, col: isize, sec: Option<&str>, line_no: usize) -> bool {
        self.pop_to(col);
        let Some(&(_, parent_idx)) = self.stack.last() else {
            return false;
        };
        if let Some(sec_name) = sec {
            self.active_sections.insert(parent_idx, sec_name.to_owned());
        } else {
            self.active_sections.remove(&parent_idx);
        }
        if line_no > self.nodes[parent_idx].subtree_last_line {
            self.nodes[parent_idx].subtree_last_line = line_no;
        }
        self.tree_lines += 1;
        true
    }

    fn push(&mut self, col: isize, mut node: TreeNode) -> usize {
        self.pop_to(col);
        let idx = self.nodes.len();
        if let Some(&(_, parent_idx)) = self.stack.last() {
            if node.section.is_none() {
                node.section = self.active_sections.get(&parent_idx).cloned();
            }
            let line = node.line;
            self.nodes.push(node);
            self.nodes[parent_idx].children.push(idx);
            if line > self.nodes[parent_idx].subtree_last_line {
                self.nodes[parent_idx].subtree_last_line = line;
            }
        } else {
            self.nodes.push(node);
            self.roots.push(idx);
        }
        self.stack.push((col, idx));
        self.max_depth = self.max_depth.max(self.stack.len().saturating_sub(1));
        idx
    }

    fn into_tree(
        mut self,
        tool_label: impl Into<String>,
        style: DisplayStyle,
        config_roots: bool,
        package_forest: bool,
        project_title: Option<String>,
        empty_configs: usize,
    ) -> ParsedTree {
        self.clear_stack();
        ParsedTree {
            tool_label: tool_label.into(),
            style,
            roots: self.roots,
            nodes: self.nodes,
            problems: self.problems,
            config_roots,
            package_forest,
            project_title,
            empty_configs,
            tree_lines: self.tree_lines,
            max_depth: self.max_depth,
        }
    }
}

/// Detect structured conflict, unmet-peer, deprecation, or vulnerability
/// annotations on a tree line without false-positiving on normal package names
/// (such as the Rust crate `critical-section` or a package named `deprecated`).
fn detect_inline_problem_annotation(raw: &str) -> Option<&'static str> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();

    // 1. Unmet / invalid / missing / extraneous peer/dependency markers (npm/pnpm/yarn).
    if s.contains("UNMET PEER")
        || s.contains("UNMET DEPENDENCY")
        || s.contains("UNMET OPTIONAL")
        || s.starts_with("✕ ")
        || lower.contains("unmet peer")
        || lower.contains("missing peer")
        || lower.contains("peer dep missing")
        || lower.contains("peer invalid")
    {
        return Some("unmet");
    }

    // 2. Vulnerability annotations (`CRITICAL`/`HIGH` in bracketed/parenthesized or
    //    advisory context, `CVE-`, `GHSA-`, `vulnerable`/`vulnerability`).
    if has_vuln_annotation(s, &lower) {
        return Some("vulnerable");
    }

    // 3. Circular / cyclic / conflict / diverged annotations.
    if lower.contains("(circular dependency")
        || lower.contains("cyclic dependency")
        || lower.contains("(cyclic")
        || lower.contains("[cyclic")
        || lower.contains("(cycle")
        || lower.contains("[cycle")
        || lower.contains("omitted for conflict")
        || lower.contains("omitted for cycle")
        || lower.contains("(conflict")
        || lower.contains("[conflict")
        || lower.contains("(incompatible")
        || lower.contains("[incompatible")
        || lower.contains("(diverged")
        || lower.contains("[diverged")
    {
        return Some("conflict");
    }

    // 4. Deprecation / abandonment / retraction / yanked / retired annotations
    //    (in parens/brackets or trailing after a package + version, never at pos 0).
    if has_deprecated_annotation(&lower) {
        return Some("deprecated");
    }

    None
}

fn has_vuln_annotation(raw: &str, lower: &str) -> bool {
    if raw.contains("CVE-") || raw.contains("GHSA-") {
        return true;
    }
    if lower.contains("(vulnerab") || lower.contains("[vulnerab") || lower.contains(" vulnerab") {
        return true;
    }
    for sev in ["CRITICAL", "HIGH"] {
        for (pos, _) in raw.match_indices(sev) {
            let before = pos
                .checked_sub(1)
                .and_then(|i| raw.as_bytes().get(i))
                .copied();
            let after = raw.as_bytes().get(pos + sev.len()).copied();
            let left_ok =
                before.is_none_or(|b| matches!(b, b' ' | b'\t' | b'(' | b'[' | b':' | b','));
            let right_ok =
                after.is_none_or(|b| matches!(b, b' ' | b'\t' | b')' | b']' | b':' | b',' | b'!'));
            if !left_ok || !right_ok {
                continue;
            }
            let in_delim =
                matches!(before, Some(b'(' | b'[')) || matches!(after, Some(b')' | b']'));
            let has_context = lower.contains("vulnerab")
                || lower.contains("severity")
                || lower.contains("advisory")
                || lower.contains("security");
            if in_delim || has_context {
                return true;
            }
        }
    }
    false
}

fn has_deprecated_annotation(lower: &str) -> bool {
    if lower.contains("(deprecated")
        || lower.contains("[deprecated")
        || lower.contains("(abandoned")
        || lower.contains("[abandoned")
        || lower.contains(" is abandoned")
        || lower.contains("(yanked")
        || lower.contains("[yanked")
        || lower.contains("(discontinued")
        || lower.contains("[discontinued")
        || lower.contains("(retracted")
        || lower.contains("[retracted")
        || lower.contains("(retired")
        || lower.contains("[retired")
    {
        return true;
    }
    // Trailing ` deprecated` or ` deprecated: ...` after a package/version token.
    if let Some(pos) = lower.find(" deprecated") {
        let after = lower.as_bytes().get(pos + " deprecated".len()).copied();
        if pos > 0 && after.is_none_or(|b| matches!(b, b' ' | b':' | b'(' | b'[' | b',')) {
            return true;
        }
    }
    false
}

/// Strip trailing parenthesized/bracketed or keyword problem annotations
/// (`(deprecated)`, `[HIGH vulnerability]`, ` deprecated`, `(yanked)`, etc.)
/// so underlying tree nodes still parse cleanly after being recorded as problems.
fn strip_trailing_problem_annotations(raw: &str) -> (&str, Option<&'static str>) {
    let mut s = raw.trim();
    let mut found: Option<&'static str> = None;
    loop {
        let lower = s.to_ascii_lowercase();
        if lower.ends_with(" deprecated") {
            found.get_or_insert("deprecated");
            s = s[..s.len() - " deprecated".len()].trim_end();
            continue;
        }
        if let Some(pos) = lower.find(" deprecated:")
            && pos > 0
        {
            found.get_or_insert("deprecated");
            s = s[..pos].trim_end();
            continue;
        }
        if s.ends_with(')')
            && let Some(open) = s.rfind(" (")
            && let Some(tag) = detect_inline_problem_annotation(&s[open + 1..])
        {
            found.get_or_insert(tag);
            s = s[..open].trim_end();
            continue;
        }
        if s.ends_with(']')
            && let Some(open) = s.rfind(" [")
            && let Some(tag) = detect_inline_problem_annotation(&s[open + 1..])
        {
            found.get_or_insert(tag);
            s = s[..open].trim_end();
            continue;
        }
        break;
    }
    (s, found)
}

// ---------------------------------------------------------------------------
// Parser 1: cargo tree
// ---------------------------------------------------------------------------

fn parse_cargo_tree(stdout: &str, inverted: bool, duplicates_mode: bool) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        if line.trim().is_empty() {
            b.clear_stack();
            continue;
        }

        // Capture cargo warnings / errors if present on stdout.
        let trimmed = line.trim_start();
        if trimmed.starts_with("warning:")
            || trimmed.starts_with("error:")
            || trimmed.starts_with("error[")
        {
            b.problem(trimmed, line_no);
            continue;
        }

        // Check tree connector lines (`├──`, `└──`, `|--`, `` `-- ``, `\--`).
        if let Some((col, rest)) = split_tree_prefix(line, false) {
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            if inline_prob.is_some() {
                b.problem(rest_trimmed, line_no);
            }
            let (clean_rest, _) = strip_trailing_problem_annotations(rest_trimmed);
            let Some(parsed) = parse_cargo_node(clean_rest) else {
                b.unparsed += 1;
                continue;
            };
            if b.stack.is_empty() {
                b.unparsed += 1;
                continue;
            }
            let mut node = parsed.into_tree_node(line_no);
            if let Some(tag) = inline_prob {
                node.status_tag = Some(tag.to_owned());
            }
            b.push(col as isize, node);
            b.tree_lines += 1;
            b.connector_lines += 1;
            continue;
        }

        // Check `[build-dependencies]` / `[dev-dependencies]` / `[dependencies]`.
        let (gutter_w, after_gutter) = strip_gutter(line);
        if let Some(sec) = parse_cargo_section(after_gutter) {
            if !b.set_section(gutter_w as isize, sec, line_no) {
                b.unparsed += 1;
            }
            continue;
        }

        // Support `--prefix depth` (`0my-app v0.1.0`, `1anyhow v1.0.86`).
        if let Some((depth, rest)) = split_cargo_depth_prefix(line) {
            if let Some(sec) = parse_cargo_section(rest) {
                b.set_section(depth as isize, sec, line_no);
                continue;
            }
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            let (clean_rest, _) = strip_trailing_problem_annotations(rest_trimmed);
            if let Some(parsed) = parse_cargo_node(clean_rest) {
                if inline_prob.is_some() {
                    b.problem(rest_trimmed, line_no);
                }
                let col = if depth == 0 {
                    b.clear_stack();
                    -1
                } else {
                    if b.stack.is_empty() {
                        b.unparsed += 1;
                        continue;
                    }
                    depth as isize
                };
                let mut node = parsed.into_tree_node(line_no);
                if let Some(tag) = inline_prob {
                    node.status_tag = Some(tag.to_owned());
                }
                b.push(col, node);
                b.tree_lines += 1;
                if depth > 0 {
                    b.connector_lines += 1;
                }
                continue;
            }
        }

        // Otherwise expect a root package line at column 0.
        if !line.starts_with(' ')
            && let Some(parsed) = parse_cargo_node(line)
        {
            b.clear_stack();
            b.push(-1, parsed.into_tree_node(line_no));
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty() || b.connector_lines == 0 || b.unparsed > (b.tree_lines / 20).max(2) {
        return None;
    }

    let tool_label = if duplicates_mode {
        "cargo tree -d"
    } else if inverted {
        "cargo tree -i"
    } else {
        "cargo tree"
    };

    Some(b.into_tree(tool_label, DisplayStyle::Cargo, false, false, None, 0))
}

fn parse_cargo_section(s: &str) -> Option<Option<&'static str>> {
    match s.trim() {
        "[build-dependencies]" => Some(Some("build")),
        "[dev-dependencies]" => Some(Some("dev")),
        "[dependencies]" => Some(None),
        _ => None,
    }
}

fn split_cargo_depth_prefix(line: &str) -> Option<(usize, &str)> {
    let digits = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let rest = &line[digits..];
    if rest.is_empty() || rest.starts_with(' ') {
        return None;
    }
    let depth: usize = line[..digits].parse().ok()?;
    Some((depth, rest))
}

struct ParsedCargoNode {
    name: String,
    version: String,
    deduped: bool,
    proc_macro: bool,
    workspace_path: Option<String>,
}

impl ParsedCargoNode {
    fn into_tree_node(self, line: usize) -> TreeNode {
        TreeNode {
            name: self.name,
            version: self.version,
            requested_version: None,
            section: None,
            deduped: self.deduped,
            proc_macro: self.proc_macro,
            constraint: false,
            status_tag: None,
            workspace_path: self.workspace_path,
            line,
            subtree_last_line: line,
            children: Vec::new(),
        }
    }
}

fn parse_cargo_node(raw: &str) -> Option<ParsedCargoNode> {
    if raw.contains('\t') {
        return None;
    }
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut deduped = false;
    let mut proc_macro = false;
    let mut workspace_path = None;

    // Peel off known parenthetical annotations from the right.
    loop {
        if let Some(before) = s.strip_suffix(" (*)") {
            deduped = true;
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" (proc-macro)") {
            proc_macro = true;
            s = before.trim_end();
        } else if s.ends_with(')')
            && let Some(open) = s.rfind(" (")
        {
            let inner = &s[open + 2..s.len() - 1];
            if inner.contains('/')
                || inner.contains('\\')
                || inner.contains("://")
                || inner.starts_with("http")
                || inner.starts_with("git+")
                || inner.starts_with("registry+")
            {
                workspace_path = Some(inner.to_owned());
                s = s[..open].trim_end();
            } else {
                break;
            }
        } else {
            break;
        }
    }

    // Handle `cargo tree -e features`: `<crate> feature "<name>"`.
    let mut parts = s.split_whitespace();
    let name = parts.next()?;
    if !is_valid_crate_name(name) {
        return None;
    }
    let second = parts.next()?;
    if second == "feature" {
        let feat = parts.next()?;
        if parts.next().is_some() || !feat.starts_with('"') {
            return None;
        }
        return Some(ParsedCargoNode {
            name: format!("{name} feature {feat}"),
            version: String::new(),
            deduped,
            proc_macro,
            workspace_path,
        });
    }

    // Standard `cargo tree`: `<name> v<version>` with no extra table columns.
    if parts.next().is_some() {
        return None;
    }
    if !is_cargo_version(second) {
        return None;
    }
    Some(ParsedCargoNode {
        name: name.to_owned(),
        version: second.to_owned(),
        deduped,
        proc_macro,
        workspace_path,
    })
}

fn is_valid_crate_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_cargo_version(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('v') else {
        return false;
    };
    rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

// ---------------------------------------------------------------------------
// Parser 2: npm ls / pnpm list / yarn list
// ---------------------------------------------------------------------------

fn parse_js_tree(stdout: &str, kind: ToolKind) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();
    let is_pnpm = matches!(kind, ToolKind::PnpmList | ToolKind::PnpmWhy);
    let is_yarn = kind == ToolKind::YarnList;
    let is_bun = kind == ToolKind::BunPmLs;
    // Track whether we are inside a pnpm section (`dependencies:`, `devDependencies:`, ...).
    let mut pnpm_section: Option<Option<String>> = None;

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Boilerplate lines for pnpm / yarn / npm.
        if trimmed.starts_with("Legend:")
            || trimmed.starts_with("yarn list v")
            || (is_yarn && trimmed.starts_with("Done in "))
            || (is_yarn && trimmed.starts_with("info "))
        {
            continue;
        }

        // Standalone npm/pnpm/yarn error/warning lines.
        if is_js_standalone_problem(trimmed) {
            b.problem(trimmed, line_no);
            continue;
        }

        // pnpm section headers (`dependencies:`, `devDependencies:`, ...).
        if is_pnpm && let Some(sec) = parse_pnpm_section(trimmed) {
            pnpm_section = Some(sec.map(str::to_owned));
            continue;
        }

        // Tree connector line (`├──`, `├─┬`, `└──`, `└─┬`, `├─`, `└─`, `+--`, etc.).
        if let Some((col, rest)) = split_tree_prefix(line, false) {
            let rest_trimmed = rest.trim();
            if rest_trimmed == "(empty)" {
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            if is_js_inline_problem(rest_trimmed) {
                b.problem(rest_trimmed, line_no);
            }
            if let Some(parsed) = parse_js_node(rest_trimmed, is_pnpm) {
                let mut node = parsed.into_tree_node(line_no);
                // Yarn list often has no depth-0 root line: col 0 items are top-level roots.
                if is_yarn && b.roots.is_empty() && col == 0 {
                    node.section = None;
                }
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            // If an UNMET line doesn't parse as normal `pkg@ver`, still keep tree alignment.
            if is_js_inline_problem(rest_trimmed) {
                let placeholder = TreeNode {
                    status_tag: Some("problem".to_owned()),
                    ..TreeNode::new(rest_trimmed, "", line_no)
                };
                b.push(col as isize, placeholder);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        // Unconnected lines: either a root project header (`app@1.0.0 /path`) or
        // a pnpm direct dependency under a section (`express 4.21.1`).
        if !line.starts_with(' ') {
            if is_pnpm && let Some(sec_opt) = &pnpm_section {
                // Distinguish a new monorepo project root (`pkg@1.0.0 /abs/path`) from a direct dep.
                if looks_like_js_project_root(trimmed) {
                    pnpm_section = None;
                    b.clear_stack();
                    if let Some(parsed) = parse_js_node(trimmed, true) {
                        b.push(-2, parsed.into_tree_node(line_no));
                        b.tree_lines += 1;
                        continue;
                    }
                } else {
                    if is_js_inline_problem(trimmed) {
                        b.problem(trimmed, line_no);
                    }
                    if let Some(parsed) = parse_js_node(trimmed, true) {
                        let mut node = parsed.into_tree_node(line_no);
                        node.section = sec_opt.clone();
                        b.push(-1, node);
                        b.tree_lines += 1;
                        b.connector_lines += 1;
                        continue;
                    }
                }
            }

            if is_bun && let Some(root_node) = parse_bun_root_line(trimmed, line_no) {
                b.clear_stack();
                b.push(-2, root_node);
                b.tree_lines += 1;
                continue;
            }

            if let Some(parsed) = parse_js_node(trimmed, is_pnpm) {
                b.clear_stack();
                pnpm_section = None;
                b.push(-2, parsed.into_tree_node(line_no));
                b.tree_lines += 1;
                continue;
            }
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty() || b.connector_lines == 0 || b.unparsed > (b.tree_lines / 15).max(3) {
        return None;
    }

    let tool_label = match kind {
        ToolKind::NpmLs => "npm ls",
        ToolKind::PnpmList => "pnpm list",
        ToolKind::PnpmWhy => "pnpm why",
        ToolKind::YarnList => "yarn list",
        ToolKind::BunPmLs => "bun pm ls",
        _ => unreachable!(),
    };
    // Yarn list without a depth-0 root produces a forest of top-level entries.
    let package_forest = is_yarn && b.roots.len() > 1;
    Some(b.into_tree(tool_label, DisplayStyle::Js, false, package_forest, None, 0))
}

/// Parse a `bun pm ls` root line: `/workspace/my-app node_modules (142)`.
fn parse_bun_root_line(trimmed: &str, line: usize) -> Option<TreeNode> {
    let (path_raw, rest) = trimmed.split_once(" node_modules (")?;
    let count_str = rest.strip_suffix(')')?;
    if count_str.is_empty() || !count_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let path = path_raw.trim();
    if path.is_empty() {
        return None;
    }
    let name = path
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(path);
    Some(TreeNode {
        workspace_path: Some(path.to_owned()),
        ..TreeNode::new(name, "", line)
    })
}

fn is_js_standalone_problem(trimmed: &str) -> bool {
    let starts_with_warn = trimmed
        .strip_prefix("WARN")
        .is_some_and(|rest| rest.starts_with(char::is_whitespace));
    let starts_with_error = trimmed
        .strip_prefix("ERROR")
        .is_some_and(|rest| rest.starts_with(char::is_whitespace));
    trimmed.starts_with("npm ERR!")
        || trimmed.starts_with("npm error")
        || trimmed.starts_with("npm WARN")
        || trimmed.starts_with("ERR_PNPM_")
        || starts_with_warn
        || starts_with_error
        || trimmed.starts_with("missing:")
        || trimmed.starts_with("extraneous:")
        || trimmed.starts_with("invalid:")
        || trimmed.starts_with("peer dep missing:")
        || trimmed.starts_with("peer invalid:")
        || trimmed.starts_with("UNMET ")
        || trimmed.starts_with("✕ ")
}

fn is_js_inline_problem(s: &str) -> bool {
    s.contains("UNMET DEPENDENCY")
        || s.contains("UNMET PEER DEPENDENCY")
        || s.contains("UNMET OPTIONAL DEPENDENCY")
        || s.contains("invalid:")
        || s.contains("missing:")
        || s.contains("extraneous:")
        || s.contains("peer missing")
        || s.contains("peer invalid")
        || s.contains("peer dep missing")
        || s.ends_with(" missing")
        || s.ends_with(" extraneous")
        || s.ends_with(" invalid")
        || detect_inline_problem_annotation(s).is_some()
}

fn parse_pnpm_section(trimmed: &str) -> Option<Option<&'static str>> {
    match trimmed {
        "dependencies:" => Some(None),
        "devDependencies:" => Some(Some("dev")),
        "optionalDependencies:" => Some(Some("optional")),
        "peerDependencies:" => Some(Some("peer")),
        "unsavedDependencies:" => Some(Some("unsaved")),
        _ => None,
    }
}

fn looks_like_js_project_root(trimmed: &str) -> bool {
    if trimmed.contains(" (PRIVATE)") {
        return true;
    }
    let Some((_, rest)) = trimmed.split_once(' ') else {
        return false;
    };
    let rest = rest.trim_start();
    rest.starts_with('/')
        || rest.starts_with("./")
        || rest.starts_with("../")
        || (rest.len() >= 3 && rest.as_bytes()[1] == b':' && rest.as_bytes()[2] == b'\\')
}

struct ParsedJsNode {
    name: String,
    version: String,
    deduped: bool,
    status_tag: Option<String>,
    workspace_path: Option<String>,
}

impl ParsedJsNode {
    fn into_tree_node(self, line: usize) -> TreeNode {
        TreeNode {
            name: self.name,
            version: self.version,
            requested_version: None,
            section: None,
            deduped: self.deduped,
            proc_macro: false,
            constraint: false,
            status_tag: self.status_tag,
            workspace_path: self.workspace_path,
            line,
            subtree_last_line: line,
            children: Vec::new(),
        }
    }
}

fn parse_js_node(raw: &str, allow_space_version: bool) -> Option<ParsedJsNode> {
    let mut s = raw.trim();
    if s.is_empty() || s.contains('\t') {
        return None;
    }

    // Handle `UNMET [PEER|OPTIONAL] DEPENDENCY <spec>`.
    for prefix in [
        "UNMET PEER DEPENDENCY ",
        "UNMET OPTIONAL DEPENDENCY ",
        "UNMET DEPENDENCY ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let name = split_js_pkg_ver(rest.split_whitespace().next()?)
                .map(|(n, _)| n.to_owned())
                .unwrap_or_else(|| rest.split_whitespace().next().unwrap_or(rest).to_owned());
            return Some(ParsedJsNode {
                name,
                version: String::new(),
                deduped: false,
                status_tag: Some("unmet".to_owned()),
                workspace_path: None,
            });
        }
    }

    let mut deduped = false;
    let mut status_tag: Option<String> = None;
    let mut workspace_path: Option<String> = None;

    // Peel trailing vulnerability/deprecation/conflict annotations (already pinned in `problems`).
    let (stripped_prob, prob_tag) = strip_trailing_problem_annotations(s);
    if let Some(tag) = prob_tag {
        status_tag = Some(tag.to_owned());
        s = stripped_prob;
    }

    // Strip workspace symlink target `-> ./packages/foo` or `<- ../foo`.
    if let Some(pos) = s.find(" -> ") {
        let target = s[pos + 4..].trim();
        let target = target.split_whitespace().next().unwrap_or(target);
        workspace_path = Some(target.to_owned());
        let after = s[pos + 4..].trim();
        if after.contains("deduped") {
            deduped = true;
        }
        s = s[..pos].trim_end();
    } else if let Some(pos) = s.find(" <- ") {
        workspace_path = Some(s[pos + 4..].trim().to_owned());
        s = s[..pos].trim_end();
    }

    // Strip `invalid: ...`, `missing: ...`, `extraneous: ...`, `peer invalid: ...` trailers.
    for (kw, tag) in [
        (" peer invalid:", "invalid"),
        (" peer dep missing:", "missing"),
        (" invalid:", "invalid"),
        (" missing:", "missing"),
        (" extraneous:", "extraneous"),
    ] {
        if let Some(pos) = s.find(kw) {
            status_tag = Some(tag.to_owned());
            s = s[..pos].trim_end();
        }
    }

    // Peel trailing status words.
    loop {
        if let Some(before) = s.strip_suffix(" deduped") {
            deduped = true;
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" extraneous") {
            status_tag = Some("extraneous".to_owned());
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" missing") {
            status_tag = Some("missing".to_owned());
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" invalid") {
            status_tag = Some("invalid".to_owned());
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" (PRIVATE)") {
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" peer missing") {
            status_tag = Some("unmet".to_owned());
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" peer invalid") {
            status_tag = Some("invalid".to_owned());
            s = before.trim_end();
        } else if let Some(before) = s
            .strip_suffix(" (peer)")
            .or_else(|| s.strip_suffix(" (optional)"))
            .or_else(|| s.strip_suffix(" (dev)"))
            .or_else(|| s.strip_suffix(" (deduped)"))
        {
            if s.ends_with(" (deduped)") {
                deduped = true;
            }
            s = before.trim_end();
        } else if allow_space_version
            && let Some(before) = s
                .strip_suffix(" peer")
                .or_else(|| s.strip_suffix(" optional"))
                .or_else(|| s.strip_suffix(" dev"))
        {
            s = before.trim_end();
        } else {
            break;
        }
    }

    // Strip trailing filesystem path on root line (`my-app@1.0.0 /path/to/app`).
    if let Some((first, rest)) = s.split_once(' ') {
        let rest_t = rest.trim_start();
        if rest_t.starts_with('/')
            || rest_t.starts_with("./")
            || rest_t.starts_with("../")
            || (rest_t.len() >= 3 && rest_t.as_bytes()[1] == b':' && rest_t.as_bytes()[2] == b'\\')
        {
            workspace_path = Some(rest_t.to_owned());
            s = first;
        }
    }

    // Try `pkg@ver` (including scoped `@scope/pkg@ver`).
    if !s.contains(' ')
        && let Some((name, ver)) = split_js_pkg_ver(s)
    {
        if !is_valid_js_name(name) {
            return None;
        }
        let version = if status_tag.as_deref() == Some("missing") {
            String::new()
        } else {
            ver.to_owned()
        };
        return Some(ParsedJsNode {
            name: name.to_owned(),
            version,
            deduped,
            status_tag,
            workspace_path,
        });
    }

    // pnpm format: `<name> <version>` or `<name> link:../foo`.
    if allow_space_version && let Some((name, rest)) = s.split_once(' ') {
        let ver_tok = rest.trim();
        if is_valid_js_name(name) && !ver_tok.is_empty() && !ver_tok.contains(' ') {
            if let Some(link) = ver_tok.strip_prefix("link:") {
                return Some(ParsedJsNode {
                    name: name.to_owned(),
                    version: String::new(),
                    deduped,
                    status_tag,
                    workspace_path: Some(link.to_owned()),
                });
            }
            if is_js_version(ver_tok) {
                let version = if status_tag.as_deref() == Some("missing") {
                    String::new()
                } else {
                    ver_tok.to_owned()
                };
                return Some(ParsedJsNode {
                    name: name.to_owned(),
                    version,
                    deduped,
                    status_tag,
                    workspace_path,
                });
            }
        }
    }

    // Root without version (e.g., `my-app /path/to/app` where workspace_path was stripped).
    if workspace_path.is_some() && is_valid_js_name(s) {
        return Some(ParsedJsNode {
            name: s.to_owned(),
            version: String::new(),
            deduped,
            status_tag,
            workspace_path,
        });
    }

    None
}

fn split_js_pkg_ver(s: &str) -> Option<(&str, &str)> {
    // Handle npm alias `alias@npm:real@1.2.3` by finding the `@` after scope.
    let search_start = if s.starts_with('@') {
        s.find('/')? + 1
    } else {
        0
    };
    let rel = s[search_start..].find('@')?;
    let at = search_start + rel;
    let name = &s[..at];
    let ver = &s[at + 1..];
    if name.is_empty() || ver.is_empty() {
        return None;
    }
    Some((name, ver))
}

fn is_valid_js_name(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if let Some(rest) = s.strip_prefix('@') {
        let Some((scope, pkg)) = rest.split_once('/') else {
            return false;
        };
        !scope.is_empty()
            && !pkg.is_empty()
            && scope
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && pkg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    } else {
        s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    }
}

fn is_js_version(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_digit)
        || s.starts_with("npm:")
        || s.starts_with("workspace:")
        || s.starts_with("file:")
        || s.starts_with("git+")
}

// ---------------------------------------------------------------------------
// Parser 3: pipdeptree
// ---------------------------------------------------------------------------

fn parse_pipdeptree(stdout: &str, reverse: bool) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();
    let mut in_warning_block = false;

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_warning_block = false;
            continue;
        }

        if trimmed.starts_with("Warning!!")
            || trimmed.starts_with("WARNING:")
            || trimmed.starts_with("Cyclic dependencies")
        {
            in_warning_block = true;
            b.problem(trimmed, line_no);
            continue;
        }
        if in_warning_block {
            if trimmed.len() >= 10 && trimmed.bytes().all(|ch| ch == b'-') {
                in_warning_block = false;
                continue;
            }
            if trimmed.starts_with("* ") || trimmed.starts_with("- ") {
                b.problem(trimmed, line_no);
                continue;
            }
        }
        in_warning_block = false;

        // Child lines (`├── `, `└── `, `  - `).
        if let Some((col, rest)) = split_tree_prefix(line, true) {
            if b.stack.is_empty() {
                b.unparsed += 1;
                continue;
            }
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            let (clean_rest, _) = strip_trailing_problem_annotations(rest_trimmed);
            if let Some((mut node, missing_problem)) = parse_pip_child(clean_rest, reverse, line_no)
            {
                if let Some(msg) = missing_problem {
                    b.problem(msg, line_no);
                } else if let Some(tag) = inline_prob {
                    b.problem(rest_trimmed, line_no);
                    node.status_tag = Some(tag.to_owned());
                }
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        // Top-level package line: `pkg==version`.
        if !line.starts_with(' ')
            && let Some((name, ver)) = parse_pip_eq(trimmed)
        {
            b.clear_stack();
            b.push(-1, TreeNode::new(name, ver, line_no));
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty()
        || (b.connector_lines == 0 && b.roots.len() < 3)
        || b.unparsed > (b.tree_lines / 15).max(2)
    {
        return None;
    }

    let label = if reverse {
        "pipdeptree -r"
    } else {
        "pipdeptree"
    };
    Some(b.into_tree(label, DisplayStyle::Pip, false, !reverse, None, 0))
}

fn parse_pip_eq(s: &str) -> Option<(&str, &str)> {
    let (name, ver) = s.split_once("==")?;
    if !is_valid_pip_name(name) || ver.is_empty() || ver.contains(' ') {
        return None;
    }
    Some((name, ver))
}

fn parse_pip_child(s: &str, reverse: bool, line: usize) -> Option<(TreeNode, Option<String>)> {
    if reverse {
        // `pydantic==2.9.2 [requires: typing-extensions>=4.6.1]`
        let head = s.split(" [requires:").next().unwrap_or(s).trim();
        let (name, ver) = parse_pip_eq(head)?;
        return Some((TreeNode::new(name, ver, line), None));
    }

    // Forward: `certifi [required: >=2017.4.17, installed: 2024.8.30]`
    if let Some((pkg_part, bracket)) = s.split_once(" [") {
        let name = pkg_part.trim();
        if !is_valid_pip_name(name) {
            return None;
        }
        let inner = bracket.strip_suffix(']')?;
        let installed = inner
            .split("installed:")
            .nth(1)?
            .trim()
            .trim_end_matches(']');
        let (version, missing_problem) =
            if installed == "?" || installed.eq_ignore_ascii_case("missing") {
                (String::new(), Some(format!("missing: {s}")))
            } else {
                (installed.to_owned(), None)
            };
        return Some((
            TreeNode {
                status_tag: missing_problem.as_ref().map(|_| "missing".to_owned()),
                ..TreeNode::new(name, version, line)
            },
            missing_problem,
        ));
    }

    // Fallback: `pkg==ver` child (e.g. `pipdeptree --warn silence` or custom flags).
    let (name, ver) = parse_pip_eq(s)?;
    Some((TreeNode::new(name, ver, line), None))
}

fn is_valid_pip_name(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

// ---------------------------------------------------------------------------
// Parser 3b: uv tree / uv pip tree
// ---------------------------------------------------------------------------

fn parse_uv_tree(stdout: &str, pip: bool, inverted: bool) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            b.clear_stack();
            continue;
        }

        if trimmed.starts_with("(*) ") {
            if trimmed.to_ascii_lowercase().contains("cycle") {
                b.problem(trimmed, line_no);
            }
            continue;
        }
        if trimmed.starts_with("Using Python ") || trimmed.starts_with("Resolved ") {
            continue;
        }

        if trimmed.starts_with("warning:")
            || trimmed.starts_with("Warning:")
            || trimmed.starts_with("WARNING:")
            || trimmed.starts_with("error:")
            || trimmed.starts_with("Error:")
            || trimmed.starts_with("ERROR:")
            || trimmed.starts_with("× ")
        {
            b.problem(trimmed, line_no);
            continue;
        }

        if let Some((col, rest)) = split_tree_prefix(line, false) {
            if b.stack.is_empty() {
                b.unparsed += 1;
                continue;
            }
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            if inline_prob.is_some() {
                b.problem(rest_trimmed, line_no);
            }
            let (clean_rest, _) = strip_trailing_problem_annotations(rest_trimmed);
            if let Some(mut node) = parse_uv_node(clean_rest, line_no) {
                if let Some(tag) = inline_prob {
                    node.status_tag = Some(tag.to_owned());
                }
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        if !line.starts_with(' ')
            && let Some(node) = parse_uv_node(trimmed, line_no)
        {
            b.clear_stack();
            b.push(-1, node);
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty()
        || (b.connector_lines == 0 && (!pip || b.roots.len() < 3))
        || b.unparsed > (b.tree_lines / 15).max(2)
    {
        return None;
    }

    let label = match (pip, inverted) {
        (false, false) => "uv tree",
        (false, true) => "uv tree --invert",
        (true, false) => "uv pip tree",
        (true, true) => "uv pip tree --invert",
    };
    Some(b.into_tree(label, DisplayStyle::Uv, false, pip && !inverted, None, 0))
}

fn parse_uv_node(raw: &str, line: usize) -> Option<TreeNode> {
    if raw.contains('\t') {
        return None;
    }
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut deduped = false;
    let mut section: Option<String> = None;
    let mut workspace_path: Option<String> = None;

    loop {
        if let Some(before) = s.strip_suffix(" (*)") {
            deduped = true;
            s = before.trim_end();
        } else if s.ends_with(']')
            && let Some(open) = s.rfind(" [")
            && (s[open + 2..].starts_with("required:") || s[open + 2..].starts_with("requires:"))
        {
            s = s[..open].trim_end();
        } else if s.ends_with(')')
            && let Some(open) = s.rfind(" (")
        {
            let inner = &s[open + 2..s.len() - 1];
            if let Some(group) = inner.strip_prefix("group:") {
                let tag = group.trim().to_owned();
                section = Some(match section {
                    Some(existing) => format!("{tag}, {existing}"),
                    None => tag,
                });
                s = s[..open].trim_end();
            } else if let Some(extra) = inner.strip_prefix("extra:") {
                let tag = format!("extra:{}", extra.trim());
                section = Some(match section {
                    Some(existing) => format!("{tag}, {existing}"),
                    None => tag,
                });
                s = s[..open].trim_end();
            } else if inner == "editable"
                || inner.starts_with("file://")
                || inner.contains('/')
                || inner.contains('\\')
            {
                workspace_path = Some(inner.to_owned());
                s = s[..open].trim_end();
            } else if is_uv_env_marker(inner) {
                s = s[..open].trim_end();
            } else {
                break;
            }
        } else {
            break;
        }
    }

    let mut parts = s.split_whitespace();
    let name = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some() || !is_valid_uv_name(name) || !is_uv_version(version) {
        return None;
    }
    Some(TreeNode {
        section,
        deduped,
        workspace_path,
        ..TreeNode::new(name, version, line)
    })
}

/// Whether `inner` is a PEP 508 environment marker printed by `uv tree`
/// (e.g. `sys_platform != 'win32'`, `python_full_version < '3.11'`).
fn is_uv_env_marker(inner: &str) -> bool {
    let has_op = inner.contains("==")
        || inner.contains("!=")
        || inner.contains("<=")
        || inner.contains(">=")
        || inner.contains('<')
        || inner.contains('>')
        || inner.contains(" in ")
        || inner.contains(" not in ");
    if !has_op {
        return false;
    }
    const MARKER_VARS: &[&str] = &[
        "sys_platform",
        "platform_machine",
        "platform_system",
        "platform_release",
        "platform_version",
        "platform_python_implementation",
        "python_version",
        "python_full_version",
        "os_name",
        "implementation_name",
        "implementation_version",
        "extra",
    ];
    MARKER_VARS.iter().any(|v| inner.contains(v))
}

fn is_valid_uv_name(s: &str) -> bool {
    if let Some((base, rest)) = s.split_once('[') {
        let Some(extras) = rest.strip_suffix(']') else {
            return false;
        };
        is_valid_pip_name(base)
            && !extras.is_empty()
            && extras.split(',').all(|e| is_valid_pip_name(e.trim()))
    } else {
        is_valid_pip_name(s)
    }
}

fn is_uv_version(s: &str) -> bool {
    let Some(rest) = s.strip_prefix('v') else {
        return false;
    };
    rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_' | b'!'))
}

// ---------------------------------------------------------------------------
// Parser 4: mvn dependency:tree
// ---------------------------------------------------------------------------

fn parse_mvn_tree(stdout: &str) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(err) = trimmed.strip_prefix("[ERROR]") {
            let msg = err.trim();
            if !msg.is_empty()
                && !msg.starts_with("-> [Help")
                && !msg.starts_with("For more information")
            {
                b.problem(trimmed, line_no);
            }
            continue;
        }
        if let Some(warn) = trimmed.strip_prefix("[WARNING]") {
            if !warn.trim().is_empty() {
                b.problem(trimmed, line_no);
            }
            continue;
        }

        let body = if let Some(rest) = line.strip_prefix("[INFO] ") {
            rest
        } else if trimmed == "[INFO]" {
            continue;
        } else {
            line
        };

        let body_trimmed = body.trim();
        if body_trimmed.is_empty() || is_mvn_boilerplate(body_trimmed) {
            if body_trimmed.starts_with("--- ") && body_trimmed.contains("dependency") {
                b.clear_stack();
            }
            continue;
        }
        if body_trimmed.starts_with("BUILD FAILURE") {
            b.problem(body_trimmed, line_no);
            continue;
        }

        // Connector line: `+- group:artifact:jar:1.0:compile` or `|  \- ...`.
        if let Some((col, rest)) = split_tree_prefix(body, false) {
            if b.stack.is_empty() {
                b.unparsed += 1;
                continue;
            }
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            let (clean_rest, _) = strip_trailing_problem_annotations(rest_trimmed);
            if let Some((mut node, conflict_warn)) = parse_mvn_node(clean_rest, line_no) {
                if let Some(warn) = conflict_warn {
                    b.problem(warn, line_no);
                } else if let Some(tag) = inline_prob {
                    b.problem(rest_trimmed, line_no);
                    node.status_tag = Some(tag.to_owned());
                }
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        // Root coordinate line: `group:artifact:jar:1.0.0-SNAPSHOT`.
        if !body.starts_with(' ')
            && let Some((node, _)) = parse_mvn_node(body_trimmed, line_no)
        {
            b.clear_stack();
            b.push(-1, node);
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty() || b.connector_lines == 0 || b.unparsed > (b.tree_lines / 10).max(5) {
        return None;
    }

    Some(b.into_tree(
        "mvn dependency:tree",
        DisplayStyle::Maven,
        false,
        false,
        None,
        0,
    ))
}

fn is_mvn_boilerplate(s: &str) -> bool {
    s.starts_with("Scanning for projects")
        || s.starts_with("Building ")
        || s.starts_with("from ")
        || s.starts_with("BUILD SUCCESS")
        || s.starts_with("Total time:")
        || s.starts_with("Finished at:")
        || s.starts_with("Final Memory:")
        || s.starts_with("Reactor ")
        || s.starts_with("Downloading ")
        || s.starts_with("Downloaded ")
        || s.starts_with("--- ")
        || (s.starts_with("---") && s.ends_with("---"))
}

fn parse_mvn_node(raw: &str, line: usize) -> Option<(TreeNode, Option<String>)> {
    let mut s = raw.trim();
    let mut deduped = false;
    let mut conflict_warn: Option<String> = None;

    // Verbose mode wraps omitted nodes in `(...)`.
    if let Some(inner) = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
        if let Some((coord, note)) = inner.split_once(" - ") {
            if note.contains("omitted for duplicate") {
                deduped = true;
            } else if note.contains("omitted for conflict") || note.contains("omitted for cycle") {
                conflict_warn = Some(inner.to_owned());
                deduped = true;
            }
            s = coord.trim();
        } else {
            s = inner.trim();
        }
    } else if let Some((coord, note)) = s.split_once(" - ") {
        if note.contains("omitted for duplicate") {
            deduped = true;
        } else if note.contains("omitted for conflict") || note.contains("omitted for cycle") {
            conflict_warn = Some(s.to_owned());
        }
        s = coord.trim();
    }

    let s = s.strip_suffix(" (optional)").unwrap_or(s).trim();
    if s.contains(' ') || s.contains('\t') {
        return None;
    }

    let mut parts = s.split(':');
    let group = parts.next()?;
    let artifact = parts.next()?;
    let _pkg = parts.next()?;
    let fourth = parts.next()?;
    let (version, scope) = match (parts.next(), parts.next(), parts.next()) {
        (None, None, None) => (fourth, None),
        (Some(sc), None, None) => (fourth, Some(sc)),
        (Some(v), Some(sc), None) => (v, Some(sc)),
        _ => return None,
    };
    if group.is_empty() || artifact.is_empty() || version.is_empty() {
        return None;
    }
    let section = match scope {
        None | Some("compile") => None,
        Some(other) => Some(other.to_owned()),
    };

    Some((
        TreeNode {
            section,
            deduped,
            ..TreeNode::new(format!("{group}:{artifact}"), version, line)
        },
        conflict_warn,
    ))
}

// ---------------------------------------------------------------------------
// Parser 5: gradle dependencies
// ---------------------------------------------------------------------------

fn parse_gradle_tree(stdout: &str) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();
    let mut project_title: Option<String> = None;
    let mut empty_configs = 0usize;
    let mut pending_config: Option<(String, usize)> = None;

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "No dependencies" {
            if pending_config.take().is_some() {
                empty_configs += 1;
            }
            b.clear_stack();
            continue;
        }

        if is_gradle_boilerplate(trimmed) {
            continue;
        }
        if trimmed.starts_with("Project '") || trimmed.starts_with("Root project '") {
            project_title = Some(trimmed.to_owned());
            continue;
        }
        if is_gradle_standalone_problem(trimmed) {
            b.problem(trimmed, line_no);
            continue;
        }

        // Connector line (`+--- `, `\--- `, `|    \--- `).
        if let Some((col, rest)) = split_tree_prefix(line, false) {
            // Materialize pending configuration header on its first real dependency.
            if let Some((cfg_name, cfg_line)) = pending_config.take() {
                b.push(-1, TreeNode::new(cfg_name, "", cfg_line));
            }
            if b.stack.is_empty() {
                // Allow a bare Gradle tree snippet without a configuration header.
                b.push(-1, TreeNode::new("dependencies", "", line_no));
            }
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            let (clean_rest, _) = strip_trailing_problem_annotations(rest_trimmed);
            if let Some((mut node, prob)) = parse_gradle_node(clean_rest, line_no) {
                if let Some(msg) = prob {
                    b.problem(msg, line_no);
                } else if let Some(tag) = inline_prob {
                    b.problem(rest_trimmed, line_no);
                    node.status_tag = Some(tag.to_owned());
                }
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        // Configuration header (`compileClasspath - Compile classpath ...`).
        if !line.starts_with(' ')
            && let Some(cfg_name) = parse_gradle_config_header(trimmed)
        {
            if pending_config.take().is_some() {
                empty_configs += 1;
            }
            b.clear_stack();
            pending_config = Some((cfg_name.to_owned(), line_no));
            continue;
        }

        b.unparsed += 1;
    }
    if pending_config.take().is_some() {
        empty_configs += 1;
    }

    if b.roots.is_empty() || b.connector_lines == 0 || b.unparsed > (b.tree_lines / 10).max(5) {
        return None;
    }

    Some(b.into_tree(
        "gradle dependencies",
        DisplayStyle::Gradle,
        true,
        false,
        project_title,
        empty_configs,
    ))
}

fn is_gradle_boilerplate(s: &str) -> bool {
    s.starts_with("> Task ")
        || s.starts_with("(*) - ")
        || s.starts_with("(c) - ")
        || s.starts_with("(n) - ")
        || s.starts_with("A web-based, searchable dependency report")
        || s.starts_with("BUILD SUCCESSFUL")
        || s.starts_with("Deprecated Gradle features")
        || s.starts_with("You can use '--warning-mode")
        || s.starts_with("See https://docs.gradle.org")
        || (s.len() >= 10 && s.bytes().all(|b| b == b'-'))
        || (s.contains("actionable task") && s.as_bytes()[0].is_ascii_digit())
}

fn is_gradle_standalone_problem(s: &str) -> bool {
    s.starts_with("FAILURE:")
        || s.starts_with("BUILD FAILED")
        || s.starts_with("> Could not resolve")
        || s.starts_with("> Could not find")
        || s.starts_with("* What went wrong:")
}

fn parse_gradle_config_header(trimmed: &str) -> Option<&str> {
    let head = trimmed.split(" - ").next().unwrap_or(trimmed).trim();
    let head = head.strip_suffix(" (n)").unwrap_or(head).trim();
    if head.is_empty() || head.contains(' ') || head.contains(':') {
        return None;
    }
    if head.as_bytes()[0].is_ascii_alphabetic()
        && head
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(head)
    } else {
        None
    }
}

fn parse_gradle_node(raw: &str, line: usize) -> Option<(TreeNode, Option<String>)> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut deduped = false;
    let mut constraint = false;
    let mut problem: Option<String> = None;

    loop {
        if let Some(before) = s.strip_suffix(" (*)") {
            deduped = true;
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" (c)") {
            constraint = true;
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" (n)") {
            problem = Some(raw.to_owned());
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" FAILED") {
            problem = Some(raw.to_owned());
            s = before.trim_end();
        } else {
            break;
        }
    }

    // Local subproject: `project :common`.
    if s.starts_with("project :") {
        return Some((
            TreeNode {
                deduped,
                constraint,
                status_tag: problem.as_ref().map(|_| "failed".to_owned()),
                ..TreeNode::new(s, "", line)
            },
            problem,
        ));
    }

    // Split version resolution `group:artifact:1.0 -> 2.0` or `group:artifact -> 2.0`.
    let (lhs, resolved_arrow) = if let Some((l, r)) = s.split_once(" -> ") {
        (l.trim(), Some(r.trim()))
    } else {
        (s, None)
    };

    let mut parts = lhs.split(':');
    let group = parts.next()?.trim();
    let artifact = parts.next()?.trim();
    if group.is_empty() || artifact.is_empty() {
        return None;
    }
    let third = parts.next();

    let (version, requested_version) = match (third, resolved_arrow) {
        (Some(req), Some(res)) => {
            let req_clean = req.trim();
            let req_opt = (!req_clean.is_empty() && req_clean != res).then(|| req_clean.to_owned());
            (res.to_owned(), req_opt)
        }
        (None, Some(res)) => (res.to_owned(), None),
        (Some(ver), None) => (ver.trim().to_owned(), None),
        (None, None) => (String::new(), None),
    };

    Some((
        TreeNode {
            requested_version,
            deduped,
            constraint,
            status_tag: problem.as_ref().map(|_| "failed".to_owned()),
            ..TreeNode::new(format!("{group}:{artifact}"), version, line)
        },
        problem,
    ))
}

// ---------------------------------------------------------------------------
// Parser 6: dart pub deps / flutter pub deps
// ---------------------------------------------------------------------------

fn parse_pub_deps(stdout: &str, is_flutter: bool) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();
    let mut sdk_headers: Vec<String> = Vec::new();
    let mut seen_versions: HashMap<String, String> = HashMap::new();
    let mut seen_expanded: HashMap<String, HashSet<String>> = HashMap::new();
    let mut pub_section: Option<Option<&'static str>> = None;
    let mut in_warning_block = false;
    let mut saw_flutter_sdk = false;

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_warning_block = false;
            continue;
        }

        // SDK banners: `Dart SDK 3.5.4`, `Flutter SDK 3.24.5`.
        if is_pub_sdk_header(trimmed) {
            in_warning_block = false;
            if trimmed.starts_with("Flutter SDK ") {
                saw_flutter_sdk = true;
            }
            if !sdk_headers.iter().any(|h| h == trimmed) {
                sdk_headers.push(trimmed.to_owned());
            }
            continue;
        }

        // Standalone version conflict / override warnings (preserved verbatim).
        if is_pub_standalone_problem(trimmed) {
            in_warning_block = trimmed.starts_with("Warning:")
                || trimmed.starts_with("WARNING:")
                || trimmed.starts_with("Error:")
                || trimmed.starts_with("ERROR:")
                || trimmed.starts_with("Overridden dependencies:")
                || trimmed.starts_with("Because ")
                || trimmed.starts_with("So, because ");
            b.problem(trimmed, line_no);
            continue;
        }
        if in_warning_block
            && (line.starts_with(' ')
                || trimmed.starts_with("! ")
                || trimmed.starts_with("- ")
                || trimmed.starts_with("* "))
            && split_tree_prefix(line, false).is_none()
        {
            b.problem(trimmed, line_no);
            continue;
        }
        in_warning_block = false;

        // Optional pub section headers (`dependencies:`, `dev dependencies:`, `dependency overrides:`).
        if !line.starts_with(' ')
            && let Some(sec) = parse_pub_section(trimmed)
        {
            pub_section = Some(sec);
            continue;
        }

        // Tree connector line (`├── `, `└── `, `|-- `, `'-- `, `+-- `, `\-- `).
        if let Some((col, rest)) = split_tree_prefix(line, false) {
            if b.stack.is_empty() {
                b.unparsed += 1;
                continue;
            }
            if let Some((mut node, inline_prob)) =
                parse_pub_node(rest.trim(), &seen_versions, line_no)
            {
                if let Some(msg) = inline_prob {
                    b.problem(msg, line_no);
                }
                if col == 0
                    && node.section.is_none()
                    && let Some(sec) = pub_section
                {
                    node.section = sec.map(str::to_owned);
                }
                if !node.version.is_empty() {
                    if !seen_versions.contains_key(node.name.as_str()) {
                        seen_versions.insert(node.name.clone(), node.version.clone());
                    }
                    // Deduplicate repeated leaf transitive nodes (depth >= 2).
                    // If expanded children follow under this node, its `deduped` flag is cleared below
                    // so children are never attached underneath a `(...)`-marked parent.
                    let key_exists = seen_expanded
                        .get(node.name.as_str())
                        .is_some_and(|vers| vers.contains(node.version.as_str()));
                    if col > 0 && !node.deduped && key_exists {
                        node.deduped = true;
                    } else if !key_exists {
                        seen_expanded
                            .entry(node.name.clone())
                            .or_default()
                            .insert(node.version.clone());
                    }
                }
                if let Some(&(_, parent_idx)) =
                    b.stack.iter().rev().find(|&&(c, _)| c < col as isize)
                    && b.nodes[parent_idx].deduped
                {
                    b.nodes[parent_idx].deduped = false;
                }
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        // Root package line at column 0: `my_app 1.2.0+1`.
        if !line.starts_with(' ')
            && let Some((node, inline_prob)) = parse_pub_node(trimmed, &seen_versions, line_no)
            && !node.version.is_empty()
            && !node.deduped
        {
            if let Some(msg) = inline_prob {
                b.problem(msg, line_no);
            }
            b.clear_stack();
            pub_section = None;
            b.push(-1, node);
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty()
        || b.connector_lines == 0
        || (sdk_headers.is_empty() && b.connector_lines < 2)
        || b.unparsed > (b.tree_lines / 15).max(2)
    {
        return None;
    }

    let tool_label = if is_flutter || saw_flutter_sdk {
        "flutter pub deps"
    } else {
        "dart pub deps"
    };
    let project_title = (!sdk_headers.is_empty()).then(|| sdk_headers.join(", "));
    Some(b.into_tree(
        tool_label,
        DisplayStyle::Pub,
        false,
        false,
        project_title,
        0,
    ))
}

fn is_pub_sdk_header(trimmed: &str) -> bool {
    let rest = trimmed
        .strip_prefix("Dart SDK ")
        .or_else(|| trimmed.strip_prefix("Flutter SDK "));
    rest.is_some_and(|v| v.as_bytes().first().is_some_and(u8::is_ascii_digit))
}

fn is_pub_standalone_problem(trimmed: &str) -> bool {
    trimmed.starts_with("Warning:")
        || trimmed.starts_with("WARNING:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("ERROR:")
        || trimmed.starts_with("Because ")
        || trimmed.starts_with("So, because ")
        || trimmed.starts_with("! ")
        || trimmed.starts_with("Overridden dependencies:")
        || trimmed.contains("version solving failed")
        || (trimmed.starts_with("Note:")
            && (trimmed.contains("override")
                || trimmed.contains("pinned")
                || trimmed.contains("conflict")
                || trimmed.contains("discontinued")
                || trimmed.contains("retracted")))
}

fn parse_pub_section(trimmed: &str) -> Option<Option<&'static str>> {
    match trimmed {
        "dependencies:" => Some(None),
        "dev dependencies:" | "dev_dependencies:" => Some(Some("dev")),
        "dependency overrides:" | "dependency_overrides:" => Some(Some("override")),
        "transitive dependencies:" => Some(Some("transitive")),
        "transitive dev dependencies:" => Some(Some("dev")),
        _ => None,
    }
}

fn parse_pub_node(
    raw: &str,
    seen_versions: &HashMap<String, String>,
    line: usize,
) -> Option<(TreeNode, Option<String>)> {
    let mut s = raw.trim();
    if s.is_empty() || s.contains('\t') {
        return None;
    }

    let mut deduped = false;
    let mut section: Option<String> = None;
    let mut status_tag: Option<String> = None;
    let mut problem: Option<String> = None;

    // Leading `! ` marker denotes overridden / pinned / conflicting dependency in pub output.
    if let Some(after_bang) = s.strip_prefix("! ") {
        problem = Some(raw.trim().to_owned());
        status_tag = Some("overridden".to_owned());
        s = after_bang.trim_start();
    }

    // Peel trailing parenthetical or bracket annotations from right to left.
    loop {
        if let Some(before) = s.strip_suffix(" (*)") {
            deduped = true;
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" [dev]") {
            section = Some("dev".to_owned());
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" (dev)") {
            section = Some("dev".to_owned());
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" [override]") {
            problem = Some(raw.trim().to_owned());
            status_tag = Some("overridden".to_owned());
            s = before.trim_end();
        } else if s.ends_with(')')
            && let Some(open) = s.rfind(" (")
        {
            let inner = &s[open + 2..s.len() - 1];
            let lower = inner.to_ascii_lowercase();
            if lower.contains("overrid") {
                problem = Some(raw.trim().to_owned());
                status_tag = Some("overridden".to_owned());
                s = s[..open].trim_end();
            } else if lower.contains("conflict") || lower.contains("incompat") {
                problem = Some(raw.trim().to_owned());
                status_tag = Some("conflict".to_owned());
                s = s[..open].trim_end();
            } else if lower.contains("discontinued") {
                problem = Some(raw.trim().to_owned());
                status_tag = Some("discontinued".to_owned());
                s = s[..open].trim_end();
            } else if lower.contains("retracted") {
                problem = Some(raw.trim().to_owned());
                status_tag = Some("retracted".to_owned());
                s = s[..open].trim_end();
            } else if lower.contains("deprecated") {
                problem = Some(raw.trim().to_owned());
                status_tag = Some("deprecated".to_owned());
                s = s[..open].trim_end();
            } else if detect_inline_problem_annotation(&s[open + 1..]).is_some() {
                problem = Some(raw.trim().to_owned());
                status_tag = detect_inline_problem_annotation(&s[open + 1..]).map(str::to_owned);
                s = s[..open].trim_end();
            } else if lower.contains("available")
                || lower.starts_with("from ")
                || inner.contains('/')
                || inner.contains('\\')
            {
                s = s[..open].trim_end();
            } else {
                break;
            }
        } else if s.ends_with(']')
            && let Some(open) = s.rfind(" [")
            && let Some(tag) = detect_inline_problem_annotation(&s[open + 1..])
        {
            problem = Some(raw.trim().to_owned());
            status_tag = Some(tag.to_owned());
            s = s[..open].trim_end();
        } else {
            break;
        }
    }

    // Pub's native ellipsis dedup form: `collection...` or `collection ...`.
    if let Some(before_dots) = s.strip_suffix("...") {
        let name = before_dots.trim_end();
        if !is_valid_pub_name(name) {
            return None;
        }
        let version = seen_versions.get(name).cloned().unwrap_or_default();
        return Some((
            TreeNode {
                section,
                deduped: true,
                status_tag,
                ..TreeNode::new(name, version, line)
            },
            problem,
        ));
    }

    // Optional version arrow `<name> <req> -> <resolved>`.
    let (lhs, resolved_arrow) = if let Some((l, r)) = s.split_once(" -> ") {
        (l.trim(), Some(r.trim()))
    } else {
        (s, None)
    };

    let mut parts = lhs.split_whitespace();
    let name = parts.next()?;
    if !is_valid_pub_name(name) {
        return None;
    }
    let ver_tok = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !is_pub_version(ver_tok) {
        return None;
    }

    let (version, requested_version) = match resolved_arrow {
        Some(res) if is_pub_version(res) => {
            let req = (ver_tok != res).then(|| ver_tok.to_owned());
            (res.to_owned(), req)
        }
        Some(_) => return None,
        None => (ver_tok.to_owned(), None),
    };

    Some((
        TreeNode {
            requested_version,
            section,
            deduped,
            status_tag,
            ..TreeNode::new(name, version, line)
        },
        problem,
    ))
}

fn is_valid_pub_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_pub_version(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

// ---------------------------------------------------------------------------
// Parser 7: go mod graph
// ---------------------------------------------------------------------------

fn parse_go_mod_graph(stdout: &str) -> Option<ParsedGoGraph> {
    let mut edges: Vec<GoEdge> = Vec::new();
    let mut problems: Vec<ProblemLine> = Vec::new();
    let mut root_set: BTreeSet<String> = BTreeSet::new();
    let mut roots: Vec<String> = Vec::new();
    let mut versioned_tokens = 0usize;

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("go: ")
            || trimmed.starts_with("warning:")
            || trimmed.starts_with("Warning:")
            || trimmed.starts_with("error:")
            || trimmed.starts_with("Error:")
        {
            problems.push(ProblemLine {
                text: trimmed.to_owned(),
                line: line_no,
            });
            continue;
        }

        let mut parts = trimmed.split_whitespace();
        let parent = parts.next()?;
        let child = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let (p_name, p_ver) = parse_go_module_token(parent, true)?;
        let (c_name, c_ver) = parse_go_module_token(child, false)?;
        // A single-word local root module (`module myapp`) is valid only when its child
        // carries an explicit `@version` (preventing plain two-word prose from matching).
        if p_ver.is_none()
            && !p_name.contains('/')
            && !p_name.contains('.')
            && !matches!(p_name, "go" | "toolchain")
            && c_ver.is_none()
        {
            return None;
        }
        if p_ver.is_some() {
            versioned_tokens += 1;
        }
        if c_ver.is_some() {
            versioned_tokens += 1;
        }
        if p_ver.is_none() && root_set.insert(p_name.to_owned()) {
            roots.push(p_name.to_owned());
        }
        edges.push(GoEdge {
            parent_name: p_name.to_owned(),
            parent_ver: p_ver.map(str::to_owned),
            child_name: c_name.to_owned(),
            child_ver: c_ver.map(str::to_owned),
            line: line_no,
        });
    }

    if edges.len() < 2 || versioned_tokens == 0 {
        return None;
    }

    Some(ParsedGoGraph {
        roots,
        edges,
        problems,
    })
}

fn parse_go_module_token(tok: &str, allow_bare_root: bool) -> Option<(&str, Option<&str>)> {
    if tok.is_empty()
        || tok
            .bytes()
            .any(|b| matches!(b, b'{' | b'}' | b'[' | b']' | b'"' | b',' | b';' | b'='))
    {
        return None;
    }
    let (path, ver) = match tok.split_once('@') {
        Some((p, v)) => {
            if p.is_empty() || v.is_empty() {
                return None;
            }
            (p, Some(v))
        }
        None => (tok, None),
    };
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b'~' | b'+'))
    {
        return None;
    }
    // At least look like a Go module path, `go`/`toolchain` pseudo-module, or a
    // valid identifier local root module (`module myapp`) when `allow_bare_root` is set.
    if !path.contains('/')
        && !path.contains('.')
        && !matches!(path, "go" | "toolchain")
        && ver.is_none()
        && (!allow_bare_root || !path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
    {
        return None;
    }
    Some((path, ver))
}

// ---------------------------------------------------------------------------
// Parser 8: poetry show --tree
// ---------------------------------------------------------------------------

fn mark_repeated_leaf_and_unmark_parent(
    b: &mut TreeBuilder,
    seen_expanded: &mut HashMap<String, HashSet<String>>,
    col: usize,
    node: &mut TreeNode,
) {
    if !node.version.is_empty() {
        let key_exists = seen_expanded
            .get(node.name.as_str())
            .is_some_and(|vers| vers.contains(node.version.as_str()));
        if col > 0 && !node.deduped && key_exists {
            node.deduped = true;
        } else if !key_exists {
            seen_expanded
                .entry(node.name.clone())
                .or_default()
                .insert(node.version.clone());
        }
    }
    if let Some(&(_, parent_idx)) = b.stack.iter().rev().find(|&&(c, _)| c < col as isize)
        && b.nodes[parent_idx].deduped
    {
        b.nodes[parent_idx].deduped = false;
    }
}

fn parse_poetry_tree(stdout: &str) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();
    let mut seen_expanded: HashMap<String, HashSet<String>> = HashMap::new();

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            b.clear_stack();
            continue;
        }

        if is_poetry_standalone_problem(trimmed) {
            b.problem(trimmed, line_no);
            continue;
        }

        if let Some((col, rest)) = split_tree_prefix(line, false) {
            if b.stack.is_empty() {
                b.unparsed += 1;
                continue;
            }
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            let is_circular = rest_trimmed.ends_with(" (circular dependency aborted here)");
            let (clean_rest, _) = if is_circular {
                (rest_trimmed, None)
            } else {
                strip_trailing_problem_annotations(rest_trimmed)
            };
            if let Some(mut node) = parse_poetry_child(clean_rest, line_no) {
                if is_circular || inline_prob.is_some() {
                    b.problem(rest_trimmed, line_no);
                    if node.status_tag.is_none()
                        && let Some(tag) = inline_prob
                    {
                        node.status_tag = Some(tag.to_owned());
                    }
                }
                mark_repeated_leaf_and_unmark_parent(&mut b, &mut seen_expanded, col, &mut node);
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        // Top-level package line at column 0: `<name> <version> [<description>]`.
        if !line.starts_with(' ')
            && let Some(node) = parse_poetry_root(trimmed, line_no)
        {
            b.clear_stack();
            b.push(-1, node);
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty() || b.connector_lines == 0 || b.unparsed > (b.tree_lines / 15).max(2) {
        return None;
    }

    let package_forest = b.roots.len() > 1;
    Some(b.into_tree(
        "poetry show --tree",
        DisplayStyle::Poetry,
        false,
        package_forest,
        None,
        0,
    ))
}

fn is_poetry_standalone_problem(trimmed: &str) -> bool {
    trimmed.starts_with("Warning:")
        || trimmed.starts_with("WARNING:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("ERROR:")
        || trimmed.starts_with("Because ")
        || trimmed.starts_with("SolverProblemError")
        || trimmed.starts_with("Could not ")
}

fn parse_poetry_root(trimmed: &str, line: usize) -> Option<TreeNode> {
    if trimmed.contains('\t') {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let name = parts.next()?;
    let ver = parts.next()?;
    if !is_valid_uv_name(name) || !is_poetry_root_version(ver) {
        return None;
    }
    Some(TreeNode::new(name, ver, line))
}

fn is_poetry_root_version(ver: &str) -> bool {
    let s = ver
        .strip_prefix('v')
        .or_else(|| ver.strip_prefix('V'))
        .unwrap_or(ver);
    s.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_' | b'!'))
}

fn parse_poetry_child(raw: &str, line: usize) -> Option<TreeNode> {
    if raw.is_empty() || raw.contains('\t') {
        return None;
    }
    let mut s = raw.trim();
    let mut deduped = false;
    let mut status_tag: Option<String> = None;

    if let Some(before) = s.strip_suffix(" (circular dependency aborted here)") {
        deduped = true;
        status_tag = Some("circular".to_owned());
        s = before.trim_end();
    } else if let Some(before) = s.strip_suffix(" (*)") {
        deduped = true;
        s = before.trim_end();
    }

    let (name, rest) = match s.split_once(char::is_whitespace) {
        Some((n, r)) => (n, r.trim()),
        None => (s, ""),
    };
    if !is_valid_uv_name(name) {
        return None;
    }
    if rest.is_empty() {
        if status_tag.is_some() {
            return Some(TreeNode {
                deduped,
                status_tag,
                ..TreeNode::new(name, "", line)
            });
        }
        return None;
    }
    if !is_poetry_spec(rest) {
        return None;
    }
    Some(TreeNode {
        deduped,
        status_tag,
        ..TreeNode::new(name, rest, line)
    })
}

fn is_poetry_spec(spec: &str) -> bool {
    if spec.is_empty() {
        return false;
    }
    if spec == "*"
        || spec.starts_with("git+")
        || spec.starts_with("http://")
        || spec.starts_with("https://")
        || spec.starts_with("file://")
    {
        return true;
    }
    let mut saw_clause = false;
    for clause in spec.split([',', ' ']).filter(|c| !c.is_empty()) {
        if matches!(clause, "||" | "|" | "or" | "and" | "-") {
            continue;
        }
        let first = clause.as_bytes()[0];
        let valid_start = first.is_ascii_digit()
            || matches!(first, b'=' | b'!' | b'<' | b'>' | b'^' | b'~' | b'*')
            || ((first == b'v' || first == b'V')
                && clause.as_bytes().get(1).is_some_and(u8::is_ascii_digit));
        if !valid_start {
            return false;
        }
        if !clause.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'.' | b'-' | b'+' | b'_' | b'!' | b'=' | b'<' | b'>' | b'^' | b'~' | b'*'
                )
        }) {
            return false;
        }
        saw_clause = true;
    }
    saw_clause
}

// ---------------------------------------------------------------------------
// Parser 9: composer show --tree
// ---------------------------------------------------------------------------

fn parse_composer_tree(stdout: &str) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();
    let mut seen_expanded: HashMap<String, HashSet<String>> = HashMap::new();

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            b.clear_stack();
            continue;
        }

        if is_composer_standalone_problem(trimmed) {
            b.problem(trimmed, line_no);
            continue;
        }

        if let Some((col, rest)) = split_tree_prefix(line, false) {
            if b.stack.is_empty() {
                b.unparsed += 1;
                continue;
            }
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            let is_circular = rest_trimmed.ends_with(" (circular dependency aborted here)");
            let (clean_rest, _) = if is_circular {
                (rest_trimmed, None)
            } else {
                strip_trailing_problem_annotations(rest_trimmed)
            };
            if let Some(mut node) = parse_composer_child(clean_rest, line_no) {
                if is_circular || inline_prob.is_some() {
                    b.problem(rest_trimmed, line_no);
                    if node.status_tag.is_none()
                        && let Some(tag) = inline_prob
                    {
                        node.status_tag = Some(tag.to_owned());
                    }
                }
                mark_repeated_leaf_and_unmark_parent(&mut b, &mut seen_expanded, col, &mut node);
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        if !line.starts_with(' ')
            && let Some(node) = parse_composer_root(trimmed, line_no)
        {
            b.clear_stack();
            b.push(-1, node);
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty() || b.connector_lines == 0 || b.unparsed > (b.tree_lines / 15).max(2) {
        return None;
    }

    let package_forest = b.roots.len() > 1;
    Some(b.into_tree(
        "composer show --tree",
        DisplayStyle::Composer,
        false,
        package_forest,
        None,
        0,
    ))
}

fn is_composer_standalone_problem(trimmed: &str) -> bool {
    trimmed.starts_with("Warning:")
        || trimmed.starts_with("WARNING:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("ERROR:")
        || trimmed.starts_with("Deprecation Notice:")
        || (trimmed.starts_with("Package ") && trimmed.contains(" is abandoned"))
        || trimmed.starts_with("The lock file is not up to date")
        || trimmed.contains("security vulnerability advisor")
        || trimmed.contains("Security vulnerability advisor")
}

fn is_valid_composer_name(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if let Some((vendor, pkg)) = s.split_once('/') {
        return !vendor.is_empty()
            && !pkg.is_empty()
            && !pkg.contains('/')
            && vendor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && pkg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    }
    // Platform & Composer virtual packages (`php`, `ext-json`, `lib-pcre`, `composer-runtime-api`).
    matches!(
        s,
        "php" | "php-64bit" | "php-ipv6" | "php-zts" | "php-debug" | "hhvm"
    ) || s.starts_with("ext-")
        || s.starts_with("lib-")
        || s.starts_with("composer-")
}

fn is_composer_root_version(ver: &str) -> bool {
    if ver.is_empty() {
        return false;
    }
    if ver == "self.version" || ver.starts_with("dev-") {
        return true;
    }
    let s = ver
        .strip_prefix('v')
        .or_else(|| ver.strip_prefix('V'))
        .unwrap_or(ver);
    s.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
}

fn parse_composer_root(trimmed: &str, line: usize) -> Option<TreeNode> {
    if trimmed.contains('\t') {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let name = parts.next()?;
    let ver = parts.next()?;
    if !is_valid_composer_name(name) || !is_composer_root_version(ver) {
        return None;
    }
    Some(TreeNode::new(name, ver, line))
}

fn parse_composer_child(raw: &str, line: usize) -> Option<TreeNode> {
    if raw.is_empty() || raw.contains('\t') {
        return None;
    }
    let mut s = raw.trim();
    let mut deduped = false;
    let mut status_tag: Option<String> = None;

    if let Some(before) = s.strip_suffix(" (circular dependency aborted here)") {
        deduped = true;
        status_tag = Some("circular".to_owned());
        s = before.trim_end();
    } else if let Some(before) = s.strip_suffix(" (*)") {
        deduped = true;
        s = before.trim_end();
    }

    let (name, rest) = match s.split_once(char::is_whitespace) {
        Some((n, r)) => (n, r.trim()),
        None => (s, ""),
    };
    if !is_valid_composer_name(name) {
        return None;
    }
    if rest.is_empty() {
        if status_tag.is_some() {
            return Some(TreeNode {
                deduped,
                status_tag,
                ..TreeNode::new(name, "", line)
            });
        }
        return None;
    }
    if !is_composer_constraint(rest) {
        return None;
    }
    Some(TreeNode {
        deduped,
        status_tag,
        ..TreeNode::new(name, rest, line)
    })
}

fn is_composer_constraint(spec: &str) -> bool {
    if spec.is_empty() {
        return false;
    }
    let mut saw_clause = false;
    for tok in spec.split([',', ' ']).filter(|t| !t.is_empty()) {
        if matches!(tok, "||" | "|" | "-" | "as") {
            continue;
        }
        if tok == "*" || tok == "self.version" || tok.starts_with("dev-") {
            saw_clause = true;
            continue;
        }
        let first = tok.as_bytes()[0];
        let valid_start = first.is_ascii_digit()
            || matches!(first, b'^' | b'~' | b'>' | b'<' | b'=' | b'!' | b'*' | b'@')
            || ((first == b'v' || first == b'V')
                && tok.as_bytes().get(1).is_some_and(u8::is_ascii_digit));
        if !valid_start {
            return false;
        }
        if !tok.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'.' | b'-'
                        | b'+'
                        | b'_'
                        | b'^'
                        | b'~'
                        | b'>'
                        | b'<'
                        | b'='
                        | b'!'
                        | b'*'
                        | b'@'
                )
        }) {
            return false;
        }
        saw_clause = true;
    }
    saw_clause
}

// ---------------------------------------------------------------------------
// Parser 10: mix deps.tree
// ---------------------------------------------------------------------------

fn parse_mix_tree(stdout: &str) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();
    let mut seen_expanded: HashMap<String, HashSet<String>> = HashMap::new();
    let mut in_diverged_block = false;

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_diverged_block = false;
            continue;
        }

        // Umbrella sub-app banner (`==> my_app_web`).
        if trimmed.starts_with("==> ") {
            in_diverged_block = false;
            b.clear_stack();
            continue;
        }

        if is_mix_standalone_problem(trimmed) {
            in_diverged_block = trimmed.starts_with("Dependencies have diverged:");
            b.problem(trimmed, line_no);
            continue;
        }
        if in_diverged_block && line.starts_with(' ') && split_tree_prefix(line, false).is_none() {
            b.problem(trimmed, line_no);
            continue;
        }
        in_diverged_block = false;

        if let Some((col, rest)) = split_tree_prefix(line, false) {
            if b.stack.is_empty() {
                b.unparsed += 1;
                continue;
            }
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            let (clean_rest, _) = strip_trailing_problem_annotations(rest_trimmed);
            if let Some((mut node, override_prob)) = parse_mix_child(clean_rest, line_no) {
                if let Some(msg) = override_prob {
                    b.problem(msg, line_no);
                } else if let Some(tag) = inline_prob {
                    b.problem(rest_trimmed, line_no);
                    node.status_tag = Some(tag.to_owned());
                }
                mark_repeated_leaf_and_unmark_parent(&mut b, &mut seen_expanded, col, &mut node);
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        // Root OTP application line at column 0: `my_app`.
        if !line.starts_with(' ') && is_valid_mix_name(trimmed) {
            b.clear_stack();
            b.push(-1, TreeNode::new(trimmed, "", line_no));
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty() || b.connector_lines == 0 || b.unparsed > (b.tree_lines / 15).max(2) {
        return None;
    }

    Some(b.into_tree("mix deps.tree", DisplayStyle::Mix, false, false, None, 0))
}

fn is_mix_standalone_problem(trimmed: &str) -> bool {
    trimmed.starts_with("warning:")
        || trimmed.starts_with("Warning:")
        || trimmed.starts_with("error:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("** (")
        || trimmed.starts_with("Dependencies have diverged:")
        || trimmed.starts_with("* ") && trimmed.contains("override")
}

fn is_valid_mix_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn parse_mix_child(raw: &str, line: usize) -> Option<(TreeNode, Option<String>)> {
    if raw.is_empty() || raw.contains('\t') {
        return None;
    }
    let mut s = raw.trim();
    let mut status_tag: Option<String> = None;
    let mut problem: Option<String> = None;
    let mut section: Option<String> = None;
    let mut saw_source = false;

    // Peel trailing override markers (`* override`, `(override)`, `[override]`, `[override: true]`).
    loop {
        if let Some(before) = s
            .strip_suffix(" * override")
            .or_else(|| s.strip_suffix(" (override)"))
            .or_else(|| s.strip_suffix(" (overridden)"))
            .or_else(|| s.strip_suffix(" [override]"))
            .or_else(|| s.strip_suffix(" [override: true]"))
        {
            status_tag = Some("override".to_owned());
            problem = Some(raw.trim().to_owned());
            s = before.trim_end();
        } else if let Some(before) = s.strip_suffix(" (optional)") {
            if section.is_none() {
                section = Some("optional".to_owned());
            }
            s = before.trim_end();
        } else {
            break;
        }
    }

    // Peel trailing source tag in parentheses: `(Hex package)`, `(../local_app)`, `(https://...)`.
    if s.ends_with(')')
        && let Some(open) = s.rfind(" (")
    {
        let inner = s[open + 2..s.len() - 1].trim();
        if !inner.is_empty() {
            saw_source = true;
            if inner.eq_ignore_ascii_case("Hex package") {
                // Default Hex source; keep output compact.
            } else if inner.starts_with("http://")
                || inner.starts_with("https://")
                || inner.starts_with("git@")
                || inner.starts_with("git://")
            {
                section = Some("git".to_owned());
            } else {
                section = Some(inner.to_owned());
            }
            s = s[..open].trim_end();
        }
    }

    let (name, req) = match s.split_once(char::is_whitespace) {
        Some((n, r)) => (n, r.trim()),
        None => (s, ""),
    };
    if !is_valid_mix_name(name) {
        return None;
    }
    if !req.is_empty() && !is_mix_requirement(req) {
        return None;
    }
    if req.is_empty() && !saw_source {
        return None;
    }

    Some((
        TreeNode {
            section,
            status_tag,
            ..TreeNode::new(name, req, line)
        },
        problem,
    ))
}

fn is_mix_requirement(req: &str) -> bool {
    let mut saw_ver = false;
    for tok in req.split_whitespace() {
        if matches!(
            tok,
            "or" | "and" | "~>" | ">=" | "<=" | "==" | "!=" | ">" | "<"
        ) {
            continue;
        }
        let s = tok
            .trim_start_matches("~>")
            .trim_start_matches(">=")
            .trim_start_matches("<=")
            .trim_start_matches("==")
            .trim_start_matches("!=")
            .trim_start_matches(['>', '<']);
        if s.is_empty()
            || !s.as_bytes()[0].is_ascii_digit()
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
        {
            return false;
        }
        saw_ver = true;
    }
    saw_ver
}

// ---------------------------------------------------------------------------
// Parser 11: swift package show-dependencies
// ---------------------------------------------------------------------------

fn parse_swift_deps(stdout: &str) -> Option<ParsedTree> {
    let mut b = TreeBuilder::default();
    let mut seen_expanded: HashMap<String, HashSet<String>> = HashMap::new();
    let mut saw_explicit_root = false;
    let mut saw_angle_node = false;

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if is_swift_boilerplate(trimmed) {
            continue;
        }
        if is_swift_standalone_problem(trimmed) {
            b.problem(trimmed, line_no);
            continue;
        }

        // Connector line (`|-- `, `` `-- ``, `\-- `, `├── `, `└── `).
        if let Some((col, rest)) = split_tree_prefix(line, false) {
            let rest_trimmed = rest.trim();
            let inline_prob = detect_inline_problem_annotation(rest_trimmed);
            let (clean_rest, _) = strip_trailing_problem_annotations(rest_trimmed);
            if let Some((mut node, has_angle)) = parse_swift_node(clean_rest, line_no) {
                if let Some(tag) = inline_prob {
                    b.problem(rest_trimmed, line_no);
                    node.status_tag = Some(tag.to_owned());
                }
                saw_angle_node |= has_angle;
                mark_repeated_leaf_and_unmark_parent(&mut b, &mut seen_expanded, col, &mut node);
                b.push(col as isize, node);
                b.tree_lines += 1;
                b.connector_lines += 1;
                continue;
            }
            b.unparsed += 1;
            continue;
        }

        // Root package line at column 0: `MyApp</path/to/MyApp>` or `MyApp<https://...@1.0.0>`.
        if !line.starts_with(' ')
            && let Some((node, has_angle)) = parse_swift_node(trimmed, line_no)
            && (has_angle || b.roots.is_empty())
        {
            saw_explicit_root = true;
            saw_angle_node |= has_angle;
            b.clear_stack();
            b.push(-1, node);
            b.tree_lines += 1;
            continue;
        }

        b.unparsed += 1;
    }

    if b.roots.is_empty()
        || b.connector_lines == 0
        || !saw_angle_node
        || b.unparsed > (b.tree_lines / 15).max(2)
    {
        return None;
    }

    let package_forest = !saw_explicit_root;
    Some(b.into_tree(
        "swift package show-dependencies",
        DisplayStyle::Swift,
        false,
        package_forest,
        None,
        0,
    ))
}

fn is_swift_boilerplate(trimmed: &str) -> bool {
    trimmed.starts_with("Fetching ")
        || trimmed.starts_with("Fetched ")
        || trimmed.starts_with("Computing version for ")
        || trimmed.starts_with("Computed ")
        || trimmed.starts_with("Creating working copy for ")
        || trimmed.starts_with("Working copy of ")
}

fn is_swift_standalone_problem(trimmed: &str) -> bool {
    trimmed.starts_with("error:")
        || trimmed.starts_with("Error:")
        || trimmed.starts_with("warning:")
        || trimmed.starts_with("Warning:")
        || trimmed.starts_with("fatal error:")
}

/// Parse `swift-nio<https://github.com/apple/swift-nio.git@2.70.0>` or
/// `MyApp</Users/dev/MyApp>` into a compact `(TreeNode, had_angle_brackets)`.
fn parse_swift_node(raw: &str, line: usize) -> Option<(TreeNode, bool)> {
    if raw.is_empty() || raw.contains('\t') {
        return None;
    }
    if let Some((name_part, rest)) = raw.split_once('<') {
        let inside = rest.strip_suffix('>')?.trim();
        let name = name_part.trim();
        if !is_valid_swift_pkg_name(name) || inside.is_empty() {
            return None;
        }
        // Use the LAST `@` so SSH URLs (`git@github.com:org/repo.git@2.70.0`) split cleanly.
        let (version, section) = if let Some((loc, ver_cand)) = inside.rsplit_once('@')
            && !loc.is_empty()
            && !ver_cand.is_empty()
            && !ver_cand.contains('/')
            && !ver_cand.contains(':')
        {
            if ver_cand == "unspecified" {
                (String::new(), Some("local".to_owned()))
            } else {
                (ver_cand.to_owned(), None)
            }
        } else {
            (String::new(), None)
        };
        return Some((
            TreeNode {
                section,
                ..TreeNode::new(name, version, line)
            },
            true,
        ));
    }
    // Plain root name without `<...>` (e.g. `MyApp`).
    if is_valid_swift_pkg_name(raw) {
        return Some((TreeNode::new(raw, "", line), false));
    }
    None
}

fn is_valid_swift_pkg_name(s: &str) -> bool {
    !s.is_empty()
        && !s.contains(char::is_whitespace)
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

// ---------------------------------------------------------------------------
// Parser 12: dotnet list [<PROJ>] package
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DotnetSectionKind {
    Standard,
    Outdated,
    Deprecated,
    Vulnerable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DotnetTableTier {
    TopLevel,
    Transitive,
}

#[derive(Clone, Copy, Debug)]
struct DotnetTableHeader {
    tier: DotnetTableTier,
    kind: DotnetSectionKind,
    has_requested: bool,
    alternative_col: Option<usize>,
}

#[derive(Clone, Debug)]
struct DotnetPkgRow {
    name: String,
    requested: Option<String>,
    resolved: String,
    latest: Option<String>,
    severity: Option<String>,
    advisory_url: Option<String>,
    deprecation_reason: Option<String>,
    alternative: Option<String>,
    auto_referenced: bool,
    tier: DotnetTableTier,
    kind: DotnetSectionKind,
    line: usize,
}

struct DotnetFramework {
    name: String,
    first_line: usize,
    last_line: usize,
    top_level: Vec<DotnetPkgRow>,
    transitive: Vec<DotnetPkgRow>,
}

struct DotnetProject {
    name: String,
    first_line: usize,
    last_line: usize,
    empty_note: Option<String>,
    frameworks: Vec<DotnetFramework>,
}

struct ParsedDotnetPackages {
    projects: Vec<DotnetProject>,
    problems: Vec<ProblemLine>,
    total_lines: usize,
}

fn parse_dotnet_packages(stdout: &str) -> Option<ParsedDotnetPackages> {
    let mut projects: Vec<DotnetProject> = Vec::new();
    let mut problems: Vec<ProblemLine> = Vec::new();
    let mut current_table: Option<DotnetTableHeader> = None;
    let mut in_sources_banner = false;
    let mut total_rows = 0usize;
    let mut parsed_lines = 0usize;
    let mut unparsed = 0usize;
    let mut total_lines = 0usize;

    for (idx, raw) in stdout.lines().enumerate() {
        if idx >= MAX_LINES {
            return None;
        }
        let line_no = idx + 1;
        total_lines = line_no;
        let clean = strip_ansi_cow(raw);
        let line = clean.trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_sources_banner = false;
            continue;
        }

        if trimmed == "The following sources were used:" {
            in_sources_banner = true;
            parsed_lines += 1;
            continue;
        }
        if in_sources_banner && line.starts_with(' ') {
            parsed_lines += 1;
            continue;
        }
        in_sources_banner = false;

        // Auto-referenced legend (`(A) : Auto-referenced package.`).
        if trimmed.starts_with("(A)") && trimmed.contains("Auto-referenced") {
            parsed_lines += 1;
            continue;
        }

        // Problem / warning / error lines (always preserved at top).
        if is_dotnet_problem_line(trimmed) {
            problems.push(ProblemLine {
                text: trimmed.to_owned(),
                line: line_no,
            });
            parsed_lines += 1;
            continue;
        }

        // Project banner: `Project 'MyApp' has ...` or ``Project `MyApp` has ...``.
        if let Some((proj_name, empty_note)) = parse_dotnet_project_header(trimmed) {
            current_table = None;
            projects.push(DotnetProject {
                name: proj_name,
                first_line: line_no,
                last_line: line_no,
                empty_note,
                frameworks: Vec::new(),
            });
            parsed_lines += 1;
            continue;
        }

        // Target framework header: `[net8.0]:`.
        if let Some(tfm) = parse_dotnet_tfm_header(trimmed) {
            let Some(proj) = projects.last_mut() else {
                unparsed += 1;
                continue;
            };
            current_table = None;
            proj.last_line = line_no;
            proj.frameworks.push(DotnetFramework {
                name: tfm,
                first_line: line_no,
                last_line: line_no,
                top_level: Vec::new(),
                transitive: Vec::new(),
            });
            parsed_lines += 1;
            continue;
        }

        // Table header (`Top-level Package ...` or `Transitive Package ...`).
        if let Some(hdr) = parse_dotnet_table_header(line) {
            if projects.last().and_then(|p| p.frameworks.last()).is_none() {
                unparsed += 1;
                continue;
            }
            current_table = Some(hdr);
            if let Some(proj) = projects.last_mut() {
                proj.last_line = line_no;
                if let Some(fw) = proj.frameworks.last_mut() {
                    fw.last_line = line_no;
                }
            }
            parsed_lines += 1;
            continue;
        }

        // Package row: `> Microsoft.AspNetCore.OpenApi   8.0.8   8.0.8`.
        if trimmed.starts_with("> ")
            && let Some(hdr) = current_table
            && let Some(proj) = projects.last_mut()
            && let Some(fw) = proj.frameworks.last_mut()
            && let Some(row) = parse_dotnet_pkg_row(line, hdr, line_no)
        {
            proj.last_line = line_no;
            fw.last_line = line_no;
            match hdr.tier {
                DotnetTableTier::TopLevel => fw.top_level.push(row),
                DotnetTableTier::Transitive => fw.transitive.push(row),
            }
            total_rows += 1;
            parsed_lines += 1;
            continue;
        }

        unparsed += 1;
    }

    if projects.is_empty()
        || (total_rows == 0 && problems.is_empty())
        || unparsed > (parsed_lines / 10).max(4)
    {
        return None;
    }

    Some(ParsedDotnetPackages {
        projects,
        problems,
        total_lines,
    })
}

fn is_dotnet_problem_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    let is_nuget_diag = trimmed.starts_with("NU")
        && trimmed.len() >= 7
        && trimmed.as_bytes()[2..6].iter().all(u8::is_ascii_digit)
        && matches!(trimmed.as_bytes()[6], b':' | b' ');
    lower.starts_with("error:")
        || lower.starts_with("error ")
        || lower.starts_with("warning:")
        || lower.starts_with("warning ")
        || is_nuget_diag
        || trimmed.starts_with("Unable to ")
        || trimmed.starts_with("Could not ")
        || trimmed.starts_with("The following errors occurred")
        || trimmed.starts_with("Failed to ")
        || trimmed.contains("Detected package downgrade")
        || (lower.contains("has a known ") && lower.contains("vulnerab"))
        || (trimmed.starts_with("Project ") && trimmed.contains("has not been restored"))
}

fn parse_dotnet_project_header(trimmed: &str) -> Option<(String, Option<String>)> {
    let rest = trimmed.strip_prefix("Project ")?;
    let quote = rest.as_bytes().first().copied()?;
    if quote != b'\'' && quote != b'`' && quote != b'"' {
        return None;
    }
    let after_open = &rest[1..];
    let end = after_open.find(quote as char)?;
    let name = after_open[..end].trim();
    let tail = after_open[end + 1..].trim();
    if name.is_empty() || !tail.starts_with("has ") {
        return None;
    }
    let empty_note = if tail.starts_with("has no ") {
        Some(tail.trim_end_matches('.').to_owned())
    } else {
        None
    };
    Some((name.to_owned(), empty_note))
}

fn parse_dotnet_tfm_header(trimmed: &str) -> Option<String> {
    let inner = trimmed.strip_prefix('[')?.strip_suffix("]:")?.trim();
    if inner.is_empty()
        || inner.contains(char::is_whitespace)
        || !inner.as_bytes()[0].is_ascii_alphanumeric()
    {
        return None;
    }
    Some(inner.to_owned())
}

fn parse_dotnet_table_header(line: &str) -> Option<DotnetTableHeader> {
    let trimmed = line.trim();
    let tier = if trimmed.starts_with("Top-level Package") {
        DotnetTableTier::TopLevel
    } else if trimmed.starts_with("Transitive Package") {
        DotnetTableTier::Transitive
    } else {
        return None;
    };
    if !trimmed.contains("Resolved") {
        return None;
    }
    let has_requested = trimmed.contains("Requested");
    let kind = if trimmed.contains("Severity") || trimmed.contains("Advisory URL") {
        DotnetSectionKind::Vulnerable
    } else if trimmed.contains("Reason(s)") || trimmed.contains("Deprecation") {
        DotnetSectionKind::Deprecated
    } else if trimmed.contains("Latest") {
        DotnetSectionKind::Outdated
    } else {
        DotnetSectionKind::Standard
    };
    let alternative_col = line.find("Alternative");
    Some(DotnetTableHeader {
        tier,
        kind,
        has_requested,
        alternative_col,
    })
}

/// Split a dotnet table row body into tokens, keeping NuGet bracketed ranges
/// like `[1.0.0, 2.0.0)` together as a single token.
fn split_dotnet_tokens(s: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut depth = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'[' | b'(' => depth += 1,
                b']' | b')' => depth = depth.saturating_sub(1),
                b if b.is_ascii_whitespace() && depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        tokens.push(&s[start..i]);
    }
    tokens
}

fn parse_dotnet_pkg_row(
    line: &str,
    hdr: DotnetTableHeader,
    line_no: usize,
) -> Option<DotnetPkgRow> {
    let gt_pos = line.find("> ")?;
    let mut body = line[gt_pos + 2..].trim_end();
    let mut auto_referenced = false;
    if let Some(before) = body.strip_suffix("(A)") {
        auto_referenced = true;
        body = before.trim_end();
    }
    if body.is_empty() {
        return None;
    }

    match hdr.kind {
        DotnetSectionKind::Standard => {
            let toks = split_dotnet_tokens(body);
            let name = (*toks.first()?).to_owned();
            let (requested, resolved) = if hdr.has_requested && toks.len() >= 3 {
                (Some(toks[1].to_owned()), toks[2].to_owned())
            } else if toks.len() >= 2 {
                (None, toks[1].to_owned())
            } else {
                return None;
            };
            Some(DotnetPkgRow {
                name,
                requested,
                resolved,
                latest: None,
                severity: None,
                advisory_url: None,
                deprecation_reason: None,
                alternative: None,
                auto_referenced,
                tier: hdr.tier,
                kind: hdr.kind,
                line: line_no,
            })
        }
        DotnetSectionKind::Outdated => {
            let not_found_suffix = "Not found at the sources";
            if let Some(before_nf) = body.strip_suffix(not_found_suffix) {
                let toks = split_dotnet_tokens(before_nf.trim_end());
                let name = (*toks.first()?).to_owned();
                let (requested, resolved) = if hdr.has_requested && toks.len() >= 3 {
                    (Some(toks[1].to_owned()), toks[2].to_owned())
                } else if toks.len() >= 2 {
                    (None, toks[1].to_owned())
                } else {
                    return None;
                };
                return Some(DotnetPkgRow {
                    name,
                    requested,
                    resolved,
                    latest: Some(not_found_suffix.to_owned()),
                    severity: None,
                    advisory_url: None,
                    deprecation_reason: None,
                    alternative: None,
                    auto_referenced,
                    tier: hdr.tier,
                    kind: hdr.kind,
                    line: line_no,
                });
            }
            let toks = split_dotnet_tokens(body);
            let name = (*toks.first()?).to_owned();
            let (requested, resolved, latest) = if hdr.has_requested && toks.len() >= 4 {
                (
                    Some(toks[1].to_owned()),
                    toks[2].to_owned(),
                    toks[3].to_owned(),
                )
            } else if toks.len() >= 3 {
                (None, toks[1].to_owned(), toks[2].to_owned())
            } else {
                return None;
            };
            Some(DotnetPkgRow {
                name,
                requested,
                resolved,
                latest: Some(latest),
                severity: None,
                advisory_url: None,
                deprecation_reason: None,
                alternative: None,
                auto_referenced,
                tier: hdr.tier,
                kind: hdr.kind,
                line: line_no,
            })
        }
        DotnetSectionKind::Vulnerable => {
            let toks = split_dotnet_tokens(body);
            let name = (*toks.first()?).to_owned();
            let (requested, resolved, severity, advisory_url) =
                if hdr.has_requested && toks.len() >= 4 {
                    (
                        Some(toks[1].to_owned()),
                        toks[2].to_owned(),
                        toks[3].to_owned(),
                        toks.get(4).map(|s| (*s).to_owned()),
                    )
                } else if toks.len() >= 3 {
                    (
                        None,
                        toks[1].to_owned(),
                        toks[2].to_owned(),
                        toks.get(3).map(|s| (*s).to_owned()),
                    )
                } else {
                    return None;
                };
            Some(DotnetPkgRow {
                name,
                requested,
                resolved,
                latest: None,
                severity: Some(severity),
                advisory_url,
                deprecation_reason: None,
                alternative: None,
                auto_referenced,
                tier: hdr.tier,
                kind: hdr.kind,
                line: line_no,
            })
        }
        DotnetSectionKind::Deprecated => {
            // Take leading fixed columns (`name`, optional `requested`, `resolved`),
            // then split the trailing `Reason(s)` + optional `Alternative`.
            let (name, after_name) = split_first_dotnet_token(body)?;
            let (requested, resolved, rest_after_resolved) = if hdr.has_requested {
                let (req, after_req) = split_first_dotnet_token(after_name)?;
                let (res, after_res) = split_first_dotnet_token(after_req)?;
                (Some(req.to_owned()), res.to_owned(), after_res)
            } else {
                let (res, after_res) = split_first_dotnet_token(after_name)?;
                (None, res.to_owned(), after_res)
            };
            let rest_trimmed = rest_after_resolved.trim();
            let (reason, alternative) = if rest_trimmed.is_empty() {
                (None, None)
            } else if let Some(alt_col) = hdr.alternative_col
                && alt_col < line.len()
                && line.is_char_boundary(alt_col)
                && line.as_bytes()[alt_col.saturating_sub(1)].is_ascii_whitespace()
            {
                let res_end_in_line = gt_pos + 2 + (body.len() - rest_after_resolved.len());
                let body_end_in_line = gt_pos + 2 + body.len();
                if alt_col > res_end_in_line && line.is_char_boundary(res_end_in_line) {
                    let reason_end = alt_col.min(body_end_in_line);
                    let r = line[res_end_in_line..reason_end].trim();
                    let a_clean = if alt_col < body_end_in_line {
                        line[alt_col..body_end_in_line].trim()
                    } else {
                        ""
                    };
                    (
                        (!r.is_empty()).then(|| r.to_owned()),
                        (!a_clean.is_empty()).then(|| a_clean.to_owned()),
                    )
                } else {
                    split_reason_and_alternative(rest_trimmed)
                }
            } else {
                split_reason_and_alternative(rest_trimmed)
            };
            Some(DotnetPkgRow {
                name: name.to_owned(),
                requested,
                resolved,
                latest: None,
                severity: None,
                advisory_url: None,
                deprecation_reason: reason,
                alternative,
                auto_referenced,
                tier: hdr.tier,
                kind: hdr.kind,
                line: line_no,
            })
        }
    }
}

fn split_first_dotnet_token(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'[' | b'(' => depth += 1,
            b']' | b')' => depth = depth.saturating_sub(1),
            b if b.is_ascii_whitespace() && depth == 0 => break,
            _ => {}
        }
        i += 1;
    }
    Some((&trimmed[..i], &trimmed[i..]))
}

fn split_reason_and_alternative(rest: &str) -> (Option<String>, Option<String>) {
    if let Some(pos) = rest.find("  ") {
        let reason = rest[..pos].trim();
        let alt = rest[pos..].trim();
        (
            (!reason.is_empty()).then(|| reason.to_owned()),
            (!alt.is_empty()).then(|| alt.to_owned()),
        )
    } else {
        (Some(rest.to_owned()), None)
    }
}

// ---------------------------------------------------------------------------
// Common analysis helpers (duplicates, problems, transitive counts, hubs)
// ---------------------------------------------------------------------------

struct DuplicateEntry {
    name: String,
    /// `(version, first_line)` sorted by natural version order.
    versions: Vec<(String, usize)>,
}

fn is_concrete_pkg_version(ver: &str) -> bool {
    if ver.is_empty()
        || ver.bytes().any(|b| {
            b.is_ascii_whitespace()
                || matches!(
                    b,
                    b',' | b'|' | b'<' | b'>' | b'=' | b'^' | b'~' | b'*' | b'!' | b'('
                )
        })
    {
        return false;
    }
    let s = ver
        .strip_prefix('v')
        .or_else(|| ver.strip_prefix('V'))
        .unwrap_or(ver);
    s.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

fn is_wildcard_constraint(spec: &str) -> bool {
    matches!(spec, "*" | "Any" | "any" | ">=0" | ">=0.0.0" | ">= 0.0.0")
}

fn build_root_mask(tree: &ParsedTree) -> Vec<bool> {
    let mut mask = vec![false; tree.nodes.len()];
    for &r in &tree.roots {
        if r < mask.len() {
            mask[r] = true;
        }
    }
    mask
}

fn collect_tree_duplicates(tree: &ParsedTree) -> Vec<DuplicateEntry> {
    let is_root = tree.config_roots.then(|| build_root_mask(tree));
    if matches!(
        tree.style,
        DisplayStyle::Poetry | DisplayStyle::Composer | DisplayStyle::Mix
    ) {
        // Track concrete versions separately from constraints so a concrete root
        // version (`pydantic 2.9.2`) alongside a child range (`pydantic >=1.7.4`)
        // is not falsely flagged, while >=2 concrete versions OR >=2 distinct
        // non-wildcard constraints with no concrete version are highlighted.
        type SpecBuckets<'a> = (&'a str, BTreeMap<&'a str, usize>, BTreeMap<&'a str, usize>);
        let mut by_pkg: BTreeMap<Cow<'_, str>, SpecBuckets<'_>> = BTreeMap::new();
        for (idx, node) in tree.nodes.iter().enumerate() {
            if is_root.as_ref().is_some_and(|m| m[idx]) {
                continue;
            }
            if node.version.is_empty() || node.constraint || is_wildcard_constraint(&node.version) {
                continue;
            }
            let key: Cow<'_, str> = match tree.style {
                DisplayStyle::Poetry => {
                    let base = node.name.split('[').next().unwrap_or(&node.name);
                    Cow::Owned(base.to_ascii_lowercase().replace('_', "-"))
                }
                DisplayStyle::Composer => Cow::Owned(node.name.to_ascii_lowercase()),
                _ => Cow::Borrowed(node.name.as_str()),
            };
            let entry = by_pkg
                .entry(key)
                .or_insert_with(|| (node.name.as_str(), BTreeMap::new(), BTreeMap::new()));
            let bucket = if is_concrete_pkg_version(&node.version) {
                &mut entry.1
            } else {
                &mut entry.2
            };
            bucket
                .entry(node.version.as_str())
                .and_modify(|first| *first = (*first).min(node.line))
                .or_insert(node.line);
        }

        let mut dups = Vec::new();
        for (_key, (display_name, concrete, constraints)) in by_pkg {
            let chosen = if concrete.len() >= 2 {
                Some(concrete)
            } else if concrete.is_empty() && constraints.len() >= 2 {
                Some(constraints)
            } else {
                None
            };
            if let Some(vers) = chosen {
                let mut list: Vec<(String, usize)> = vers
                    .into_iter()
                    .map(|(v, line)| (v.to_owned(), line))
                    .collect();
                list.sort_by(|(va, _), (vb, _)| version_cmp(va, vb));
                dups.push(DuplicateEntry {
                    name: display_name.to_owned(),
                    versions: list,
                });
            }
        }
        return dups;
    }

    // Key by normalized package name (PEP 503 for pip/uv, exact otherwise).
    let mut by_pkg: BTreeMap<Cow<'_, str>, (&str, BTreeMap<&str, usize>)> = BTreeMap::new();
    for (idx, node) in tree.nodes.iter().enumerate() {
        if is_root.as_ref().is_some_and(|m| m[idx]) {
            continue;
        }
        if node.version.is_empty() || node.constraint {
            continue;
        }
        let key: Cow<'_, str> = if matches!(tree.style, DisplayStyle::Pip | DisplayStyle::Uv) {
            let base = node.name.split('[').next().unwrap_or(&node.name);
            Cow::Owned(base.to_ascii_lowercase().replace('_', "-"))
        } else {
            Cow::Borrowed(node.name.as_str())
        };
        let entry = by_pkg
            .entry(key)
            .or_insert_with(|| (node.name.as_str(), BTreeMap::new()));
        entry
            .1
            .entry(node.version.as_str())
            .and_modify(|first| *first = (*first).min(node.line))
            .or_insert(node.line);
    }

    let mut dups = Vec::new();
    for (_key, (display_name, vers)) in by_pkg {
        if vers.len() >= 2 {
            let mut list: Vec<(String, usize)> = vers
                .into_iter()
                .map(|(v, line)| (v.to_owned(), line))
                .collect();
            list.sort_by(|(va, _), (vb, _)| version_cmp(va, vb));
            dups.push(DuplicateEntry {
                name: display_name.to_owned(),
                versions: list,
            });
        }
    }
    dups
}

fn format_problems(problems: &[ProblemLine]) -> String {
    if problems.is_empty() {
        return String::new();
    }
    // Preserve order of first occurrence while folding exact duplicate problem lines
    // without losing line numbers.
    struct Group<'a> {
        text: &'a str,
        lines: Vec<usize>,
    }
    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut groups: Vec<Group<'_>> = Vec::new();
    for p in problems {
        if let Some(&pos) = index.get(p.text.as_str()) {
            groups[pos].lines.push(p.line);
        } else {
            index.insert(p.text.as_str(), groups.len());
            groups.push(Group {
                text: p.text.as_str(),
                lines: vec![p.line],
            });
        }
    }

    let mut out = format!("problems ({}):\n", problems.len());
    for g in groups {
        let mult = if g.lines.len() > 1 {
            format!(" ×{}", g.lines.len())
        } else {
            String::new()
        };
        let ptr = format_line_list(&g.lines);
        let _ = writeln!(out, "  {}{mult} {ptr}", g.text);
    }
    out
}

fn format_line_list(lines: &[usize]) -> String {
    match lines {
        [] => String::new(),
        [a] => format!("[stdout:{a}]"),
        [a, b] => format!("[stdout:{a}, {b}]"),
        [a, b, c] => format!("[stdout:{a}, {b}, {c}]"),
        _ => format!(
            "[stdout:{}, {}, …, {}]",
            lines[0],
            lines[1],
            lines[lines.len() - 1]
        ),
    }
}

fn format_duplicates_multiline(dups: &[DuplicateEntry]) -> String {
    if dups.is_empty() {
        return String::new();
    }
    let mut out = format!("duplicates ({}):\n", dups.len());
    for d in dups {
        let vers: Vec<String> = d
            .versions
            .iter()
            .map(|(v, line)| format!("{v} [stdout:{line}]"))
            .collect();
        let _ = writeln!(out, "  {} ({})", d.name, vers.join(", "));
    }
    out
}

fn format_duplicates_inline(dups: &[DuplicateEntry]) -> String {
    if dups.is_empty() {
        return String::new();
    }
    let items: Vec<String> = dups
        .iter()
        .map(|d| {
            let vers: Vec<String> = d
                .versions
                .iter()
                .map(|(v, line)| format!("{v} [stdout:{line}]"))
                .collect();
            format!("{} ({})", d.name, vers.join(", "))
        })
        .collect();
    format!("duplicates ({}): {}\n", dups.len(), items.join(", "))
}

fn format_pkg_ver(name: &str, version: &str, style: DisplayStyle) -> String {
    if version.is_empty() {
        return name.to_owned();
    }
    match style {
        DisplayStyle::Cargo
        | DisplayStyle::Pub
        | DisplayStyle::Uv
        | DisplayStyle::Poetry
        | DisplayStyle::Composer
        | DisplayStyle::Mix
        | DisplayStyle::Swift => format!("{name} {version}"),
        DisplayStyle::Js => format!("{name}@{version}"),
        DisplayStyle::Pip => format!("{name}=={version}"),
        DisplayStyle::Maven | DisplayStyle::Gradle => format!("{name}:{version}"),
    }
}

fn format_direct_node_label(node: &TreeNode, style: DisplayStyle) -> String {
    let mut s = if let Some(req) = &node.requested_version {
        if style == DisplayStyle::Pub {
            format!("{} {req} -> {}", node.name, node.version)
        } else {
            format!("{}:{req} -> {}", node.name, node.version)
        }
    } else {
        format_pkg_ver(&node.name, &node.version, style)
    };
    if node.proc_macro {
        s.push_str(" (proc-macro)");
    }
    if node.constraint {
        s.push_str(" (c)");
    }
    if let Some(ws) = &node.workspace_path
        && style == DisplayStyle::Js
    {
        let _ = write!(s, " -> {ws}");
    }
    if let Some(sec) = &node.section {
        let _ = write!(s, " [{sec}]");
    }
    if let Some(tag) = &node.status_tag {
        let _ = write!(s, " [{tag}]");
    }
    if node.deduped {
        match style {
            DisplayStyle::Js => s.push_str(" (deduped)"),
            DisplayStyle::Pub => s.push_str(" (...)"),
            _ => s.push_str(" (*)"),
        }
    }
    s
}

/// Count unique transitive packages `(name, version)` inside `node_idx`'s
/// subtree (excluding `node_idx` itself).
fn count_unique_transitive(tree: &ParsedTree, node_idx: usize) -> usize {
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    let mut stack: Vec<usize> = tree.nodes[node_idx].children.clone();
    while let Some(curr) = stack.pop() {
        let n = &tree.nodes[curr];
        if !n.name.is_empty() && n.status_tag.as_deref() != Some("problem") {
            seen.insert((n.name.as_str(), n.version.as_str()));
        }
        stack.extend(&n.children);
    }
    seen.len()
}

fn collect_unique_packages(tree: &ParsedTree) -> usize {
    let is_root = tree.config_roots.then(|| build_root_mask(tree));
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    for (idx, n) in tree.nodes.iter().enumerate() {
        if is_root.as_ref().is_some_and(|m| m[idx]) {
            continue;
        }
        if n.status_tag.as_deref() == Some("problem") || n.name.is_empty() {
            continue;
        }
        seen.insert((n.name.as_str(), n.version.as_str()));
    }
    seen.len()
}

fn count_deduped_nodes(tree: &ParsedTree) -> usize {
    tree.nodes.iter().filter(|n| n.deduped).count()
}

/// Collect heavily repeated packages (occurring >= 3 times across the tree).
fn collect_shared_hubs(tree: &ParsedTree) -> Vec<(String, usize)> {
    let is_root = tree.config_roots.then(|| build_root_mask(tree));
    let mut counts: HashMap<(&str, &str), usize> = HashMap::new();
    for (idx, n) in tree.nodes.iter().enumerate() {
        if is_root.as_ref().is_some_and(|m| m[idx]) {
            continue;
        }
        if n.status_tag.as_deref() == Some("problem") || n.name.is_empty() {
            continue;
        }
        *counts
            .entry((n.name.as_str(), n.version.as_str()))
            .or_default() += 1;
    }
    let mut hubs: Vec<((&str, &str), usize)> =
        counts.into_iter().filter(|(_, c)| *c >= 3).collect();
    hubs.sort_by(|(ka, ca), (kb, cb)| cb.cmp(ca).then_with(|| ka.cmp(kb)));
    hubs.into_iter()
        .take(5)
        .map(|((name, ver), c)| (format_pkg_ver(name, ver, tree.style), c))
        .collect()
}

/// Collect repeated Dart/Flutter pub subtrees with exact first-definition `[stdout:A-B]` refs.
fn collect_pub_repeated_subtrees(tree: &ParsedTree) -> Vec<(String, usize, usize, usize)> {
    struct SubtreeStat {
        count: usize,
        has_children: bool,
        first_line: usize,
        last_line: usize,
    }
    let is_root = build_root_mask(tree);
    let mut stats: HashMap<(&str, &str), SubtreeStat> = HashMap::new();
    for (idx, n) in tree.nodes.iter().enumerate() {
        if is_root[idx] || n.status_tag.as_deref() == Some("problem") || n.name.is_empty() {
            continue;
        }
        let has_children = !n.children.is_empty();
        stats
            .entry((n.name.as_str(), n.version.as_str()))
            .and_modify(|st| {
                st.count += 1;
                if has_children && !st.has_children {
                    st.has_children = true;
                    st.first_line = n.line;
                    st.last_line = n.subtree_last_line;
                }
            })
            .or_insert(SubtreeStat {
                count: 1,
                has_children,
                first_line: n.line,
                last_line: n.subtree_last_line,
            });
    }
    let mut repeated: Vec<((&str, &str), SubtreeStat)> = stats
        .into_iter()
        .filter(|(_, st)| (st.has_children && st.count >= 2) || st.count >= 3)
        .collect();
    repeated.sort_by(|(ka, sa), (kb, sb)| {
        sb.has_children
            .cmp(&sa.has_children)
            .then_with(|| sb.count.cmp(&sa.count))
            .then_with(|| ka.cmp(kb))
    });
    repeated
        .into_iter()
        .take(5)
        .map(|((name, ver), st)| {
            (
                format_pkg_ver(name, ver, tree.style),
                st.count,
                st.first_line,
                st.last_line,
            )
        })
        .collect()
}

/// Collect Gradle `requested -> resolved` conflict upgrades across the entire tree
/// (including deep transitive nodes) so none are hidden when subtrees fold.
fn collect_version_resolutions(tree: &ParsedTree) -> Vec<(String, String, String, usize)> {
    let mut seen: BTreeMap<(&str, &str, &str), usize> = BTreeMap::new();
    for n in &tree.nodes {
        if let Some(req) = &n.requested_version
            && !n.version.is_empty()
            && req != &n.version
        {
            seen.entry((n.name.as_str(), req.as_str(), n.version.as_str()))
                .and_modify(|first| *first = (*first).min(n.line))
                .or_insert(n.line);
        }
    }
    seen.into_iter()
        .map(|((name, req, res), line)| (name.to_owned(), req.to_owned(), res.to_owned(), line))
        .collect()
}

// ---------------------------------------------------------------------------
// Renderer A: Forward dependency trees
// ---------------------------------------------------------------------------

fn render_forward_tree(tree: &ParsedTree, raw_len: usize, budget: usize) -> Option<String> {
    let unique_pkgs = collect_unique_packages(tree);
    let deduped = count_deduped_nodes(tree);
    let dups = collect_tree_duplicates(tree);
    let resolutions = if matches!(tree.style, DisplayStyle::Gradle | DisplayStyle::Pub) {
        collect_version_resolutions(tree)
    } else {
        Vec::new()
    };

    let header = build_forward_header(tree, unique_pkgs, deduped);
    let problems_block = format_problems(&tree.problems);
    let dups_multi = format_duplicates_multiline(&dups);
    let dups_inline = format_duplicates_inline(&dups);
    let resolutions_block = format_resolutions(&resolutions);
    let hubs_line = if matches!(
        tree.style,
        DisplayStyle::Pub
            | DisplayStyle::Poetry
            | DisplayStyle::Composer
            | DisplayStyle::Mix
            | DisplayStyle::Swift
    ) {
        let repeated = collect_pub_repeated_subtrees(tree);
        if repeated.is_empty() {
            String::new()
        } else {
            let items: Vec<String> = repeated
                .iter()
                .map(|(lbl, c, first, last)| format!("{lbl} (×{c}) {}", stdout_tag(*first, *last)))
                .collect();
            format!("repeated subtrees: {}\n", items.join(", "))
        }
    } else {
        let hubs = collect_shared_hubs(tree);
        if hubs.is_empty() {
            String::new()
        } else {
            let items: Vec<String> = hubs
                .iter()
                .map(|(lbl, c)| format!("{lbl} (×{c})"))
                .collect();
            format!("shared hubs: {}\n", items.join(", "))
        }
    };

    let direct_lines = build_forward_direct_lines(tree);

    // Tier 1: full report (header + problems + multiline dups + resolutions + all direct deps + shared hubs).
    let mut tier1 = String::new();
    tier1.push_str(&header);
    tier1.push_str(&problems_block);
    tier1.push_str(&dups_multi);
    tier1.push_str(&resolutions_block);
    for l in &direct_lines {
        tier1.push_str(&l.text);
    }
    tier1.push_str(&hubs_line);
    if let Some(out) = fit_smaller(tier1, raw_len, budget) {
        return Some(out);
    }

    // Tier 2: omit shared hubs bonus line.
    if !hubs_line.is_empty() {
        let mut tier2 = String::new();
        tier2.push_str(&header);
        tier2.push_str(&problems_block);
        tier2.push_str(&dups_multi);
        tier2.push_str(&resolutions_block);
        for l in &direct_lines {
            tier2.push_str(&l.text);
        }
        if let Some(out) = fit_smaller(tier2, raw_len, budget) {
            return Some(out);
        }
    }

    // Tier 3: compact inline duplicates + all direct deps.
    if !dups_inline.is_empty() {
        let mut tier3 = String::new();
        tier3.push_str(&header);
        tier3.push_str(&problems_block);
        tier3.push_str(&dups_inline);
        tier3.push_str(&resolutions_block);
        for l in &direct_lines {
            tier3.push_str(&l.text);
        }
        if let Some(out) = fit_smaller(tier3, raw_len, budget) {
            return Some(out);
        }
    }

    // Never drop entries just to beat `raw_len` when raw stdout already fits in `budget`.
    if budget >= raw_len {
        return None;
    }

    // Tier 4: keep header + 100% problems + 100% duplicates (inline), and fit as many
    // direct dependency lines as possible, folding the tail with an exact `[stdout:A-B]`.
    let fixed = format!("{header}{problems_block}{dups_inline}{resolutions_block}");
    if let Some(out) = fit_truncated_entries(&fixed, &direct_lines, "more entries", raw_len, budget)
    {
        return Some(out);
    }

    // Tier 5: if Gradle/Pub had dozens of version resolutions, fit as many
    // `->` version conflict items as budget permits (with exact tail `[stdout:A-B]`)
    // instead of ever dropping them silently, while keeping 100% of problems & duplicates.
    if !resolutions_block.is_empty() {
        let base_fixed = format!("{header}{problems_block}{dups_inline}");
        let limit = budget.min(raw_len.saturating_sub(1));
        if limit > base_fixed.len() + 64 {
            let res_budget = (limit - base_fixed.len()).min(resolutions_block.len());
            let capped_res = fit_resolutions_inline(&resolutions, res_budget);
            let fixed_capped = format!("{base_fixed}{capped_res}");
            if let Some(out) = fit_truncated_entries(
                &fixed_capped,
                &direct_lines,
                "more entries",
                raw_len,
                budget,
            ) {
                return Some(out);
            }
        }
        if let Some(out) =
            fit_truncated_entries(&base_fixed, &direct_lines, "more entries", raw_len, budget)
        {
            return Some(out);
        }
    }

    None
}

fn fit_resolutions_inline(
    resolutions: &[(String, String, String, usize)],
    max_bytes: usize,
) -> String {
    if resolutions.is_empty() || max_bytes < 40 {
        return String::new();
    }
    let prefix = format!("version resolutions ({}): ", resolutions.len());
    let mut out = prefix.clone();
    let mut shown = 0usize;
    for (idx, (name, req, res, line)) in resolutions.iter().enumerate() {
        let item = format!("{name} ({req} -> {res} [stdout:{line}])");
        let sep = if shown > 0 { ", " } else { "" };
        let remaining_after = resolutions.len() - idx - 1;
        let tail_reserve = if remaining_after > 0 { 44 } else { 1 };
        if out.len() + sep.len() + item.len() + tail_reserve > max_bytes {
            break;
        }
        out.push_str(sep);
        out.push_str(&item);
        shown += 1;
    }
    if shown == 0 {
        return String::new();
    }
    if shown < resolutions.len() {
        let rem = &resolutions[shown..];
        let first = rem.iter().map(|r| r.3).min().unwrap_or(1);
        let last = rem.iter().map(|r| r.3).max().unwrap_or(first);
        let _ = write!(out, ", +{} more {}", rem.len(), stdout_tag(first, last));
    }
    out.push('\n');
    out
}

fn build_forward_header(tree: &ParsedTree, unique_pkgs: usize, deduped: usize) -> String {
    let mut tail = format!("{} lines, depth {}", tree.tree_lines, tree.max_depth);
    if deduped > 0 {
        let _ = write!(tail, ", {deduped} deduped");
    }

    if tree.config_roots {
        let subject = tree.project_title.as_deref().unwrap_or("dependencies");
        let empty_note = if tree.empty_configs > 0 {
            format!(", {} empty", tree.empty_configs)
        } else {
            String::new()
        };
        return format!(
            "{}: {subject} ({} configurations{empty_note}) · {unique_pkgs} unique packages ({tail})\n",
            tree.tool_label,
            tree.roots.len()
        );
    }

    if tree.package_forest {
        return format!(
            "{}: {} top-level · {unique_pkgs} unique packages ({tail})\n",
            tree.tool_label,
            tree.roots.len()
        );
    }

    if tree.roots.len() == 1 {
        let root = &tree.nodes[tree.roots[0]];
        let root_lbl = format_pkg_ver(&root.name, &root.version, tree.style);
        if let Some(meta) = &tree.project_title {
            return format!(
                "{}: {root_lbl} ({meta}) · {unique_pkgs} unique packages ({tail})\n",
                tree.tool_label
            );
        }
        return format!(
            "{}: {root_lbl} · {unique_pkgs} unique packages ({tail})\n",
            tree.tool_label
        );
    }

    let preview: Vec<String> = tree
        .roots
        .iter()
        .take(4)
        .map(|&r| {
            let n = &tree.nodes[r];
            format_pkg_ver(&n.name, &n.version, tree.style)
        })
        .collect();
    let extra = if tree.roots.len() > 4 {
        format!(", +{} more", tree.roots.len() - 4)
    } else {
        String::new()
    };
    format!(
        "{}: {} roots ({}{extra}) · {unique_pkgs} unique packages ({tail})\n",
        tree.tool_label,
        tree.roots.len(),
        preview.join(", ")
    )
}

fn format_resolutions(resolutions: &[(String, String, String, usize)]) -> String {
    if resolutions.is_empty() {
        return String::new();
    }
    let items: Vec<String> = resolutions
        .iter()
        .map(|(name, req, res, line)| format!("{name} ({req} -> {res} [stdout:{line}])"))
        .collect();
    format!(
        "version resolutions ({}): {}\n",
        resolutions.len(),
        items.join(", ")
    )
}

struct RenderedEntry {
    text: String,
    first_line: usize,
    last_line: usize,
    /// True for group headers (e.g. `direct dependencies (12):`) that don't count as omitted items.
    is_header: bool,
}

fn build_forward_direct_lines(tree: &ParsedTree) -> Vec<RenderedEntry> {
    let mut entries: Vec<RenderedEntry> = Vec::new();

    if tree.package_forest {
        let first = tree.roots.first().map_or(1, |&r| tree.nodes[r].line);
        let last = tree
            .roots
            .last()
            .map_or(first, |&r| tree.nodes[r].subtree_last_line);
        entries.push(RenderedEntry {
            text: format!("packages ({}):\n", tree.roots.len()),
            first_line: first,
            last_line: last,
            is_header: true,
        });
        for &root_idx in &tree.roots {
            entries.push(render_direct_dep_entry(tree, root_idx));
        }
        return entries;
    }

    if tree.config_roots {
        // Deduplicate Gradle configurations whose direct dependency set is identical.
        type ConfigSig = Vec<(String, String, Option<String>, usize)>;
        let mut seen_sigs: HashMap<ConfigSig, String> = HashMap::new();
        for &root_idx in &tree.roots {
            let root = &tree.nodes[root_idx];
            let sig: ConfigSig = root
                .children
                .iter()
                .map(|&c| {
                    let cn = &tree.nodes[c];
                    (
                        cn.name.clone(),
                        cn.version.clone(),
                        cn.requested_version.clone(),
                        count_unique_transitive(tree, c),
                    )
                })
                .collect();
            if let Some(prev_cfg) = seen_sigs.get(&sig) {
                entries.push(RenderedEntry {
                    text: format!(
                        "{}: same as {prev_cfg} {}\n",
                        root.name,
                        stdout_tag(root.line, root.subtree_last_line)
                    ),
                    first_line: root.line,
                    last_line: root.subtree_last_line,
                    is_header: false,
                });
                continue;
            }
            seen_sigs.insert(sig, root.name.clone());
            entries.push(RenderedEntry {
                text: format!(
                    "{} ({} direct) {}:\n",
                    root.name,
                    root.children.len(),
                    stdout_tag(root.line, root.subtree_last_line)
                ),
                first_line: root.line,
                last_line: root.subtree_last_line,
                is_header: true,
            });
            for &child_idx in &root.children {
                entries.push(render_direct_dep_entry(tree, child_idx));
            }
        }
        return entries;
    }

    if tree.roots.len() == 1 {
        let root = &tree.nodes[tree.roots[0]];
        let direct: Vec<usize> = root
            .children
            .iter()
            .copied()
            .filter(|&c| {
                tree.nodes[c].status_tag.as_deref() != Some("unmet")
                    && tree.nodes[c].status_tag.as_deref() != Some("problem")
            })
            .collect();
        if !direct.is_empty() {
            entries.push(RenderedEntry {
                text: format!("direct dependencies ({}):\n", direct.len()),
                first_line: root.line,
                last_line: root.subtree_last_line,
                is_header: true,
            });
            for child_idx in direct {
                entries.push(render_direct_dep_entry(tree, child_idx));
            }
        }
        return entries;
    }

    // Multiple workspace roots (e.g. `cargo tree --workspace` or `pnpm -r list`).
    for &root_idx in &tree.roots {
        let root = &tree.nodes[root_idx];
        let direct: Vec<usize> = root
            .children
            .iter()
            .copied()
            .filter(|&c| {
                tree.nodes[c].status_tag.as_deref() != Some("unmet")
                    && tree.nodes[c].status_tag.as_deref() != Some("problem")
            })
            .collect();
        let root_lbl = format_pkg_ver(&root.name, &root.version, tree.style);
        entries.push(RenderedEntry {
            text: format!(
                "{root_lbl} ({} direct) {}:\n",
                direct.len(),
                stdout_tag(root.line, root.subtree_last_line)
            ),
            first_line: root.line,
            last_line: root.subtree_last_line,
            is_header: true,
        });
        for child_idx in direct {
            entries.push(render_direct_dep_entry(tree, child_idx));
        }
    }
    entries
}

fn render_direct_dep_entry(tree: &ParsedTree, node_idx: usize) -> RenderedEntry {
    let node = &tree.nodes[node_idx];
    let label = format_direct_node_label(node, tree.style);
    let trans = count_unique_transitive(tree, node_idx);
    let trans_str = if trans > 0 {
        format!(" (+{trans} transitive)")
    } else {
        String::new()
    };
    let ptr = stdout_tag(node.line, node.subtree_last_line);
    RenderedEntry {
        text: format!("  {label}{trans_str} {ptr}\n"),
        first_line: node.line,
        last_line: node.subtree_last_line,
        is_header: false,
    }
}

fn fit_truncated_entries(
    fixed: &str,
    entries: &[RenderedEntry],
    more_label: &str,
    raw_len: usize,
    budget: usize,
) -> Option<String> {
    let limit = budget.min(raw_len.saturating_sub(1));
    if fixed.len() >= limit {
        return None;
    }
    let mut out = fixed.to_owned();
    let mut shown_idx = 0;
    let mut remaining_items = entries.iter().filter(|e| !e.is_header).count();
    for (i, entry) in entries.iter().enumerate() {
        let footer_reserve = if remaining_items > 0 { 64 } else { 0 };
        if out.len() + entry.text.len() + footer_reserve > limit {
            break;
        }
        out.push_str(&entry.text);
        if !entry.is_header {
            remaining_items -= 1;
        }
        shown_idx = i + 1;
    }

    if shown_idx < entries.len() {
        let rest = &entries[shown_idx..];
        let omitted = rest.iter().filter(|e| !e.is_header).count();
        if omitted > 0 {
            let first = rest.iter().map(|e| e.first_line).min().unwrap_or(1);
            let last = rest.iter().map(|e| e.last_line).max().unwrap_or(first);
            let tail = format!("  +{omitted} {more_label} {}\n", stdout_tag(first, last));
            if out.len() + tail.len() <= limit {
                out.push_str(&tail);
            } else {
                return None;
            }
        }
    }
    fit_smaller(out, raw_len, budget)
}

// ---------------------------------------------------------------------------
// Renderer B: Inverted / reverse trees (`cargo tree -i`, `cargo tree -d`, `pipdeptree -r`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReverseHop {
    section: Option<String>,
    label: String,
    /// Disambiguator for synthetic middle-elision hops (`… (+K hops)`) computed
    /// in O(1) from the prefix hash stack so two distinct deep middle paths never
    /// falsely merge while identical prefixes still group into one `SharedPrefix`.
    middle_hash: Option<u64>,
}

impl ReverseHop {
    fn display(&self) -> String {
        match &self.section {
            Some(sec) => format!("[{sec}] {}", self.label),
            None => self.label.clone(),
        }
    }
}

fn fnv1a_hop(section: Option<&str>, label: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    if let Some(s) = section {
        for &b in s.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h ^= 0xff;
    h = h.wrapping_mul(0x0100_0000_01b3);
    for &b in label.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[derive(Clone, Debug)]
struct ReverseChain {
    hops: Vec<ReverseHop>,
    first_line: usize,
    last_line: usize,
    count: usize,
}

#[derive(Clone, Debug)]
enum GroupedChain {
    Single {
        hops: Vec<ReverseHop>,
        count: usize,
        first_line: usize,
        last_line: usize,
    },
    /// `prefix -> {leaf1, leaf2, ...}`
    SharedPrefix {
        prefix: Vec<ReverseHop>,
        leaves: Vec<ReverseHop>,
        total_paths: usize,
        first_line: usize,
        last_line: usize,
    },
    /// `[section] {first1, first2, ...} -> suffix`
    SharedSuffix {
        section: Option<String>,
        firsts: Vec<String>,
        suffix: Vec<ReverseHop>,
        total_paths: usize,
        first_line: usize,
        last_line: usize,
    },
}

fn format_hop_chain(hops: &[ReverseHop], max_hops: usize) -> String {
    if hops.len() <= max_hops || max_hops < 8 {
        return hops
            .iter()
            .map(ReverseHop::display)
            .collect::<Vec<_>>()
            .join(" -> ");
    }
    let head = 6usize;
    let tail = 4usize;
    let omitted = hops.len() - head - tail;
    let mut parts: Vec<String> = Vec::with_capacity(head + tail + 1);
    parts.extend(hops[..head].iter().map(ReverseHop::display));
    parts.push(format!("… (+{omitted} hops)"));
    parts.extend(hops[hops.len() - tail..].iter().map(ReverseHop::display));
    parts.join(" -> ")
}

impl GroupedChain {
    fn first_line(&self) -> usize {
        match self {
            Self::Single { first_line, .. }
            | Self::SharedPrefix { first_line, .. }
            | Self::SharedSuffix { first_line, .. } => *first_line,
        }
    }

    fn last_line(&self) -> usize {
        match self {
            Self::Single { last_line, .. }
            | Self::SharedPrefix { last_line, .. }
            | Self::SharedSuffix { last_line, .. } => *last_line,
        }
    }

    fn render(&self, max_brace_items: Option<usize>) -> String {
        const MAX_INLINE_HOPS: usize = 32;
        match self {
            Self::Single {
                hops,
                count,
                first_line,
                last_line,
            } => {
                let path = format_hop_chain(hops, MAX_INLINE_HOPS);
                let mult = if *count > 1 {
                    format!(" (×{count})")
                } else {
                    String::new()
                };
                format!("  {path}{mult} {}\n", stdout_tag(*first_line, *last_line))
            }
            Self::SharedPrefix {
                prefix,
                leaves,
                total_paths,
                first_line,
                last_line,
            } => {
                let pref = format_hop_chain(prefix, MAX_INLINE_HOPS);
                let leaf_strs: Vec<String> = leaves.iter().map(ReverseHop::display).collect();
                let group = format_brace_list(&leaf_strs, max_brace_items, *total_paths);
                format!(
                    "  {pref} -> {group} {}\n",
                    stdout_tag(*first_line, *last_line)
                )
            }
            Self::SharedSuffix {
                section,
                firsts,
                suffix,
                total_paths,
                first_line,
                last_line,
            } => {
                let sec_prefix = match section {
                    Some(sec) => format!("[{sec}] "),
                    None => String::new(),
                };
                let group = format_brace_list(firsts, max_brace_items, *total_paths);
                let suf = format_hop_chain(suffix, MAX_INLINE_HOPS);
                format!(
                    "  {sec_prefix}{group} -> {suf} {}\n",
                    stdout_tag(*first_line, *last_line)
                )
            }
        }
    }
}

fn format_brace_list(items: &[String], max_items: Option<usize>, total_paths: usize) -> String {
    let cap = max_items.unwrap_or(items.len());
    let shown: Vec<&str> = items.iter().take(cap).map(String::as_str).collect();
    let count_note = if total_paths > items.len() {
        format!(" ({total_paths} paths)")
    } else if items.len() > cap {
        format!(" (+{} more)", items.len() - cap)
    } else {
        format!(" (×{})", items.len())
    };
    if items.len() > cap {
        format!("{{{}, +{} more}}", shown.join(", "), items.len() - cap)
    } else {
        format!("{{{}}}{count_note}", shown.join(", "))
    }
}

fn render_inverted_tree(tree: &ParsedTree, raw_len: usize, budget: usize) -> Option<String> {
    let unique_pkgs = collect_unique_packages(tree);
    let dups = collect_tree_duplicates(tree);

    // Group root blocks by `(name, version)` while preserving first-seen order
    // (real `cargo tree -i` can print multiple blocks for the same crate version).
    let mut target_order: Vec<(String, String)> = Vec::new();
    let mut target_roots: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for &r in &tree.roots {
        let n = &tree.nodes[r];
        let key = (n.name.clone(), n.version.clone());
        if !target_roots.contains_key(&key) {
            target_order.push(key.clone());
        }
        target_roots.entry(key).or_default().push(r);
    }

    let mut total_paths = 0usize;
    let mut per_target: Vec<(String, usize, usize, Vec<GroupedChain>)> = Vec::new();
    for key in &target_order {
        let r_list = &target_roots[key];
        let mut raw_chains: Vec<ReverseChain> = Vec::new();
        let mut first_line = usize::MAX;
        let mut last_line = 0usize;
        for &r in r_list {
            let rn = &tree.nodes[r];
            first_line = first_line.min(rn.line);
            last_line = last_line.max(rn.subtree_last_line);
            collect_reverse_chains(tree, r, &mut raw_chains);
        }
        total_paths += raw_chains.len();
        let grouped = group_reverse_chains(raw_chains);
        let label = format_pkg_ver(&key.0, &key.1, tree.style);
        per_target.push((label, first_line, last_line, grouped));
    }

    let header = if per_target.len() == 1 {
        format!(
            "{}: {} · {unique_pkgs} unique, {total_paths} reverse paths ({} lines, depth {})\n",
            tree.tool_label, per_target[0].0, tree.tree_lines, tree.max_depth
        )
    } else {
        format!(
            "{}: {} targets · {unique_pkgs} unique, {total_paths} reverse paths ({} lines, depth {})\n",
            tree.tool_label,
            per_target.len(),
            tree.tree_lines,
            tree.max_depth
        )
    };

    let problems_block = format_problems(&tree.problems);
    let dups_multi = format_duplicates_multiline(&dups);
    let dups_inline = format_duplicates_inline(&dups);

    // Tier 1: full grouped reverse chains (all branch names preserved).
    let entries_full = build_inverted_entries(&per_target, None);
    let mut tier1 = format!("{header}{problems_block}{dups_multi}");
    for e in &entries_full {
        tier1.push_str(&e.text);
    }
    if let Some(out) = fit_smaller(tier1, raw_len, budget) {
        return Some(out);
    }

    // Tier 2: compact inline duplicates + full grouped reverse chains.
    if !dups_inline.is_empty() {
        let mut tier2 = format!("{header}{problems_block}{dups_inline}");
        for e in &entries_full {
            tier2.push_str(&e.text);
        }
        if let Some(out) = fit_smaller(tier2, raw_len, budget) {
            return Some(out);
        }
    }

    // Never truncate reverse paths just to beat `raw_len` when raw already fits in `budget`.
    if budget >= raw_len {
        return None;
    }

    // Tier 3: compact inline duplicates + cap brace lists at 4 items.
    let entries_cap4 = build_inverted_entries(&per_target, Some(4));
    let mut tier3 = format!("{header}{problems_block}{dups_inline}");
    for e in &entries_cap4 {
        tier3.push_str(&e.text);
    }
    if let Some(out) = fit_smaller(tier3, raw_len, budget) {
        return Some(out);
    }

    // Tier 4: cap brace lists at 2 items and truncate tail paths with `[stdout:A-B]`.
    let entries_cap2 = build_inverted_entries(&per_target, Some(2));
    let fixed = format!("{header}{problems_block}{dups_inline}");
    fit_truncated_entries(
        &fixed,
        &entries_cap2,
        "more reverse path groups",
        raw_len,
        budget,
    )
}

fn build_inverted_entries(
    per_target: &[(String, usize, usize, Vec<GroupedChain>)],
    max_brace_items: Option<usize>,
) -> Vec<RenderedEntry> {
    let mut entries = Vec::new();
    for (label, first, last, chains) in per_target {
        entries.push(RenderedEntry {
            text: format!("{label} {}:\n", stdout_tag(*first, *last)),
            first_line: *first,
            last_line: *last,
            is_header: true,
        });
        for ch in chains {
            entries.push(RenderedEntry {
                text: ch.render(max_brace_items),
                first_line: ch.first_line(),
                last_line: ch.last_line(),
                is_header: false,
            });
        }
    }
    entries
}

/// Iteratively collect every root-to-leaf reverse dependency chain without
/// recursion, compacting chains deeper than 32 hops in O(1) per leaf so even
/// pathological 10,000-node deep fan-out trees stay strictly O(N).
fn collect_reverse_chains(tree: &ParsedTree, root_idx: usize, out: &mut Vec<ReverseChain>) {
    const MAX_STORED_HOPS: usize = 32;
    enum Step {
        Enter(usize),
        Exit,
    }
    let mut path_hops: Vec<ReverseHop> = Vec::new();
    let mut path_hashes: Vec<u64> = Vec::new();
    let mut path_line_minmax: Vec<(usize, usize)> = Vec::new();
    let mut work: Vec<Step> = tree.nodes[root_idx]
        .children
        .iter()
        .rev()
        .map(|&c| Step::Enter(c))
        .collect();

    while let Some(step) = work.pop() {
        match step {
            Step::Exit => {
                path_hops.pop();
                path_hashes.pop();
                path_line_minmax.pop();
            }
            Step::Enter(node_idx) => {
                let node = &tree.nodes[node_idx];
                let mut label = format_pkg_ver(&node.name, &node.version, tree.style);
                if node.deduped {
                    label.push_str(" (*)");
                }
                let hop_h = fnv1a_hop(node.section.as_deref(), &label);
                let prev_h = path_hashes.last().copied().unwrap_or(0xcbf2_9ce4_8422_2325);
                let next_h = prev_h
                    .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    .wrapping_add(hop_h);
                let (min_l, max_l) = match path_line_minmax.last().copied() {
                    Some((lo, hi)) => (lo.min(node.line), hi.max(node.line)),
                    None => (node.line, node.line),
                };
                path_hops.push(ReverseHop {
                    section: node.section.clone(),
                    label,
                    middle_hash: None,
                });
                path_hashes.push(next_h);
                path_line_minmax.push((min_l, max_l));

                if node.children.is_empty() {
                    let hops = if path_hops.len() <= MAX_STORED_HOPS {
                        path_hops.clone()
                    } else {
                        let len = path_hops.len();
                        let omitted = len - 10;
                        let mut compact = Vec::with_capacity(11);
                        compact.extend_from_slice(&path_hops[..6]);
                        compact.push(ReverseHop {
                            section: None,
                            label: format!("… (+{omitted} hops)"),
                            middle_hash: Some(path_hashes[len - 5]),
                        });
                        compact.extend_from_slice(&path_hops[len - 4..]);
                        compact
                    };
                    out.push(ReverseChain {
                        hops,
                        first_line: min_l,
                        last_line: max_l,
                        count: 1,
                    });
                    path_hops.pop();
                    path_hashes.pop();
                    path_line_minmax.pop();
                } else {
                    work.push(Step::Exit);
                    for &child in node.children.iter().rev() {
                        work.push(Step::Enter(child));
                    }
                }
            }
        }
    }
}

/// Deduplicate reverse chains in three O(N) semantic-preserving passes:
/// 1. Exact duplicate chains -> `×count` with merged `[stdout:first-last]`.
/// 2. Chains sharing identical prefix `hops[..len-1]` -> `prefix -> {leaf1, leaf2, ...}`.
/// 3. Remaining chains sharing identical `(first.section, hops[1..])` -> `{first1, first2, ...} -> suffix`.
fn group_reverse_chains(raw: Vec<ReverseChain>) -> Vec<GroupedChain> {
    // Pass 1: exact dedup preserving order of first appearance.
    let mut deduped: Vec<ReverseChain> = Vec::new();
    let mut exact_map: HashMap<Vec<ReverseHop>, usize> = HashMap::new();
    for ch in raw {
        if let Some(&pos) = exact_map.get(&ch.hops) {
            deduped[pos].count += ch.count;
            deduped[pos].first_line = deduped[pos].first_line.min(ch.first_line);
            deduped[pos].last_line = deduped[pos].last_line.max(ch.last_line);
        } else {
            exact_map.insert(ch.hops.clone(), deduped.len());
            deduped.push(ch);
        }
    }

    // Pass 2: bucket chains by prefix `hops[..len-1]` in a single O(N) pass.
    let mut prefix_buckets: HashMap<&[ReverseHop], Vec<usize>> = HashMap::new();
    for (idx, ch) in deduped.iter().enumerate() {
        if ch.hops.len() >= 2 {
            prefix_buckets
                .entry(&ch.hops[..ch.hops.len() - 1])
                .or_default()
                .push(idx);
        }
    }
    let mut prefix_emitted: HashSet<&[ReverseHop]> = HashSet::new();
    let mut after_prefix: Vec<GroupedChain> = Vec::new();
    let mut ungrouped_indices: Vec<usize> = Vec::new();

    for (idx, ch) in deduped.iter().enumerate() {
        if ch.hops.len() >= 2 {
            let key = &ch.hops[..ch.hops.len() - 1];
            if let Some(members) = prefix_buckets.get(key)
                && members.len() >= 2
            {
                if prefix_emitted.insert(key) {
                    let mut leaves = Vec::with_capacity(members.len());
                    let mut total_paths = 0usize;
                    let mut first_line = usize::MAX;
                    let mut last_line = 0usize;
                    for &midx in members {
                        let other = &deduped[midx];
                        leaves.push(other.hops[other.hops.len() - 1].clone());
                        total_paths += other.count;
                        first_line = first_line.min(other.first_line);
                        last_line = last_line.max(other.last_line);
                    }
                    after_prefix.push(GroupedChain::SharedPrefix {
                        prefix: key.to_vec(),
                        leaves,
                        total_paths,
                        first_line,
                        last_line,
                    });
                }
                continue;
            }
        }
        ungrouped_indices.push(idx);
    }

    // Pass 3: bucket remaining chains by `(first.section, hops[1..])` in a single O(N) pass.
    type SuffixKey<'a> = (Option<&'a str>, &'a [ReverseHop]);
    let mut suffix_buckets: HashMap<SuffixKey<'_>, Vec<usize>> = HashMap::new();
    for &idx in &ungrouped_indices {
        let ch = &deduped[idx];
        if ch.hops.len() >= 2 {
            let key = (ch.hops[0].section.as_deref(), &ch.hops[1..]);
            suffix_buckets.entry(key).or_default().push(idx);
        }
    }
    let mut suffix_emitted: HashSet<SuffixKey<'_>> = HashSet::new();
    let mut result = after_prefix;

    for &idx in &ungrouped_indices {
        let ch = &deduped[idx];
        if ch.hops.len() >= 2 {
            let key = (ch.hops[0].section.as_deref(), &ch.hops[1..]);
            if let Some(members) = suffix_buckets.get(&key)
                && members.len() >= 2
            {
                if suffix_emitted.insert(key) {
                    let mut firsts = Vec::with_capacity(members.len());
                    let mut total_paths = 0usize;
                    let mut first_line = usize::MAX;
                    let mut last_line = 0usize;
                    for &midx in members {
                        let other = &deduped[midx];
                        firsts.push(other.hops[0].label.clone());
                        total_paths += other.count;
                        first_line = first_line.min(other.first_line);
                        last_line = last_line.max(other.last_line);
                    }
                    result.push(GroupedChain::SharedSuffix {
                        section: key.0.map(str::to_owned),
                        firsts,
                        suffix: key.1.to_vec(),
                        total_paths,
                        first_line,
                        last_line,
                    });
                }
                continue;
            }
        }
        result.push(GroupedChain::Single {
            hops: ch.hops.clone(),
            count: ch.count,
            first_line: ch.first_line,
            last_line: ch.last_line,
        });
    }

    // Preserve natural stdout order by first_line.
    result.sort_by_key(GroupedChain::first_line);
    result
}

// ---------------------------------------------------------------------------
// Renderer C: `go mod graph`
// ---------------------------------------------------------------------------

fn render_go_graph(graph: &ParsedGoGraph, raw_len: usize, budget: usize) -> Option<String> {
    let mut unique_mods: HashSet<&str> = HashSet::new();
    let mut versioned_nodes: HashSet<(&str, &str)> = HashSet::new();
    let mut by_mod: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();

    type NodeKey<'a> = (&'a str, Option<&'a str>);
    let mut node_ids: HashMap<NodeKey<'_>, usize> = HashMap::new();
    let mut adj: Vec<Vec<usize>> = Vec::new();
    let mut in_parents: HashMap<NodeKey<'_>, (HashSet<NodeKey<'_>>, usize, usize)> = HashMap::new();

    fn intern<'a>(
        key: (&'a str, Option<&'a str>),
        node_ids: &mut HashMap<(&'a str, Option<&'a str>), usize>,
        adj: &mut Vec<Vec<usize>>,
    ) -> usize {
        if let Some(&id) = node_ids.get(&key) {
            return id;
        }
        let id = adj.len();
        node_ids.insert(key, id);
        adj.push(Vec::new());
        id
    }

    for e in &graph.edges {
        unique_mods.insert(e.parent_name.as_str());
        unique_mods.insert(e.child_name.as_str());
        // Go 1.21+ emits `go@1.xx` and `toolchain@go1.xx` pseudo-modules for each
        // dependency's minimum Go version; exclude them from duplicate-conflict noise.
        if let Some(pv) = e.parent_ver.as_deref() {
            versioned_nodes.insert((e.parent_name.as_str(), pv));
            if !matches!(e.parent_name.as_str(), "go" | "toolchain") {
                by_mod
                    .entry(e.parent_name.as_str())
                    .or_default()
                    .entry(pv)
                    .and_modify(|f| *f = (*f).min(e.line))
                    .or_insert(e.line);
            }
        }
        if let Some(cv) = e.child_ver.as_deref() {
            versioned_nodes.insert((e.child_name.as_str(), cv));
            if !matches!(e.child_name.as_str(), "go" | "toolchain") {
                by_mod
                    .entry(e.child_name.as_str())
                    .or_default()
                    .entry(cv)
                    .and_modify(|f| *f = (*f).min(e.line))
                    .or_insert(e.line);
            }
        }

        let pk = (e.parent_name.as_str(), e.parent_ver.as_deref());
        let ck = (e.child_name.as_str(), e.child_ver.as_deref());
        let pid = intern(pk, &mut node_ids, &mut adj);
        let cid = intern(ck, &mut node_ids, &mut adj);
        adj[pid].push(cid);
        let entry = in_parents
            .entry(ck)
            .or_insert_with(|| (HashSet::new(), e.line, e.line));
        entry.0.insert(pk);
        entry.1 = entry.1.min(e.line);
        entry.2 = entry.2.max(e.line);
    }

    // Multi-version modules.
    let mut dups: Vec<DuplicateEntry> = Vec::new();
    for (mod_name, vers) in by_mod {
        if vers.len() >= 2 {
            let mut list: Vec<(String, usize)> =
                vers.into_iter().map(|(v, l)| (v.to_owned(), l)).collect();
            list.sort_by(|(va, _), (vb, _)| version_cmp(va, vb));
            dups.push(DuplicateEntry {
                name: mod_name.to_owned(),
                versions: list,
            });
        }
    }

    // Root direct edges.
    let root_set: HashSet<&str> = graph.roots.iter().map(String::as_str).collect();
    let direct_edges: Vec<&GoEdge> = graph
        .edges
        .iter()
        .filter(|e| e.parent_ver.is_none() && root_set.contains(e.parent_name.as_str()))
        .collect();

    // Reachable transitive module count per direct edge target using reusable
    // generation-stamped integer BFS (zero per-edge HashSet allocations).
    let mut direct_entries: Vec<RenderedEntry> = Vec::new();
    if !direct_edges.is_empty() {
        let mut visited_stamp = vec![0u32; adj.len()];
        let mut stamp = 0u32;
        let mut queue: VecDeque<usize> = VecDeque::new();
        let mut reach_cache: HashMap<usize, usize> = HashMap::new();
        let first = direct_edges.first().map_or(1, |e| e.line);
        let last = direct_edges.last().map_or(first, |e| e.line);
        direct_entries.push(RenderedEntry {
            text: format!("direct dependencies ({}):\n", direct_edges.len()),
            first_line: first,
            last_line: last,
            is_header: true,
        });
        for e in &direct_edges {
            let start_key = (e.child_name.as_str(), e.child_ver.as_deref());
            let reach = if let Some(&start_id) = node_ids.get(&start_key) {
                if let Some(&cached) = reach_cache.get(&start_id) {
                    cached
                } else {
                    stamp = stamp.wrapping_add(1);
                    if stamp == 0 {
                        visited_stamp.fill(0);
                        stamp = 1;
                    }
                    let count =
                        bfs_reachable_count(&adj, start_id, &mut visited_stamp, stamp, &mut queue);
                    reach_cache.insert(start_id, count);
                    count
                }
            } else {
                0
            };
            let lbl = match &e.child_ver {
                Some(v) => format!("{}@{v}", e.child_name),
                None => e.child_name.clone(),
            };
            let reach_str = if reach > 0 {
                format!(" (+{reach} transitive)")
            } else {
                String::new()
            };
            direct_entries.push(RenderedEntry {
                text: format!("  {lbl}{reach_str} [stdout:{}]\n", e.line),
                first_line: e.line,
                last_line: e.line,
                is_header: false,
            });
        }
    }

    // Fan-in hubs (modules depended on by >= 2 distinct parent modules).
    let mut hubs: Vec<(String, usize, usize, usize)> = in_parents
        .into_iter()
        .filter(|(_, (parents, _, _))| parents.len() >= 2)
        .map(|((name, ver), (parents, first, last))| {
            let lbl = match ver {
                Some(v) => format!("{name}@{v}"),
                None => name.to_owned(),
            };
            (lbl, parents.len(), first, last)
        })
        .collect();
    hubs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let root_summary = match graph.roots.as_slice() {
        [] => "graph".to_owned(),
        [only] => only.clone(),
        many => format!("{} roots ({}, ...)", many.len(), many[0]),
    };
    let header = format!(
        "go mod graph: {root_summary} · {} unique modules ({} versions, {} edges)\n",
        unique_mods.len(),
        versioned_nodes.len(),
        graph.edges.len()
    );
    let problems_block = format_problems(&graph.problems);
    let dups_multi = format_duplicates_multiline(&dups);
    let dups_inline = format_duplicates_inline(&dups);

    let format_hubs = |limit: usize| -> String {
        if hubs.is_empty() || limit == 0 {
            return String::new();
        }
        let shown = hubs.len().min(limit);
        let mut s = format!("fan-in hubs ({} total, top {shown}):\n", hubs.len());
        for (lbl, deg, first, last) in hubs.iter().take(shown) {
            let _ = writeln!(
                s,
                "  {lbl} ({deg} dependents) {}",
                stdout_tag(*first, *last)
            );
        }
        s
    };

    // Tier 1: full (header + problems + multiline dups + all direct deps + top 8 hubs).
    let mut tier1 = format!("{header}{problems_block}{dups_multi}");
    for e in &direct_entries {
        tier1.push_str(&e.text);
    }
    tier1.push_str(&format_hubs(8));
    if let Some(out) = fit_smaller(tier1, raw_len, budget) {
        return Some(out);
    }

    // Tier 2: compact inline dups + all direct deps + top 4 hubs.
    let mut tier2 = format!("{header}{problems_block}{dups_inline}");
    for e in &direct_entries {
        tier2.push_str(&e.text);
    }
    tier2.push_str(&format_hubs(4));
    if let Some(out) = fit_smaller(tier2, raw_len, budget) {
        return Some(out);
    }

    // Never drop direct dependencies just to beat `raw_len` when raw already fits in `budget`.
    if budget >= raw_len {
        return None;
    }

    // Tier 3: compact inline dups + truncated direct deps + top 3 hubs (or without hubs).
    let hubs_top3 = format_hubs(3);
    let fixed_with_hubs = format!("{header}{problems_block}{dups_inline}{hubs_top3}");
    if let Some(out) = fit_truncated_entries(
        &fixed_with_hubs,
        &direct_entries,
        "more direct dependencies",
        raw_len,
        budget,
    ) {
        return Some(out);
    }

    let fixed_no_hubs = format!("{header}{problems_block}{dups_inline}");
    fit_truncated_entries(
        &fixed_no_hubs,
        &direct_entries,
        "more direct dependencies",
        raw_len,
        budget,
    )
}

fn bfs_reachable_count(
    adj: &[Vec<usize>],
    start: usize,
    visited_stamp: &mut [u32],
    stamp: u32,
    queue: &mut VecDeque<usize>,
) -> usize {
    queue.clear();
    visited_stamp[start] = stamp;
    queue.push_back(start);
    let mut count = 0usize;
    while let Some(curr) = queue.pop_front() {
        for &next in &adj[curr] {
            if visited_stamp[next] != stamp {
                visited_stamp[next] = stamp;
                count += 1;
                queue.push_back(next);
            }
        }
    }
    count
}

// ---------------------------------------------------------------------------
// Renderer D: `dotnet list [<PROJ>] package`
// ---------------------------------------------------------------------------

fn dotnet_severity_rank(sev: &str) -> u8 {
    match sev.to_ascii_lowercase().as_str() {
        "critical" => 0,
        "high" => 1,
        "moderate" | "medium" => 2,
        "low" => 3,
        _ => 4,
    }
}

fn collect_dotnet_duplicates(parsed: &ParsedDotnetPackages) -> Vec<DuplicateEntry> {
    let mut by_pkg: BTreeMap<String, (String, BTreeMap<String, usize>)> = BTreeMap::new();
    for proj in &parsed.projects {
        for fw in &proj.frameworks {
            for row in fw.top_level.iter().chain(&fw.transitive) {
                if row.resolved.is_empty() {
                    continue;
                }
                let key = row.name.to_ascii_lowercase();
                let entry = by_pkg
                    .entry(key)
                    .or_insert_with(|| (row.name.clone(), BTreeMap::new()));
                entry
                    .1
                    .entry(row.resolved.clone())
                    .and_modify(|first| *first = (*first).min(row.line))
                    .or_insert(row.line);
            }
        }
    }
    let mut dups = Vec::new();
    for (_key, (display_name, vers)) in by_pkg {
        if vers.len() >= 2 {
            let mut list: Vec<(String, usize)> = vers.into_iter().collect();
            list.sort_by(|(va, _), (vb, _)| version_cmp(va, vb));
            dups.push(DuplicateEntry {
                name: display_name,
                versions: list,
            });
        }
    }
    dups
}

fn format_dotnet_transitive_groups(rows: &[DotnetPkgRow]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let first_all = rows.iter().map(|r| r.line).min().unwrap_or(1);
    let last_all = rows.iter().map(|r| r.line).max().unwrap_or(first_all);

    struct PrefixGroup<'a> {
        prefix: &'a str,
        count: usize,
        first_line: usize,
        last_line: usize,
        sample_name: &'a str,
        sample_ver: &'a str,
    }

    let mut groups: HashMap<&str, PrefixGroup<'_>> = HashMap::new();
    let mut no_dot_singletons: Vec<&DotnetPkgRow> = Vec::new();
    for row in rows {
        if let Some((prefix, _)) = row.name.split_once('.') {
            groups
                .entry(prefix)
                .and_modify(|g| {
                    g.count += 1;
                    g.first_line = g.first_line.min(row.line);
                    g.last_line = g.last_line.max(row.line);
                })
                .or_insert(PrefixGroup {
                    prefix,
                    count: 1,
                    first_line: row.line,
                    last_line: row.line,
                    sample_name: row.name.as_str(),
                    sample_ver: row.resolved.as_str(),
                });
        } else {
            no_dot_singletons.push(row);
        }
    }

    let mut multi: Vec<PrefixGroup<'_>> = Vec::new();
    let mut singles: Vec<(&str, &str, usize)> = no_dot_singletons
        .into_iter()
        .map(|r| (r.name.as_str(), r.resolved.as_str(), r.line))
        .collect();
    for (_, g) in groups {
        if g.count >= 2 {
            multi.push(g);
        } else {
            singles.push((g.sample_name, g.sample_ver, g.first_line));
        }
    }
    multi.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.first_line.cmp(&b.first_line))
            .then_with(|| a.prefix.cmp(b.prefix))
    });
    singles.sort_by_key(|&(_, _, line)| line);

    let mut parts: Vec<String> = Vec::new();
    for g in multi {
        parts.push(format!(
            "{}.* ×{} {}",
            g.prefix,
            g.count,
            stdout_tag(g.first_line, g.last_line)
        ));
    }
    if singles.len() <= 3 {
        for (name, ver, line) in singles {
            parts.push(format!("{name} {ver} [stdout:{line}]"));
        }
    } else if !singles.is_empty() {
        let s_first = singles.first().map_or(first_all, |s| s.2);
        let s_last = singles.last().map_or(last_all, |s| s.2);
        parts.push(format!(
            "+{} other {}",
            singles.len(),
            stdout_tag(s_first, s_last)
        ));
    }

    format!(
        "  transitive ({}) {}: {}\n",
        rows.len(),
        stdout_tag(first_all, last_all),
        parts.join(", ")
    )
}

fn render_dotnet_packages(
    parsed: &ParsedDotnetPackages,
    raw_len: usize,
    budget: usize,
) -> Option<String> {
    let mut top_total = 0usize;
    let mut trans_total = 0usize;
    let mut empty_projects = 0usize;
    let mut total_frameworks = 0usize;

    let mut vuln_rows: Vec<(&str, &str, &DotnetPkgRow)> = Vec::new();
    let mut dep_rows: Vec<(&str, &str, &DotnetPkgRow)> = Vec::new();
    let mut out_rows: Vec<(&str, &str, &DotnetPkgRow)> = Vec::new();

    for proj in &parsed.projects {
        if proj.frameworks.is_empty() {
            empty_projects += 1;
            continue;
        }
        for fw in &proj.frameworks {
            total_frameworks += 1;
            top_total += fw.top_level.len();
            trans_total += fw.transitive.len();
            for row in fw.top_level.iter().chain(&fw.transitive) {
                match row.kind {
                    DotnetSectionKind::Vulnerable => {
                        vuln_rows.push((proj.name.as_str(), fw.name.as_str(), row));
                    }
                    DotnetSectionKind::Deprecated => {
                        dep_rows.push((proj.name.as_str(), fw.name.as_str(), row));
                    }
                    DotnetSectionKind::Outdated => {
                        out_rows.push((proj.name.as_str(), fw.name.as_str(), row));
                    }
                    DotnetSectionKind::Standard => {}
                }
            }
        }
    }

    vuln_rows.sort_by(|(_, _, a), (_, _, b)| {
        let ra = dotnet_severity_rank(a.severity.as_deref().unwrap_or(""));
        let rb = dotnet_severity_rank(b.severity.as_deref().unwrap_or(""));
        ra.cmp(&rb).then_with(|| a.line.cmp(&b.line))
    });

    let multi_scope = parsed.projects.len() > 1 || total_frameworks > 1;
    let dups = collect_dotnet_duplicates(parsed);

    // Header summary.
    let mut counts: Vec<String> = Vec::new();
    if top_total > 0 {
        counts.push(format!("{top_total} top-level"));
    }
    if trans_total > 0 {
        counts.push(format!("{trans_total} transitive"));
    }
    let mut alerts: Vec<String> = Vec::new();
    if !vuln_rows.is_empty() {
        alerts.push(format!("{} vulnerable", vuln_rows.len()));
    }
    if !dep_rows.is_empty() {
        alerts.push(format!("{} deprecated", dep_rows.len()));
    }
    if !out_rows.is_empty() {
        alerts.push(format!("{} outdated", out_rows.len()));
    }
    let subject = if parsed.projects.len() == 1 && parsed.projects[0].frameworks.len() == 1 {
        format!(
            "Project '{}' [{}]",
            parsed.projects[0].name, parsed.projects[0].frameworks[0].name
        )
    } else if parsed.projects.len() == 1 {
        format!(
            "Project '{}' ({} frameworks)",
            parsed.projects[0].name,
            parsed.projects[0].frameworks.len()
        )
    } else {
        let empty_note = if empty_projects > 0 {
            format!(" ({empty_projects} empty)")
        } else {
            String::new()
        };
        format!("{} projects{empty_note}", parsed.projects.len())
    };
    let mut meta = counts.join(", ");
    if !alerts.is_empty() {
        if !meta.is_empty() {
            meta.push_str(" · ");
        }
        meta.push_str(&alerts.join(", "));
    }
    let header = if meta.is_empty() {
        format!(
            "dotnet list package: {subject} ({} lines)\n",
            parsed.total_lines
        )
    } else {
        format!(
            "dotnet list package: {subject} · {meta} ({} lines)\n",
            parsed.total_lines
        )
    };

    let problems_block = format_problems(&parsed.problems);

    // Pinned vulnerable rows (100% preserved first with severity, advisory URL, [stdout:N]).
    let mut vuln_block = String::new();
    if !vuln_rows.is_empty() {
        let _ = writeln!(vuln_block, "vulnerable ({}):", vuln_rows.len());
        for (proj, tfm, row) in &vuln_rows {
            let sev = row.severity.as_deref().unwrap_or("Unknown");
            let scope = if multi_scope {
                format!("{proj} [{tfm}] ")
            } else {
                String::new()
            };
            let tier_note = if row.tier == DotnetTableTier::Transitive {
                " (transitive)"
            } else {
                ""
            };
            let adv = match &row.advisory_url {
                Some(url) => format!(" — {url}"),
                None => String::new(),
            };
            let _ = writeln!(
                vuln_block,
                "  [{sev}] {scope}{} {}{tier_note}{adv} [stdout:{}]",
                row.name, row.resolved, row.line
            );
        }
    }

    // Pinned deprecated rows (100% preserved first with reason/alternative + [stdout:N]).
    let mut dep_block = String::new();
    if !dep_rows.is_empty() {
        let _ = writeln!(dep_block, "deprecated ({}):", dep_rows.len());
        for (proj, tfm, row) in &dep_rows {
            let scope = if multi_scope {
                format!("{proj} [{tfm}] ")
            } else {
                String::new()
            };
            let tier_note = if row.tier == DotnetTableTier::Transitive {
                " (transitive)"
            } else {
                ""
            };
            let reason = match (&row.deprecation_reason, &row.alternative) {
                (Some(r), Some(a)) => format!(" — {r} -> {a}"),
                (Some(r), None) => format!(" — {r}"),
                (None, Some(a)) => format!(" -> {a}"),
                (None, None) => String::new(),
            };
            let _ = writeln!(
                dep_block,
                "  {scope}{} {}{tier_note}{reason} [stdout:{}]",
                row.name, row.resolved, row.line
            );
        }
    }

    // Pinned outdated rows (`Resolved -> Latest` + [stdout:N]).
    let mut out_entries: Vec<RenderedEntry> = Vec::new();
    if !out_rows.is_empty() {
        let first = out_rows.iter().map(|(_, _, r)| r.line).min().unwrap_or(1);
        let last = out_rows
            .iter()
            .map(|(_, _, r)| r.line)
            .max()
            .unwrap_or(first);
        out_entries.push(RenderedEntry {
            text: format!("outdated ({}):\n", out_rows.len()),
            first_line: first,
            last_line: last,
            is_header: true,
        });
        for (proj, tfm, row) in &out_rows {
            let scope = if multi_scope {
                format!("{proj} [{tfm}] ")
            } else {
                String::new()
            };
            let tier_note = if row.tier == DotnetTableTier::Transitive {
                " (transitive)"
            } else {
                ""
            };
            let latest = row.latest.as_deref().unwrap_or("?");
            out_entries.push(RenderedEntry {
                text: format!(
                    "  {scope}{} {} -> {latest}{tier_note} [stdout:{}]\n",
                    row.name, row.resolved, row.line
                ),
                first_line: row.line,
                last_line: row.line,
                is_header: false,
            });
        }
    }

    let dups_multi = format_duplicates_multiline(&dups);
    let dups_inline = format_duplicates_inline(&dups);

    // Per-project & per-TFM standard listing entries.
    let mut project_entries: Vec<RenderedEntry> = Vec::new();
    for proj in &parsed.projects {
        if proj.frameworks.is_empty() {
            if let Some(note) = &proj.empty_note {
                project_entries.push(RenderedEntry {
                    text: format!(
                        "Project '{}': {note} {}\n",
                        proj.name,
                        stdout_tag(proj.first_line, proj.last_line)
                    ),
                    first_line: proj.first_line,
                    last_line: proj.last_line,
                    is_header: false,
                });
            }
            continue;
        }
        for fw in &proj.frameworks {
            let std_top: Vec<&DotnetPkgRow> = fw
                .top_level
                .iter()
                .filter(|r| r.kind == DotnetSectionKind::Standard)
                .collect();
            let std_trans: Vec<DotnetPkgRow> = fw
                .transitive
                .iter()
                .filter(|r| r.kind == DotnetSectionKind::Standard)
                .cloned()
                .collect();
            let non_std_count = (fw.top_level.len() + fw.transitive.len())
                .saturating_sub(std_top.len() + std_trans.len());

            if std_top.is_empty() && std_trans.is_empty() {
                if non_std_count > 0 {
                    project_entries.push(RenderedEntry {
                        text: format!(
                            "Project '{}' [{}]: {} top-level, {} transitive flagged {}\n",
                            proj.name,
                            fw.name,
                            fw.top_level.len(),
                            fw.transitive.len(),
                            stdout_tag(fw.first_line, fw.last_line)
                        ),
                        first_line: fw.first_line,
                        last_line: fw.last_line,
                        is_header: false,
                    });
                }
                continue;
            }

            project_entries.push(RenderedEntry {
                text: format!(
                    "Project '{}' [{}] {}:\n",
                    proj.name,
                    fw.name,
                    stdout_tag(fw.first_line, fw.last_line)
                ),
                first_line: fw.first_line,
                last_line: fw.last_line,
                is_header: true,
            });
            if !std_top.is_empty() {
                let first = std_top
                    .iter()
                    .map(|r| r.line)
                    .min()
                    .unwrap_or(fw.first_line);
                let last = std_top.iter().map(|r| r.line).max().unwrap_or(first);
                project_entries.push(RenderedEntry {
                    text: format!("  top-level ({}):\n", std_top.len()),
                    first_line: first,
                    last_line: last,
                    is_header: true,
                });
                for row in std_top {
                    let req_note = match &row.requested {
                        Some(req) if req != &row.resolved => format!(" (req {req})"),
                        _ => String::new(),
                    };
                    let auto_note = if row.auto_referenced { " (A)" } else { "" };
                    project_entries.push(RenderedEntry {
                        text: format!(
                            "    {} {}{req_note}{auto_note} [stdout:{}]\n",
                            row.name, row.resolved, row.line
                        ),
                        first_line: row.line,
                        last_line: row.line,
                        is_header: false,
                    });
                }
            }
            if !std_trans.is_empty() {
                let t_first = std_trans
                    .iter()
                    .map(|r| r.line)
                    .min()
                    .unwrap_or(fw.first_line);
                let t_last = std_trans.iter().map(|r| r.line).max().unwrap_or(t_first);
                project_entries.push(RenderedEntry {
                    text: format_dotnet_transitive_groups(&std_trans),
                    first_line: t_first,
                    last_line: t_last,
                    is_header: false,
                });
            }
        }
    }

    // Tier 1: full report (header + problems + pinned alerts + multiline dups + project breakdown).
    let mut tier1 = format!("{header}{problems_block}{vuln_block}{dep_block}");
    for e in &out_entries {
        tier1.push_str(&e.text);
    }
    tier1.push_str(&dups_multi);
    for e in &project_entries {
        tier1.push_str(&e.text);
    }
    if let Some(out) = fit_smaller(tier1, raw_len, budget) {
        return Some(out);
    }

    // Tier 2: compact inline duplicates.
    if !dups_inline.is_empty() {
        let mut tier2 = format!("{header}{problems_block}{vuln_block}{dep_block}");
        for e in &out_entries {
            tier2.push_str(&e.text);
        }
        tier2.push_str(&dups_inline);
        for e in &project_entries {
            tier2.push_str(&e.text);
        }
        if let Some(out) = fit_smaller(tier2, raw_len, budget) {
            return Some(out);
        }
    }

    // Never truncate entries just to beat `raw_len` when raw already fits in `budget`.
    if budget >= raw_len {
        return None;
    }

    // Tier 3: pin header + 100% problems + 100% vulnerable + 100% deprecated + inline dups,
    // and truncate remaining outdated/project entries with exact `[stdout:A-B]`.
    let fixed = format!("{header}{problems_block}{vuln_block}{dep_block}{dups_inline}");
    let mut combined: Vec<RenderedEntry> =
        Vec::with_capacity(out_entries.len() + project_entries.len());
    combined.extend(out_entries);
    combined.extend(project_entries);
    fit_truncated_entries(&fixed, &combined, "more entries", raw_len, budget)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn s_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Build a realistic 340+ line `cargo tree` output with `[build-dependencies]`,
    /// `[dev-dependencies]`, `(proc-macro)`, `(*)`, and 3 multi-version duplicates
    /// (`syn`, `windows-sys`, `bitflags`).
    fn build_large_cargo_tree() -> String {
        let mut lines: Vec<String> = vec![
            "enterprise-api v0.4.2 (/home/dev/workspace/enterprise-api)".into(),
            "├── anyhow v1.0.89".into(),
            // serde subtree
            "├── serde v1.0.215".into(),
            "│   └── serde_derive v1.0.215 (proc-macro)".into(),
            "│       ├── proc-macro2 v1.0.89".into(),
            "│       │   └── unicode-ident v1.0.13".into(),
            "│       ├── quote v1.0.37".into(),
            "│       │   └── proc-macro2 v1.0.89 (*)".into(),
            "│       └── syn v2.0.87".into(),
            "│           ├── proc-macro2 v1.0.89 (*)".into(),
            "│           ├── quote v1.0.37 (*)".into(),
            "│           └── unicode-ident v1.0.13 (*)".into(),
            // legacy-macro pulling syn v1.0.109 (duplicate #1!)
            "├── legacy-macro v0.3.1 (proc-macro)".into(),
            "│   ├── proc-macro2 v1.0.89 (*)".into(),
            "│   ├── quote v1.0.37 (*)".into(),
            "│   └── syn v1.0.109".into(),
            "│       ├── proc-macro2 v1.0.89 (*)".into(),
            "│       ├── quote v1.0.37 (*)".into(),
            "│       └── unicode-ident v1.0.13 (*)".into(),
            // clap pulling bitflags v1.3.2 (duplicate #2!)
            "├── clap v3.2.25".into(),
            "│   ├── bitflags v1.3.2".into(),
            "│   ├── clap_lex v0.2.4".into(),
            "│   │   └── os_str_bytes v6.6.1".into(),
            "│   ├── indexmap v1.9.3".into(),
            "│   │   ├── hashbrown v0.12.3".into(),
            "│   │   [build-dependencies]".into(),
            "│   │   └── autocfg v1.4.0".into(),
            "│   └── textwrap v0.16.1".into(),
            // tokio pulling windows-sys v0.52.0 & bitflags v2.6.0
            "├── tokio v1.40.0".into(),
            "│   ├── bytes v1.7.2".into(),
            "│   ├── mio v1.0.2".into(),
            "│   │   ├── libc v0.2.159".into(),
            "│   │   └── windows-sys v0.52.0".into(),
            "│   │       └── windows-targets v0.52.6".into(),
            "│   ├── parking_lot v0.12.3".into(),
            "│   │   ├── lock_api v0.4.12".into(),
            "│   │   │   └── scopeguard v1.2.0".into(),
            "│   │   └── parking_lot_core v0.9.10".into(),
            "│   │       ├── cfg-if v1.0.0".into(),
            "│   │       ├── libc v0.2.159 (*)".into(),
            "│   │       └── smallvec v1.13.2".into(),
            "│   ├── pin-project-lite v0.2.14".into(),
            "│   ├── socket2 v0.5.7".into(),
            "│   │   ├── libc v0.2.159 (*)".into(),
            "│   │   └── windows-sys v0.52.0 (*)".into(),
            "│   └── tokio-macros v2.4.0 (proc-macro)".into(),
            "│       ├── proc-macro2 v1.0.89 (*)".into(),
            "│       ├── quote v1.0.37 (*)".into(),
            "│       └── syn v2.0.87 (*)".into(),
            // reqwest pulling windows-sys v0.48.0 (duplicate #3!) and big transitive graph
            "├── reqwest v0.12.8".into(),
            "│   ├── bytes v1.7.2 (*)".into(),
            "│   ├── futures-core v0.3.31".into(),
            "│   ├── futures-util v0.3.31".into(),
            "│   │   ├── futures-core v0.3.31 (*)".into(),
            "│   │   ├── futures-task v0.3.31".into(),
            "│   │   ├── pin-project-lite v0.2.14 (*)".into(),
            "│   │   └── pin-utils v0.1.0".into(),
            "│   ├── http v1.1.0".into(),
            "│   │   ├── bytes v1.7.2 (*)".into(),
            "│   │   ├── fnv v1.0.7".into(),
            "│   │   └── itoa v1.0.11".into(),
            "│   ├── hyper v1.4.1".into(),
            "│   │   ├── bytes v1.7.2 (*)".into(),
            "│   │   ├── futures-channel v0.3.31".into(),
            "│   │   │   └── futures-core v0.3.31 (*)".into(),
            "│   │   ├── http v1.1.0 (*)".into(),
            "│   │   ├── http-body v1.0.1".into(),
            "│   │   │   ├── bytes v1.7.2 (*)".into(),
            "│   │   │   └── http v1.1.0 (*)".into(),
            "│   │   ├── httparse v1.9.5".into(),
            "│   │   ├── itoa v1.0.11 (*)".into(),
            "│   │   ├── pin-project-lite v0.2.14 (*)".into(),
            "│   │   ├── smallvec v1.13.2 (*)".into(),
            "│   │   └── tokio v1.40.0 (*)".into(),
            "│   ├── rustls v0.23.14".into(),
            "│   │   ├── once_cell v1.20.2".into(),
            "│   │   ├── ring v0.17.8".into(),
            "│   │   │   ├── cfg-if v1.0.0 (*)".into(),
            "│   │   │   ├── getrandom v0.2.15".into(),
            "│   │   │   │   ├── cfg-if v1.0.0 (*)".into(),
            "│   │   │   │   └── libc v0.2.159 (*)".into(),
            "│   │   │   ├── spin v0.9.8".into(),
            "│   │   │   ├── untrusted v0.9.0".into(),
            "│   │   │   [build-dependencies]".into(),
            "│   │   │   └── cc v1.1.30".into(),
            "│   │   ├── rustls-pki-types v1.9.0".into(),
            "│   │   ├── rustls-webpki v0.102.8".into(),
            "│   │   │   ├── ring v0.17.8 (*)".into(),
            "│   │   │   ├── rustls-pki-types v1.9.0 (*)".into(),
            "│   │   │   └── untrusted v0.9.0 (*)".into(),
            "│   │   ├── subtle v2.6.1".into(),
            "│   │   └── zeroize v1.8.1".into(),
            "│   ├── serde v1.0.215 (*)".into(),
            "│   ├── serde_json v1.0.128".into(),
            "│   │   ├── itoa v1.0.11 (*)".into(),
            "│   │   ├── memchr v2.7.4".into(),
            "│   │   ├── ryu v1.0.18".into(),
            "│   │   └── serde v1.0.215 (*)".into(),
            "│   ├── tokio v1.40.0 (*)".into(),
            "│   ├── tower v0.5.1".into(),
            "│   │   ├── futures-core v0.3.31 (*)".into(),
            "│   │   ├── futures-util v0.3.31 (*)".into(),
            "│   │   ├── pin-project-lite v0.2.14 (*)".into(),
            "│   │   ├── sync_wrapper v1.0.1".into(),
            "│   │   ├── tokio v1.40.0 (*)".into(),
            "│   │   └── tower-layer v0.3.3".into(),
            "│   ├── url v2.5.2".into(),
            "│   │   ├── form_urlencoded v1.2.1".into(),
            "│   │   │   └── percent-encoding v2.3.1".into(),
            "│   │   ├── idna v0.5.0".into(),
            "│   │   │   ├── unicode-bidi v0.3.17".into(),
            "│   │   │   └── unicode-normalization v0.1.24".into(),
            "│   │   │       └── tinyvec v1.8.0".into(),
            "│   │   │           └── tinyvec_macros v0.1.1".into(),
            "│   │   └── percent-encoding v2.3.1 (*)".into(),
            "│   └── windows-sys v0.48.0".into(),
            "│       └── windows-targets v0.48.5".into(),
        ];
        // Add 20 realistic grammar/plugin crates with repeated deep diamond subtrees to reach 340+ lines
        for i in 1..=20 {
            let connector = if i == 20 { "└──" } else { "├──" };
            let bar = if i == 20 { " " } else { "│" };
            lines.push(format!("{connector} plugin-mod-{i:02} v0.8.{i}"));
            lines.push(format!("{bar}   ├── serde v1.0.215 (*)"));
            lines.push(format!("{bar}   ├── serde_json v1.0.128 (*)"));
            lines.push(format!("{bar}   ├── thiserror v1.0.64"));
            lines.push(format!(
                "{bar}   │   └── thiserror-impl v1.0.64 (proc-macro)"
            ));
            lines.push(format!("{bar}   │       ├── proc-macro2 v1.0.89 (*)"));
            lines.push(format!("{bar}   │       ├── quote v1.0.37 (*)"));
            lines.push(format!("{bar}   │       └── syn v2.0.87 (*)"));
            lines.push(format!("{bar}   ├── tracing v0.1.40"));
            lines.push(format!("{bar}   │   ├── pin-project-lite v0.2.14 (*)"));
            lines.push(format!("{bar}   │   └── tracing-core v0.1.32"));
            lines.push(format!("{bar}   └── plugin-helper-{i:02} v0.1.0"));
            lines.push(format!("{bar}       [build-dependencies]"));
            lines.push(format!("{bar}       └── cc v1.1.30 (*)"));
        }
        lines.push("[build-dependencies]".into());
        lines.push("└── cc v1.1.30 (*)".into());
        lines.push("[dev-dependencies]".into());
        lines.push("├── tempfile v3.13.0".into());
        lines.push("│   ├── cfg-if v1.0.0 (*)".into());
        lines.push("│   ├── fastrand v2.1.1".into());
        lines.push("│   ├── once_cell v1.20.2 (*)".into());
        lines.push("│   └── rustix v0.38.37".into());
        lines.push("│       ├── bitflags v2.6.0".into());
        lines.push("│       ├── errno v0.3.9".into());
        lines.push("│       │   └── libc v0.2.159 (*)".into());
        lines.push("│       └── linux-raw-sys v0.4.14".into());
        lines.push("└── insta v1.40.0".into());
        lines.push("    ├── console v0.15.8".into());
        lines.push("    │   ├── libc v0.2.159 (*)".into());
        lines.push("    │   └── once_cell v1.20.2 (*)".into());
        lines.push("    ├── linked-hash-map v0.5.6".into());
        lines.push("    └── similar v2.6.0".into());

        lines.join("\n") + "\n"
    }

    #[test]
    fn cargo_tree_large_forward_compacts_over_85_percent_with_exact_dups_and_pointers() {
        let raw = build_large_cargo_tree();
        let line_count = raw.lines().count();
        assert!(line_count >= 350, "expected >=350 lines, got {line_count}");

        let out = format("cargo", &s_args(&["tree"]), &raw, 8_000).expect("should format");
        let reduction = 100.0 * (1.0 - (out.len() as f64 / raw.len() as f64));
        assert!(
            reduction > 85.0,
            "expected >85% reduction, got {reduction:.1}% ({} -> {} bytes)\n{out}",
            raw.len(),
            out.len()
        );
        assert!(out.len() < raw.len());
        assert!(out.len() <= 8_000);

        // Verify header has root & stats.
        assert!(out.contains("cargo tree: enterprise-api v0.4.2"));
        assert!(out.contains("deduped"));

        // Verify ALL 4 multi-version duplicates + exact first-seen line numbers!
        let find_line = |needle: &str| {
            raw.lines()
                .enumerate()
                .find(|(_, l)| l.contains(needle))
                .map(|(i, _)| i + 1)
                .unwrap()
        };
        let syn1 = find_line("syn v1.0.109");
        let syn2 = find_line("syn v2.0.87");
        let win48 = find_line("windows-sys v0.48.0");
        let win52 = find_line("windows-sys v0.52.0");
        let wt48 = find_line("windows-targets v0.48.5");
        let wt52 = find_line("windows-targets v0.52.6");
        let bf1 = find_line("bitflags v1.3.2");
        let bf2 = find_line("bitflags v2.6.0");

        assert!(out.contains("duplicates (4):"), "{out}");
        assert!(
            out.contains(&format!(
                "syn (v1.0.109 [stdout:{syn1}], v2.0.87 [stdout:{syn2}])"
            )),
            "missing syn duplicate with exact lines:\n{out}"
        );
        assert!(
            out.contains(&format!(
                "windows-sys (v0.48.0 [stdout:{win48}], v0.52.0 [stdout:{win52}])"
            )),
            "missing windows-sys duplicate:\n{out}"
        );
        assert!(
            out.contains(&format!(
                "windows-targets (v0.48.5 [stdout:{wt48}], v0.52.6 [stdout:{wt52}])"
            )),
            "missing windows-targets duplicate:\n{out}"
        );
        assert!(
            out.contains(&format!(
                "bitflags (v1.3.2 [stdout:{bf1}], v2.6.0 [stdout:{bf2}])"
            )),
            "missing bitflags duplicate:\n{out}"
        );

        // Verify exact `[stdout:A-B]` span for serde (lines 3..12) and leaf anyhow (line 2).
        assert!(out.contains("anyhow v1.0.89 [stdout:2]"), "{out}");
        assert!(
            out.contains("serde v1.0.215 (+5 transitive) [stdout:3-12]"),
            "{out}"
        );
        // Verify sections `[build]` and `[dev]` are preserved on direct deps.
        assert!(out.contains("cc v1.1.30 [build] (*)"), "{out}");
        assert!(
            out.contains("tempfile v3.13.0 [dev] (+8 transitive)"),
            "{out}"
        );
        assert!(out.contains("insta v1.40.0 [dev] (+5 transitive)"), "{out}");
    }

    #[test]
    fn cargo_tree_ascii_charset_works() {
        let raw = "\
my-app v0.1.0 (/ws/my-app)
|-- anyhow v1.0.89
|-- serde v1.0.215
|   `-- serde_derive v1.0.215 (proc-macro)
|       |-- proc-macro2 v1.0.89
|       |   `-- unicode-ident v1.0.13
|       |-- quote v1.0.37
|       |   \\-- proc-macro2 v1.0.89 (*)
|       `-- syn v2.0.87
|           |-- proc-macro2 v1.0.89 (*)
|           |-- quote v1.0.37 (*)
|           `-- unicode-ident v1.0.13 (*)
`-- tokio v1.40.0
    |-- bytes v1.7.2
    |-- mio v1.0.2
    |   `-- libc v0.2.159
    `-- pin-project-lite v0.2.14
[dev-dependencies]
\\-- tempfile v3.13.0
    |-- cfg-if v1.0.0
    `-- fastrand v2.1.1
";
        let out = format("cargo", &s_args(&["tree", "--charset", "ascii"]), raw, 4000)
            .expect("ascii cargo tree should format");
        assert!(out.len() < raw.len());
        assert!(
            out.contains("serde v1.0.215 (+5 transitive) [stdout:3-12]"),
            "{out}"
        );
        assert!(
            out.contains("tokio v1.40.0 (+4 transitive) [stdout:13-17]"),
            "{out}"
        );
        assert!(
            out.contains("tempfile v3.13.0 [dev] (+2 transitive) [stdout:19-21]"),
            "{out}"
        );
    }

    #[test]
    fn cargo_tree_inverted_preserves_full_reverse_paths_and_deduplicates_branches() {
        let raw = "\
syn v2.0.87
├── serde_derive v1.0.215 (proc-macro)
│   └── serde v1.0.215
│       ├── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
│       ├── cli-tool v0.1.0 (/home/dev/enterprise-monorepo/crates/cli-tool)
│       └── worker-svc v0.1.0 (/home/dev/enterprise-monorepo/crates/worker-svc)
├── thiserror-impl v1.0.64 (proc-macro)
│   └── thiserror v1.0.64
│       └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
├── clap_derive v4.5.18 (proc-macro)
│   └── clap v4.5.20
│       └── cli-tool v0.1.0 (/home/dev/enterprise-monorepo/crates/cli-tool)
[build-dependencies]
├── tree-sitter-rust v0.23.0
│   └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
├── tree-sitter-python v0.25.0
│   └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
├── tree-sitter-go v0.25.0
│   └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
└── tree-sitter-bash v0.25.0
    └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)
";
        let out = format("cargo", &s_args(&["tree", "-i", "syn"]), raw, 4000)
            .expect("inverted tree should format");
        assert!(out.len() < raw.len(), "expected smaller output:\n{out}");
        assert!(out.contains("cargo tree -i: syn v2.0.87"), "{out}");
        // Shared prefix fan-out collapsed: serde_derive -> serde -> {api-server, cli-tool, worker-svc}
        assert!(
            out.contains("serde_derive v1.0.215 -> serde v1.0.215 -> {api-server v0.1.0, cli-tool v0.1.0, worker-svc v0.1.0} (×3) [stdout:2-6]"),
            "expected shared-prefix grouping:\n{out}"
        );
        // Linear chains preserved in full
        assert!(
            out.contains(
                "thiserror-impl v1.0.64 -> thiserror v1.0.64 -> api-server v0.1.0 [stdout:7-9]"
            ),
            "{out}"
        );
        assert!(
            out.contains("clap_derive v4.5.18 -> clap v4.5.20 -> cli-tool v0.1.0 [stdout:10-12]"),
            "{out}"
        );
        // Shared suffix fan-in under [build] grouped with count and exact line range
        assert!(
            out.contains("[build] {tree-sitter-rust v0.23.0, tree-sitter-python v0.25.0, tree-sitter-go v0.25.0, tree-sitter-bash v0.25.0} (×4) -> api-server v0.1.0 [stdout:14-21]"),
            "expected shared-suffix grouping:\n{out}"
        );
    }

    #[test]
    fn cargo_tree_duplicates_flag_formats_inverted_duplicate_blocks() {
        // Tiny 9-line `-d` output where lossless report would exceed raw length returns None
        // instead of dropping targets when raw already fits in budget.
        let tiny = "\
bitflags v1.3.2
└── clap v3.2.25
    └── app v0.1.0 (/ws/app)

bitflags v2.6.0
└── rustix v0.38.37
    └── app v0.1.0 (/ws/app)
";
        assert!(format("cargo", &s_args(&["tree", "-d"]), tiny, 4000).is_none());

        // Realistic `cargo tree -d` with multiple duplicate crates and deep reverse paths.
        let raw = "\
bitflags v1.3.2
└── clap v3.2.25
    ├── my-workspace-app v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-app)
    ├── my-workspace-cli v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-cli)
    └── my-workspace-daemon v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-daemon)

bitflags v2.6.0
└── rustix v0.38.37
    ├── my-workspace-app v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-app)
    └── tempfile v3.13.0
        ├── my-workspace-app v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-app)
        └── my-workspace-cli v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-cli)

syn v1.0.109
└── legacy-macro v0.3.1 (proc-macro)
    └── my-workspace-app v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-app)

syn v2.0.87
├── serde_derive v1.0.215 (proc-macro)
│   └── serde v1.0.215
│       ├── my-workspace-app v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-app)
│       └── my-workspace-cli v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-cli)
└── thiserror-impl v1.0.64 (proc-macro)
    └── thiserror v1.0.64
        └── my-workspace-app v0.1.0 (/home/dev/enterprise-monorepo/crates/my-workspace-app)
";
        let out = format("cargo", &s_args(&["tree", "-d"]), raw, 4000)
            .expect("cargo tree -d should format");
        assert!(out.len() < raw.len());
        assert!(out.contains("cargo tree -d: 4 targets"), "{out}");
        assert!(
            out.contains("bitflags (v1.3.2 [stdout:1], v2.6.0 [stdout:7])"),
            "{out}"
        );
        assert!(
            out.contains("syn (v1.0.109 [stdout:14], v2.0.87 [stdout:18])"),
            "{out}"
        );
        assert!(
            out.contains("clap v3.2.25 -> {my-workspace-app v0.1.0, my-workspace-cli v0.1.0, my-workspace-daemon v0.1.0} (×3) [stdout:2-5]"),
            "{out}"
        );
        assert!(
            out.contains("rustix v0.38.37 -> tempfile v3.13.0 -> {my-workspace-app v0.1.0, my-workspace-cli v0.1.0} (×2) [stdout:8-12]"),
            "{out}"
        );
        assert!(
            out.contains("thiserror-impl v1.0.64 -> thiserror v1.0.64 -> my-workspace-app v0.1.0 [stdout:23-25]"),
            "{out}"
        );
    }

    #[test]
    fn npm_ls_pins_all_errors_at_top_and_collapses_deduped_subtrees() {
        let raw = "\
my-web-app@1.2.0 /home/dev/my-web-app
├─┬ @babel/core@7.25.2
│ ├─┬ @babel/code-frame@7.24.7
│ │ └── @babel/highlight@7.24.7
│ ├── @babel/generator@7.25.6
│ ├── @babel/parser@7.25.6
│ └── semver@6.3.1
├─┬ express@4.21.1
│ ├─┬ body-parser@1.20.3
│ │ ├── bytes@3.1.2
│ │ ├── debug@2.6.9
│ │ │ └── ms@2.0.0
│ │ └── raw-body@2.5.2
│ ├─┬ cookie@0.7.1
│ ├── debug@2.6.9 deduped
│ └── semver@7.6.3
├── UNMET PEER DEPENDENCY react@^18.0.0
├── UNMET DEPENDENCY react-dom@^18.0.0
├── lodash@4.17.21 deduped
├── chalk@5.3.0 extraneous
├── bad-pkg@1.0.0 invalid: \"^2.0.0\" from the root project
├── @org/shared@0.1.0 -> ./packages/shared
└── legacy-pkg@0.9.0 missing
npm ERR! missing: react-dom@^18.0.0, required by my-web-app@1.2.0
npm ERR! extraneous: chalk@5.3.0 /home/dev/my-web-app/node_modules/chalk
";
        let out =
            format("npm", &s_args(&["ls", "--all"]), raw, 4000).expect("npm ls should format");
        assert!(out.len() < raw.len());

        // Problems must appear BEFORE direct dependencies and duplicates!
        let prob_pos = out.find("problems (").expect("problems section missing");
        let dups_pos = out
            .find("duplicates (")
            .expect("duplicates section missing");
        let direct_pos = out
            .find("direct dependencies (")
            .expect("direct deps missing");
        assert!(prob_pos < dups_pos && dups_pos < direct_pos, "{out}");

        // Every single error / problem line pinned with exact line number!
        assert!(
            out.contains("UNMET PEER DEPENDENCY react@^18.0.0 [stdout:17]"),
            "{out}"
        );
        assert!(
            out.contains("UNMET DEPENDENCY react-dom@^18.0.0 [stdout:18]"),
            "{out}"
        );
        assert!(out.contains("chalk@5.3.0 extraneous [stdout:20]"), "{out}");
        assert!(
            out.contains("bad-pkg@1.0.0 invalid: \"^2.0.0\" from the root project [stdout:21]"),
            "{out}"
        );
        assert!(
            out.contains("legacy-pkg@0.9.0 missing [stdout:23]"),
            "{out}"
        );
        assert!(
            out.contains(
                "npm ERR! missing: react-dom@^18.0.0, required by my-web-app@1.2.0 [stdout:24]"
            ),
            "{out}"
        );
        assert!(out.contains("npm ERR! extraneous: chalk@5.3.0 /home/dev/my-web-app/node_modules/chalk [stdout:25]"), "{out}");

        // Multi-version duplicate `semver` (6.3.1 vs 7.6.3) detected!
        assert!(
            out.contains("semver (6.3.1 [stdout:7], 7.6.3 [stdout:16])"),
            "{out}"
        );

        // Workspace package & transitive counts with exact ranges.
        assert!(
            out.contains("@babel/core@7.25.2 (+5 transitive) [stdout:2-7]"),
            "{out}"
        );
        assert!(
            out.contains("express@4.21.1 (+7 transitive) [stdout:8-16]"),
            "{out}"
        );
        assert!(
            out.contains("@org/shared@0.1.0 -> ./packages/shared [stdout:22]"),
            "{out}"
        );
    }

    #[test]
    fn pnpm_list_and_yarn_list_format_cleanly() {
        let pnpm_raw = "\
Legend: production dependency, optional only, dev only

my-app@1.0.0 /home/dev/my-app

dependencies:
express 4.21.1
├─┬ body-parser 1.20.3
│ ├── bytes 3.1.2
│ └── iconv-lite 0.4.24
├─┬ debug 2.6.9
│ └── ms 2.0.0
└── qs 6.13.0
@org/shared link:../shared

devDependencies:
vitest 2.1.4
├─┬ vite 5.4.10
│ ├── esbuild 0.21.5
│ ├── postcss 8.4.47
│ └── rollup 4.24.0
├── debug 4.3.7
│ └── ms 2.1.3
└── tinybench 2.9.0
";
        let out = format("pnpm", &s_args(&["list", "--depth", "5"]), pnpm_raw, 4000)
            .expect("pnpm list should format");
        assert!(out.len() < pnpm_raw.len());
        assert!(out.contains("pnpm list: my-app@1.0.0"), "{out}");
        assert!(
            out.contains("debug (2.6.9 [stdout:10], 4.3.7 [stdout:21])"),
            "{out}"
        );
        assert!(
            out.contains("ms (2.0.0 [stdout:11], 2.1.3 [stdout:22])"),
            "{out}"
        );
        assert!(
            out.contains("express@4.21.1 (+6 transitive) [stdout:6-12]"),
            "{out}"
        );
        assert!(
            out.contains("@org/shared -> ../shared [stdout:13]"),
            "{out}"
        );
        assert!(
            out.contains("vitest@2.1.4 [dev] (+7 transitive) [stdout:16-23]"),
            "{out}"
        );

        let yarn_raw = "\
yarn list v1.22.22
├─ @babel/core@7.25.2
│  ├─ @babel/code-frame@7.24.7
│  ├─ @babel/generator@7.25.6
│  └─ semver@6.3.1
├─ express@4.21.1
│  ├─ accepts@1.3.8
│  ├─ body-parser@1.20.3
│  │  ├─ bytes@3.1.2
│  │  └─ raw-body@2.5.2
│  └─ semver@7.6.3
└─ lodash@4.17.21
Done in 0.42s.
";
        let y_out =
            format("yarn", &s_args(&["list"]), yarn_raw, 4000).expect("yarn list should format");
        assert!(y_out.len() < yarn_raw.len());
        assert!(y_out.contains("yarn list: 3 top-level"), "{y_out}");
        assert!(
            y_out.contains("semver (6.3.1 [stdout:5], 7.6.3 [stdout:11])"),
            "{y_out}"
        );
        assert!(
            y_out.contains("express@4.21.1 (+5 transitive) [stdout:6-11]"),
            "{y_out}"
        );
    }

    #[test]
    fn pipdeptree_forward_and_warnings() {
        let raw = "\
Warning!!! Possibly conflicting dependencies found:
* foo==1.0.0
 - urllib3 [required: <2.0, installed: 2.2.3]
requests==2.32.3
├── certifi [required: >=2017.4.17, installed: 2024.8.30]
├── charset-normalizer [required: >=2,<4, installed: 3.3.2]
├── idna [required: >=2.5,<4, installed: 3.10]
└── urllib3 [required: >=1.21.1,<3, installed: 2.2.3]
fastapi==0.115.0
├── pydantic [required: >=1.7.4,<3.0.0, installed: 2.9.2]
│   ├── annotated-types [required: >=0.6.0, installed: 0.7.0]
│   ├── pydantic-core [required: ==2.23.4, installed: 2.23.4]
│   │   └── typing-extensions [required: >=4.6.0, installed: 4.12.2]
│   └── typing-extensions [required: >=4.6.1, installed: 4.12.2]
└── starlette [required: >=0.37.2,<0.39.0, installed: 0.38.6]
    └── anyio [required: >=3.4.0,<5, installed: 4.6.0]
        ├── idna [required: >=2.8, installed: 3.10]
        └── sniffio [required: >=1.1, installed: 1.3.0]
broken-pkg==0.1.0
└── missing-dep [required: >=1.0, installed: ?]
";
        let out = format("pipdeptree", &[], raw, 4000).expect("pipdeptree should format");
        assert!(out.len() < raw.len());
        assert!(out.contains("problems (4):"), "{out}");
        assert!(
            out.contains("Warning!!! Possibly conflicting dependencies found: [stdout:1]"),
            "{out}"
        );
        assert!(
            out.contains("missing: missing-dep [required: >=1.0, installed: ?] [stdout:20]"),
            "{out}"
        );
        assert!(
            out.contains("requests==2.32.3 (+4 transitive) [stdout:4-8]"),
            "{out}"
        );
        assert!(
            out.contains("fastapi==0.115.0 (+8 transitive) [stdout:9-18]"),
            "{out}"
        );
    }

    #[test]
    fn go_mod_graph_summarizes_roots_duplicates_and_fan_in_hubs() {
        let raw = "\
github.com/myorg/myapp github.com/gin-gonic/gin@v1.10.0
github.com/myorg/myapp go.uber.org/zap@v1.27.0
github.com/myorg/myapp golang.org/x/sync@v0.8.0
github.com/myorg/myapp github.com/prometheus/client_golang@v1.20.4
github.com/gin-gonic/gin@v1.10.0 github.com/bytedance/sonic@v1.11.6
github.com/gin-gonic/gin@v1.10.0 golang.org/x/net@v0.25.0
github.com/gin-gonic/gin@v1.10.0 golang.org/x/sys@v0.25.0
github.com/gin-gonic/gin@v1.10.0 google.golang.org/protobuf@v1.34.1
go.uber.org/zap@v1.27.0 go.uber.org/multierr@v1.10.0
go.uber.org/zap@v1.27.0 golang.org/x/sys@v0.25.0
github.com/prometheus/client_golang@v1.20.4 github.com/beorn7/perks@v1.0.1
github.com/prometheus/client_golang@v1.20.4 golang.org/x/sys@v0.25.0
github.com/prometheus/client_golang@v1.20.4 google.golang.org/protobuf@v1.34.2
golang.org/x/net@v0.25.0 golang.org/x/sys@v0.25.0
golang.org/x/net@v0.25.0 golang.org/x/text@v0.15.0
github.com/bytedance/sonic@v1.11.6 golang.org/x/sys@v0.25.0
github.com/bytedance/sonic@v1.11.6 golang.org/x/arch@v0.8.0
github.com/other/dep@v0.1.0 golang.org/x/net@v0.29.0
github.com/other/dep@v0.1.0 golang.org/x/sys@v0.25.0
";
        let out = format("go", &s_args(&["mod", "graph"]), raw, 4000)
            .expect("go mod graph should format");
        assert!(out.len() < raw.len());
        assert!(
            out.contains("go mod graph: github.com/myorg/myapp"),
            "{out}"
        );
        assert!(out.contains("19 edges"), "{out}");
        // Multi-version modules detected
        assert!(
            out.contains("golang.org/x/net (v0.25.0 [stdout:6], v0.29.0 [stdout:18])"),
            "{out}"
        );
        assert!(
            out.contains("google.golang.org/protobuf (v1.34.1 [stdout:8], v1.34.2 [stdout:13])"),
            "{out}"
        );
        // Root direct edges with transitive reachability
        assert!(
            out.contains("github.com/gin-gonic/gin@v1.10.0 (+6 transitive) [stdout:1]"),
            "{out}"
        );
        assert!(out.contains("golang.org/x/sync@v0.8.0 [stdout:3]"), "{out}");
        // Top fan-in hub: golang.org/x/sys@v0.25.0 (6 dependents, lines 7-19)
        assert!(
            out.contains("golang.org/x/sys@v0.25.0 (6 dependents) [stdout:7-19]"),
            "{out}"
        );
    }

    #[test]
    fn mvn_dependency_tree_handles_info_scopes_and_verbose_conflicts() {
        let raw = "\
[INFO] Scanning for projects...
[INFO] ----------------------< com.example:my-service >-----------------------
[INFO] Building my-service 1.0.0-SNAPSHOT
[INFO] --- dependency:3.6.1:tree (default-cli) @ my-service ---
[INFO] com.example:my-service:jar:1.0.0-SNAPSHOT
[INFO] +- org.springframework.boot:spring-boot-starter-web:jar:3.3.4:compile
[INFO] |  +- org.springframework.boot:spring-boot-starter:jar:3.3.4:compile
[INFO] |  |  +- org.springframework.boot:spring-boot:jar:3.3.4:compile
[INFO] |  |  +- org.yaml:snakeyaml:jar:2.2:compile
[INFO] |  |  \\- (org.slf4j:slf4j-api:jar:1.7.36:compile - omitted for conflict with 2.0.16)
[INFO] |  \\- org.springframework:spring-webmvc:jar:6.1.13:compile
[INFO] |     +- org.springframework:spring-core:jar:6.1.13:compile
[INFO] |     \\- (org.springframework:spring-beans:jar:6.1.13:compile - omitted for duplicate)
[INFO] +- org.slf4j:slf4j-api:jar:2.0.16:compile
[INFO] \\- org.junit.jupiter:junit-jupiter:jar:5.10.3:test
[INFO]    +- org.junit.jupiter:junit-jupiter-api:jar:5.10.3:test
[INFO]    \\- org.junit.jupiter:junit-jupiter-engine:jar:5.10.3:test
[INFO] ------------------------------------------------------------------------
[INFO] BUILD SUCCESS
[INFO] ------------------------------------------------------------------------
[INFO] Total time:  2.345 s
";
        let out = format("mvn", &s_args(&["dependency:tree", "-Dverbose"]), raw, 4000)
            .expect("mvn dependency:tree should format");
        assert!(out.len() < raw.len());
        assert!(
            out.contains("mvn dependency:tree: com.example:my-service:1.0.0-SNAPSHOT"),
            "{out}"
        );
        // Conflict warning pinned at top!
        assert!(
            out.contains("org.slf4j:slf4j-api:jar:1.7.36:compile - omitted for conflict with 2.0.16 [stdout:10]"),
            "{out}"
        );
        assert!(
            out.contains("org.springframework.boot:spring-boot-starter-web:3.3.4 (+7 transitive) [stdout:6-13]"),
            "{out}"
        );
        assert!(
            out.contains(
                "org.junit.jupiter:junit-jupiter:5.10.3 [test] (+2 transitive) [stdout:15-17]"
            ),
            "{out}"
        );
    }

    #[test]
    fn gradle_dependencies_handles_configs_upgrades_dedup_and_failures() {
        let raw = "\
> Task :app:dependencies

------------------------------------------------------------
Project ':app'
------------------------------------------------------------

archives - Configuration for archive artifacts. (n)
No dependencies

compileClasspath - Compile classpath for source set 'main'.
+--- org.springframework.boot:spring-boot-starter-web:3.3.4
|    +--- org.springframework.boot:spring-boot-starter:3.3.4
|    |    +--- org.springframework.boot:spring-boot:3.3.4
|    |    \\--- org.yaml:snakeyaml:2.2
|    \\--- org.springframework:spring-webmvc:6.1.13
|         \\--- org.springframework:spring-core:6.1.13 (*)
+--- org.slf4j:slf4j-api:1.7.36 -> 2.0.16
+--- project :common
\\--- com.broken:missing-lib:9.9.9 FAILED

runtimeClasspath - Runtime classpath of source set 'main'.
+--- org.springframework.boot:spring-boot-starter-web:3.3.4
|    +--- org.springframework.boot:spring-boot-starter:3.3.4
|    |    +--- org.springframework.boot:spring-boot:3.3.4
|    |    \\--- org.yaml:snakeyaml:2.2
|    \\--- org.springframework:spring-webmvc:6.1.13
|         \\--- org.springframework:spring-core:6.1.13 (*)
+--- org.slf4j:slf4j-api:1.7.36 -> 2.0.16
+--- project :common
\\--- com.broken:missing-lib:9.9.9 FAILED

testCompileClasspath - Compile classpath for source set 'test'.
+--- org.junit.jupiter:junit-jupiter:5.10.3
|    +--- org.junit.jupiter:junit-jupiter-api:5.10.3
|    \\--- org.junit.jupiter:junit-jupiter-engine:5.10.3
\\--- org.slf4j:slf4j-api:2.1.0

(*) - indicates repeated occurrences of a transitive dependency subtree.

BUILD SUCCESSFUL in 1s
1 actionable task: 1 executed
";
        let out = format("./gradlew", &s_args(&[":app:dependencies"]), raw, 4000)
            .expect("gradle dependencies should format");
        assert!(out.len() < raw.len());
        assert!(
            out.contains("Project ':app' (3 configurations, 1 empty)"),
            "{out}"
        );
        // FAILED dependency pinned at top!
        assert!(out.contains("com.broken:missing-lib:9.9.9 FAILED"), "{out}");
        // Version upgrade `1.7.36 -> 2.0.16` preserved!
        assert!(
            out.contains("org.slf4j:slf4j-api (1.7.36 -> 2.0.16 [stdout:17])"),
            "{out}"
        );
        // Multi-version duplicate across configs (2.0.16 vs 2.1.0) detected!
        assert!(
            out.contains("org.slf4j:slf4j-api (2.0.16 [stdout:17], 2.1.0 [stdout:36])"),
            "{out}"
        );
        // Identical runtimeClasspath deduplicated!
        assert!(
            out.contains("runtimeClasspath: same as compileClasspath [stdout:21-30]"),
            "{out}"
        );
        assert!(out.contains("project :common [stdout:18]"), "{out}");
    }

    #[test]
    fn fails_closed_on_json_custom_tables_and_unrecognized_output() {
        let npm_json = r#"{
  "version": "1.0.0",
  "name": "my-app",
  "dependencies": {
    "express": { "version": "4.21.1" },
    "lodash": { "version": "4.17.21" }
  }
}"#;
        // Fails closed with `--json` flag AND without flag when stdout is JSON.
        assert!(format("npm", &s_args(&["ls", "--json"]), npm_json, 4000).is_none());
        assert!(format("npm", &s_args(&["ls"]), npm_json, 4000).is_none());
        assert!(format("pnpm", &s_args(&["list"]), "[{\"name\":\"app\"}]", 4000).is_none());
        assert!(
            format(
                "pipdeptree",
                &s_args(&["--json"]),
                "[{\"package\":{}}]",
                4000
            )
            .is_none()
        );

        // Custom `--format` table in `cargo tree`.
        let cargo_table = "\
my-app v0.1.0\tMIT
├── anyhow v1.0.89\tMIT OR Apache-2.0
└── serde v1.0.215\tMIT OR Apache-2.0
";
        assert!(
            format(
                "cargo",
                &s_args(&["tree", "--format", "{p}\t{l}"]),
                cargo_table,
                4000
            )
            .is_none()
        );
        assert!(format("cargo", &s_args(&["tree"]), cargo_table, 4000).is_none());

        // Non-tree custom `--format "{l}"` without crate versions.
        let licenses_only = "MIT\n├── Apache-2.0\n└── BSD-3-Clause\n";
        assert!(
            format(
                "cargo",
                &s_args(&["tree", "-f", "{l}"]),
                licenses_only,
                4000
            )
            .is_none()
        );

        // `--prefix none` fails closed.
        assert!(
            format(
                "cargo",
                &s_args(&["tree", "--prefix", "none"]),
                "a v1.0.0\nb v1.0.0\n",
                4000
            )
            .is_none()
        );

        // Maven DOT output fails closed.
        assert!(
            format(
                "mvn",
                &s_args(&["dependency:tree", "-DoutputType=dot"]),
                "digraph \"a\" {}\n",
                4000
            )
            .is_none()
        );

        // Unrecognized plain text fails closed for every tool.
        let prose = "This is just some random text\nthat is definitely not a dependency tree\nor a go module graph at all.\n";
        assert!(format("cargo", &s_args(&["tree"]), prose, 4000).is_none());
        assert!(format("npm", &s_args(&["ls"]), prose, 4000).is_none());
        assert!(format("pipdeptree", &[], prose, 4000).is_none());
        assert!(format("go", &s_args(&["mod", "graph"]), prose, 4000).is_none());
        assert!(format("mvn", &s_args(&["dependency:tree"]), prose, 4000).is_none());
        assert!(format("gradle", &s_args(&["dependencies"]), prose, 4000).is_none());

        // Unknown tool fails closed.
        assert!(
            format(
                "ls",
                &s_args(&["-la"]),
                "my-app v0.1.0\n└── foo v1.0.0\n",
                4000
            )
            .is_none()
        );
    }

    #[test]
    fn respects_strictly_smaller_and_tight_budget() {
        // Tiny 2-line tree where summary would be larger than raw stdout -> must return None!
        let tiny = "a v0.1.0\n└── b v1.0.0\n";
        assert!(format("cargo", &s_args(&["tree"]), tiny, 4000).is_none());

        // Large tree with tight budget -> output stays <= budget and < raw.len() while preserving duplicates.
        let large = build_large_cargo_tree();
        let tight_budget = 650;
        let out = format("cargo", &s_args(&["tree"]), &large, tight_budget)
            .expect("should degrade gracefully within tight budget");
        assert!(
            out.len() <= tight_budget,
            "exceeded budget: {} > {tight_budget}\n{out}",
            out.len()
        );
        assert!(out.len() < large.len());
        // Duplicates must still be 100% preserved even under tight budget!
        assert!(out.contains("bitflags ("), "{out}");
        assert!(out.contains("syn ("), "{out}");
        assert!(out.contains("windows-sys ("), "{out}");
        assert!(out.contains("more entries [stdout:"), "{out}");

        // Impossibly tiny budget (smaller than header) -> fails closed cleanly.
        assert!(format("cargo", &s_args(&["tree"]), &large, 20).is_none());
    }

    #[test]
    fn ansi_colored_output_parses_with_exact_line_numbers() {
        let raw = "\x1b[1mmy-app v0.1.0\x1b[0m (/path/to/my-app)\n\
├── \x1b[32mserde v1.0.215\x1b[0m\n\
│   └── serde_derive v1.0.215 (proc-macro)\n\
│       ├── proc-macro2 v1.0.89\n\
│       ├── quote v1.0.37\n\
│       └── syn v2.0.87\n\
└── \x1b[32mlegacy v0.1.0\x1b[0m\n\
    ├── proc-macro2 v1.0.89 (*)\n\
    └── syn v1.0.109\n";
        let out =
            format("cargo", &s_args(&["tree"]), raw, 4000).expect("ANSI cargo tree should format");
        assert!(out.len() < raw.len());
        assert!(
            out.contains("syn (v1.0.109 [stdout:9], v2.0.87 [stdout:6])"),
            "{out}"
        );
        assert!(
            out.contains("serde v1.0.215 (+4 transitive) [stdout:2-6]"),
            "{out}"
        );
    }

    #[test]
    fn pipdeptree_legacy_ascii_reverse_and_python_module_wrapper() {
        let legacy = "\
requests==2.32.3
  - certifi [required: >=2017.4.17, installed: 2024.8.30]
  - charset-normalizer [required: >=2,<4, installed: 3.3.2]
  - idna [required: >=2.5,<4, installed: 3.10]
  - urllib3 [required: >=1.21.1,<3, installed: 2.2.3]
httpx==0.27.2
  - anyio [required: Any, installed: 4.6.0]
    - idna [required: >=2.8, installed: 3.10]
    - sniffio [required: >=1.1, installed: 1.3.0]
  - certifi [required: Any, installed: 2024.8.30]
  - httpcore [required: ==1.*, installed: 1.0.6]
    - certifi [required: Any, installed: 2024.8.30]
    - h11 [required: >=0.13,<0.15, installed: 0.14.0]
";
        let out = format("python3", &s_args(&["-m", "pipdeptree"]), legacy, 4000)
            .expect("python3 -m pipdeptree legacy ascii should format");
        assert!(out.len() < legacy.len());
        assert!(
            out.contains("requests==2.32.3 (+4 transitive) [stdout:1-5]"),
            "{out}"
        );
        assert!(
            out.contains("httpx==0.27.2 (+6 transitive) [stdout:6-13]"),
            "{out}"
        );

        let rev = "\
typing-extensions==4.12.2
├── pydantic-core==2.23.4 [requires: typing-extensions>=4.6.0,!=4.7.0]
│   └── pydantic==2.9.2 [requires: pydantic-core==2.23.4]
│       ├── fastapi==0.115.0 [requires: pydantic>=1.7.4,<3.0.0]
│       ├── sqlmodel==0.0.22 [requires: pydantic>=1.10.13,<3.0.0]
│       └── instructor==1.5.2 [requires: pydantic>=2.0.2,<3.0.0]
└── starlette==0.38.6 [requires: typing-extensions>=3.10.0]
    └── fastapi==0.115.0 [requires: starlette>=0.37.2,<0.39.0]
";
        let rev_out = format(
            "pipdeptree",
            &s_args(&["-r", "-p", "typing-extensions"]),
            rev,
            4000,
        )
        .expect("pipdeptree -r should format");
        assert!(rev_out.len() < rev.len());
        assert!(
            rev_out.contains("pipdeptree -r: typing-extensions==4.12.2"),
            "{rev_out}"
        );
        assert!(
            rev_out.contains("pydantic-core==2.23.4 -> pydantic==2.9.2 -> {fastapi==0.115.0, sqlmodel==0.0.22, instructor==1.5.2} (×3) [stdout:2-6]"),
            "{rev_out}"
        );
    }

    #[test]
    fn cargo_tree_workspace_and_depth_prefix_and_combined_tool_name() {
        let ws = "\
api v0.1.0 (/ws/crates/api)
├── core v0.1.0 (/ws/crates/core)
│   ├── anyhow v1.0.89
│   ├── serde v1.0.215
│   │   └── serde_derive v1.0.215 (proc-macro)
│   │       ├── proc-macro2 v1.0.89
│   │       └── quote v1.0.37
│   └── thiserror v1.0.64
└── tokio v1.40.0
    ├── bytes v1.7.2
    └── mio v1.0.2

cli v0.1.0 (/ws/crates/cli)
├── clap v4.5.20
│   ├── clap_builder v4.5.20
│   └── clap_derive v4.5.18 (proc-macro)
│       ├── proc-macro2 v1.0.89 (*)
│       └── quote v1.0.37 (*)
└── core v0.1.0 (/ws/crates/core) (*)
";
        let out = format("cargo tree", &s_args(&["--workspace"]), ws, 4000)
            .expect("multi-root cargo tree should format");
        assert!(out.len() < ws.len());
        assert!(
            out.contains("cargo tree: 2 roots (api v0.1.0, cli v0.1.0)"),
            "{out}"
        );
        assert!(
            out.contains("api v0.1.0 (2 direct) [stdout:1-11]:"),
            "{out}"
        );
        assert!(
            out.contains("cli v0.1.0 (2 direct) [stdout:13-19]:"),
            "{out}"
        );

        let depth_raw = "\
0my-app v0.1.0 (/ws/my-app)
1serde v1.0.215
2serde_derive v1.0.215 (proc-macro)
3proc-macro2 v1.0.89
4unicode-ident v1.0.13
3quote v1.0.37
4proc-macro2 v1.0.89 (*)
3syn v2.0.87
4proc-macro2 v1.0.89 (*)
4quote v1.0.37 (*)
4unicode-ident v1.0.13 (*)
";
        let d_out = format(
            "cargo",
            &s_args(&["tree", "--prefix", "depth"]),
            depth_raw,
            4000,
        )
        .expect("depth-prefixed cargo tree should format");
        assert!(d_out.len() < depth_raw.len());
        assert!(
            d_out.contains("serde v1.0.215 (+5 transitive) [stdout:2-11]"),
            "{d_out}"
        );
    }

    #[test]
    fn byte_reduction_measurements_across_formats() {
        let pct = |raw: usize, out: usize| 100.0 * (1.0 - out as f64 / raw as f64);

        let cargo_large = build_large_cargo_tree();
        let cargo_out = format("cargo", &s_args(&["tree"]), &cargo_large, 8_000).unwrap();
        let cargo_pct = pct(cargo_large.len(), cargo_out.len());
        println!(
            "MEASURED cargo tree (415L): {} -> {} B ({cargo_pct:.1}%)",
            cargo_large.len(),
            cargo_out.len()
        );
        assert!(cargo_pct > 85.0);

        let mut inv = vec![
            "syn v2.0.87".to_owned(),
            "├── serde_derive v1.0.215 (proc-macro)".to_owned(),
            "│   └── serde v1.0.215".to_owned(),
            "│       ├── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)"
                .to_owned(),
            "│       ├── cli-tool v0.1.0 (/home/dev/enterprise-monorepo/crates/cli-tool)"
                .to_owned(),
            "│       └── worker-svc v0.1.0 (/home/dev/enterprise-monorepo/crates/worker-svc)"
                .to_owned(),
            "[build-dependencies]".to_owned(),
        ];
        for i in 1..=15 {
            let conn = if i == 15 { "└──" } else { "├──" };
            let bar = if i == 15 { " " } else { "│" };
            inv.push(format!("{conn} grammar-crate-{i:02} v0.2.{i}"));
            inv.push(format!(
                "{bar}   └── api-server v0.1.0 (/home/dev/enterprise-monorepo/crates/api-server)"
            ));
        }
        let inv_raw = inv.join("\n") + "\n";
        let inv_out = format("cargo", &s_args(&["tree", "-i", "syn"]), &inv_raw, 4000).unwrap();
        let inv_pct = pct(inv_raw.len(), inv_out.len());
        println!(
            "MEASURED cargo tree -i (37L): {} -> {} B ({inv_pct:.1}%)",
            inv_raw.len(),
            inv_out.len()
        );
        assert!(inv_pct > 60.0);

        // Large realistic go mod graph (100+ edges)
        let mut go_lines = vec![
            "github.com/myorg/platform github.com/gin-gonic/gin@v1.10.0".to_owned(),
            "github.com/myorg/platform go.uber.org/zap@v1.27.0".to_owned(),
            "github.com/myorg/platform github.com/prometheus/client_golang@v1.20.4".to_owned(),
            "github.com/myorg/platform google.golang.org/grpc@v1.67.1".to_owned(),
            "github.com/myorg/platform github.com/jackc/pgx/v5@v5.7.1".to_owned(),
        ];
        for i in 1..=30 {
            let m = format!("github.com/vendor/lib-{i:02}@v1.{i}.0");
            go_lines.push(format!("github.com/gin-gonic/gin@v1.10.0 {m}"));
            go_lines.push(format!("{m} golang.org/x/sys@v0.25.0"));
            go_lines.push(format!("{m} golang.org/x/net@v0.29.0"));
            if i % 10 == 0 {
                go_lines.push(format!("{m} golang.org/x/net@v0.25.0"));
            }
        }
        let go_raw = go_lines.join("\n") + "\n";
        let go_out = format("go", &s_args(&["mod", "graph"]), &go_raw, 4000).unwrap();
        let go_pct = pct(go_raw.len(), go_out.len());
        println!(
            "MEASURED go mod graph ({}L): {} -> {} B ({go_pct:.1}%)",
            go_lines.len(),
            go_raw.len(),
            go_out.len()
        );
        assert!(go_pct > 80.0);

        // Large realistic Gradle multi-configuration output
        let mut gradle_lines = vec![
            "> Task :app:dependencies".to_owned(),
            "------------------------------------------------------------".to_owned(),
            "Project ':app'".to_owned(),
            "------------------------------------------------------------".to_owned(),
        ];
        for cfg in [
            "compileClasspath",
            "runtimeClasspath",
            "testCompileClasspath",
            "testRuntimeClasspath",
        ] {
            gradle_lines.push(format!("{cfg} - Classpath for {cfg}."));
            for i in 1..=5 {
                let conn = if i == 5 { "\\---" } else { "+---" };
                let bar = if i == 5 { " " } else { "|" };
                gradle_lines.push(format!("{conn} org.springframework:spring-mod-{i}:6.1.13"));
                for j in 1..=6 {
                    let c2 = if j == 6 { "\\---" } else { "+---" };
                    gradle_lines.push(format!(
                        "{bar}    {c2} org.example:transitive-{i}-{j}:2.3.{j}"
                    ));
                }
            }
            gradle_lines.push(String::new());
        }
        let gradle_raw = gradle_lines.join("\n") + "\n";
        let gradle_out = format(
            "./gradlew",
            &s_args(&[":app:dependencies"]),
            &gradle_raw,
            4000,
        )
        .unwrap();
        let gradle_pct = pct(gradle_raw.len(), gradle_out.len());
        println!(
            "MEASURED gradle dependencies ({}L): {} -> {} B ({gradle_pct:.1}%)",
            gradle_lines.len(),
            gradle_raw.len(),
            gradle_out.len()
        );
        assert!(gradle_pct > 85.0);
    }

    #[test]
    fn dart_and_flutter_pub_deps_dedup_unicode_ascii_warnings_and_byte_reduction() {
        // 1. Realistic Flutter SDK 3.x Unicode tree with repeated expanded transitive subtrees,
        //    native `...` references, ANSI color codes, and version override/conflict warnings.
        let mut flutter_lines: Vec<String> = vec![
            "\x1b[1mDart SDK 3.5.4\x1b[0m".to_owned(),
            "\x1b[1mFlutter SDK 3.24.5\x1b[0m".to_owned(),
            "shop_mobile 2.4.0+18".to_owned(),
            "Warning: You are using these overridden dependencies:".to_owned(),
            "! intl 0.19.0 (overridden from ^0.18.1)".to_owned(),
        ];
        let direct_pkgs = [
            ("cupertino_icons", "1.0.8", false),
            ("dio", "5.7.0", true),
            ("flutter", "0.0.0", true),
            ("go_router", "14.3.0", true),
            ("http", "1.2.2", true),
            ("intl", "0.19.0 (overridden)", false),
            ("riverpod", "2.6.1", true),
            ("sentry_flutter", "8.9.0", true),
        ];
        for (idx, &(pkg, ver, has_sub)) in direct_pkgs.iter().enumerate() {
            let last_root = idx + 1 == direct_pkgs.len();
            let conn = if last_root { "└──" } else { "├──" };
            let bar = if last_root { " " } else { "│" };
            flutter_lines.push(format!("{conn} \x1b[32m{pkg}\x1b[0m {ver}"));
            if has_sub {
                flutter_lines.push(format!("{bar}   ├── http_parser 4.0.2"));
                flutter_lines.push(format!("{bar}   │   ├── collection 1.18.0"));
                flutter_lines.push(format!("{bar}   │   ├── source_span 1.10.0"));
                flutter_lines.push(format!("{bar}   │   │   ├── collection..."));
                flutter_lines.push(format!("{bar}   │   │   ├── path 1.9.0"));
                flutter_lines.push(format!("{bar}   │   │   └── term_glyph 1.2.1"));
                flutter_lines.push(format!("{bar}   │   ├── string_scanner 1.2.0"));
                flutter_lines.push(format!("{bar}   │   │   └── source_span..."));
                flutter_lines.push(format!("{bar}   │   └── typed_data 1.3.2"));
                flutter_lines.push(format!("{bar}   │       └── collection..."));
                flutter_lines.push(format!("{bar}   ├── meta 1.15.0"));
                flutter_lines.push(format!("{bar}   └── async 2.11.0"));
                flutter_lines.push(format!("{bar}       └── collection..."));
            }
        }
        let flutter_raw = flutter_lines.join("\n") + "\n";

        assert!(is_supported(&["flutter", "pub", "deps"]));
        assert!(is_supported(&["dart", "pub", "deps", "--no-dev"]));
        assert!(is_supported(&["dart", "pub", "deps", "--style=tree"]));
        assert!(!is_supported(&["dart", "pub", "deps", "--json"]));
        assert!(!is_supported(&[
            "flutter",
            "pub",
            "deps",
            "--style=compact"
        ]));
        assert!(!is_supported(&["flutter", "pub", "deps", "-s", "list"]));
        assert!(!is_supported(&["dart", "pub", "deps", "--executables"]));
        assert!(!is_supported(&["dart", "pub", "get"]));

        let out = format_words(&["flutter", "pub", "deps"], &flutter_raw, 4000)
            .expect("flutter pub deps should compact");
        let reduction_pct = 100.0 * (1.0 - out.len() as f64 / flutter_raw.len() as f64);
        println!(
            "MEASURED flutter pub deps ({}L): {} -> {} B ({reduction_pct:.1}%)",
            flutter_lines.len(),
            flutter_raw.len(),
            out.len()
        );
        assert!(
            reduction_pct > 65.0,
            "expected >65% byte reduction (raw={}, out={}):\n{out}",
            flutter_raw.len(),
            out.len()
        );
        assert!(
            out.starts_with(
                "flutter pub deps: shop_mobile 2.4.0+18 (Dart SDK 3.5.4, Flutter SDK 3.24.5)"
            ),
            "{out}"
        );
        assert!(out.contains("deduped)"), "{out}");
        // Override warnings preserved verbatim at the top with exact [stdout:L] pointers.
        assert!(
            out.contains("Warning: You are using these overridden dependencies: [stdout:4]"),
            "{out}"
        );
        assert!(
            out.contains("! intl 0.19.0 (overridden from ^0.18.1) [stdout:5]"),
            "{out}"
        );
        assert!(out.contains("intl 0.19.0 (overridden) [stdout:"), "{out}");
        // Direct dependencies preserved with exact [stdout:A-B] line ranges.
        assert!(out.contains("cupertino_icons 1.0.8 [stdout:6]"), "{out}");
        assert!(
            out.contains("dio 5.7.0 (+9 transitive) [stdout:7-20]"),
            "{out}"
        );
        assert!(out.contains("intl 0.19.0 [overridden] [stdout:"), "{out}");
        assert!(
            out.contains("repeated subtrees:")
                && out.contains("http_parser 4.0.2 (×6) [stdout:8-17]"),
            "{out}"
        );
        // Zero-alloc ANSI fast path check on plain vs colored lines.
        assert!(matches!(strip_ansi_cow("├── dio 5.7.0"), Cow::Borrowed(_)));
        assert!(matches!(
            strip_ansi_cow("├── \x1b[32mdio\x1b[0m 5.7.0"),
            Cow::Owned(_)
        ));

        // 2. Dart SDK 3.x ASCII `|-- ` / `'-- ` tree with repeated subtrees.
        let ascii_raw = "\
Dart SDK 3.5.4
cli_tool 0.4.2
|-- args 2.5.0
|-- shelf 1.4.2
|   |-- async 2.11.0
|   |   '-- collection 1.18.0
|   |-- http_parser 4.0.2
|   |   |-- collection 1.18.0
|   |   |-- source_span 1.10.0
|   |   |   |-- path 1.9.0
|   |   |   '-- term_glyph 1.2.1
|   |   '-- typed_data 1.3.2
|   '-- stream_channel 2.1.2
|       '-- async 2.11.0
|           '-- collection 1.18.0
'-- shelf_router 1.1.4
    |-- http_methods 1.1.1
    |-- meta 1.15.0
    '-- shelf 1.4.2
        |-- async 2.11.0
        |   '-- collection 1.18.0
        |-- http_parser 4.0.2
        |   |-- collection 1.18.0
        |   |-- source_span 1.10.0
        |   |   |-- path 1.9.0
        |   |   '-- term_glyph 1.2.1
        |   '-- typed_data 1.3.2
        '-- stream_channel 2.1.2
            '-- async 2.11.0
                '-- collection 1.18.0
";
        let ascii_out = format_words(&["dart", "pub", "deps"], ascii_raw, 4000)
            .expect("ASCII dart pub deps should compact");
        assert!(ascii_out.len() < ascii_raw.len(), "{ascii_out}");
        assert!(
            ascii_out.starts_with("dart pub deps: cli_tool 0.4.2 (Dart SDK 3.5.4)"),
            "{ascii_out}"
        );
        assert!(ascii_out.contains("args 2.5.0 [stdout:3]"), "{ascii_out}");
        assert!(
            ascii_out.contains("shelf 1.4.2 (+8 transitive) [stdout:4-15]"),
            "{ascii_out}"
        );
        assert!(
            ascii_out.contains("shelf_router 1.1.4 (+11 transitive) [stdout:16-30]"),
            "{ascii_out}"
        );
        assert!(
            ascii_out.contains("http_parser 4.0.2 (×2) [stdout:7-12]"),
            "{ascii_out}"
        );
    }

    #[test]
    fn parse_pub_deps_never_attaches_children_under_deduped_parent() {
        let raw = "\
Dart SDK 3.5.4
my_app 1.0.0
├── shared 1.0.0
│   └── leaf_a 0.1.0
└── feature 2.0.0
    └── shared 1.0.0
        ├── leaf_a 0.1.0
        └── leaf_b 0.2.0
";
        let tree = parse_pub_deps(raw, false).expect("pub deps should parse");
        assert!(
            tree.nodes
                .iter()
                .all(|n| !n.deduped || n.children.is_empty()),
            "no deduped `(...)` node may hold expanded children: {:?}",
            tree.nodes
                .iter()
                .map(|n| (&n.name, n.deduped, n.children.len()))
                .collect::<Vec<_>>()
        );
        let shared_nodes: Vec<&TreeNode> =
            tree.nodes.iter().filter(|n| n.name == "shared").collect();
        assert_eq!(shared_nodes.len(), 2);
        assert!(!shared_nodes[1].deduped);
        assert_eq!(shared_nodes[1].children.len(), 2);
        let leaf_a_nodes: Vec<&TreeNode> =
            tree.nodes.iter().filter(|n| n.name == "leaf_a").collect();
        assert_eq!(leaf_a_nodes.len(), 2);
        assert!(leaf_a_nodes[1].deduped);
        assert!(leaf_a_nodes[1].children.is_empty());
    }

    #[test]
    fn monorepo_workspace_flags_and_uv_tree_format_cleanly() {
        // JS monorepo workspace flags route into deptree and reject unsafe/machine invocations.
        for supported in [
            &["npm", "-w", "web", "ls"][..],
            &["npm", "--prefix", "packages/api", "list"][..],
            &["npm", "--workspaces", "ls"][..],
            &["pnpm", "-F", "web", "list"][..],
            &["pnpm", "--filter", "@acme/web", "ls"][..],
            &["pnpm", "-r", "list"][..],
            &["yarn", "workspace", "web", "list"][..],
            &["yarn", "--cwd", "apps/web", "list"][..],
            &["uv", "tree"][..],
            &["uv", "tree", "--depth", "3"][..],
            &["uv", "tree", "--invert", "--package", "certifi"][..],
            &["uv", "pip", "tree"][..],
            &["uv", "pip", "tree", "--show-version-specifiers"][..],
        ] {
            assert!(is_supported(supported), "expected supported: {supported:?}");
        }
        for unsupported in [
            &["npm", "--prefix", "/tmp", "ls"][..],
            &["npm", "-w", "web", "ls", "--json"][..],
            &["pnpm", "-C", "../outside", "list"][..],
            &["yarn", "--cwd", "/etc", "list"][..],
            &["yarn", "workspace", "web", "list", "--json"][..],
            &["uv", "tree", "--help"][..],
            &["uv", "tree", "--outdated"][..],
            &["uv", "tree", "--show-sizes"][..],
            &["uv", "pip", "list"][..],
        ] {
            assert!(
                !is_supported(unsupported),
                "expected unsupported: {unsupported:?}"
            );
        }

        // End-to-end `npm -w web ls` formatting.
        let npm_raw = "\
web@1.0.0 /repo/apps/web
├── express@4.21.1
│   ├── accepts@1.3.8
│   │   ├── mime-types@2.1.35
│   │   │   └── mime-db@1.52.0
│   │   └── negotiator@0.6.3
│   ├── body-parser@1.20.3
│   │   ├── bytes@3.1.2
│   │   ├── content-type@1.0.5
│   │   └── debug@2.6.9
│   │       └── ms@2.0.0
│   └── cookie@0.7.1
└── react@18.3.1
    └── loose-envify@1.4.0
        └── js-tokens@4.0.0
";
        let npm_out = format_words(&["npm", "-w", "web", "ls"], npm_raw, 4000)
            .expect("npm -w web ls must compact");
        assert!(npm_out.len() < npm_raw.len(), "{npm_out}");
        assert!(npm_out.contains("express@4.21.1"), "{npm_out}");

        // End-to-end `uv tree` forward with deduped markers, extras, groups, and legend.
        let uv_raw = "\
my-service v0.1.0
├── fastapi v0.115.4
│   ├── pydantic[email] v2.9.2
│   │   ├── annotated-types v0.7.0
│   │   ├── pydantic-core v2.23.4
│   │   │   └── typing-extensions v4.12.2
│   │   └── typing-extensions v4.12.2 (*)
│   ├── starlette v0.41.2
│   │   └── anyio v4.6.2
│   │       ├── idna v3.10
│   │       └── sniffio v1.3.1
│   └── typing-extensions v4.12.2 (*)
├── httpx v0.27.2
│   ├── anyio v4.6.2 (*)
│   ├── certifi v2024.8.30
│   ├── httpcore v1.0.6
│   │   ├── certifi v2024.8.30 (*)
│   │   └── h11 v0.14.0
│   ├── idna v3.10 (*)
│   └── sniffio v1.3.1 (*)
└── pytest v8.3.3 (group: dev)
    ├── iniconfig v2.0.0
    ├── packaging v24.1
    └── pluggy v1.5.0
(*) Package tree already displayed
";
        let uv_out = format_words(&["uv", "tree"], uv_raw, 4000).expect("uv tree must compact");
        assert!(uv_out.len() < uv_raw.len(), "{uv_out}");
        assert!(uv_out.starts_with("uv tree: my-service v0.1.0"), "{uv_out}");
        assert!(uv_out.contains("fastapi v0.115.4"), "{uv_out}");
        assert!(uv_out.contains("pytest v8.3.3 [dev]"), "{uv_out}");
        assert!(uv_out.contains("[stdout:"), "{uv_out}");

        // End-to-end `uv tree --invert`.
        let mut uv_inv_raw = String::from("certifi v2024.8.30\n");
        for i in 1..=8 {
            let branch = if i == 8 { "└──" } else { "├──" };
            let bar = if i == 8 { " " } else { "│" };
            let _ = write!(
                uv_inv_raw,
                "{branch} client-{i:02} v1.{i}.0\n\
                 {bar}   └── httpx v0.27.2\n\
                 {bar}       ├── api-gateway v0.1.0\n\
                 {bar}       ├── billing-worker v0.1.0\n\
                 {bar}       └── my-service v0.1.0\n"
            );
        }
        let uv_inv_out = format_words(
            &["uv", "tree", "--invert", "--package", "certifi"],
            &uv_inv_raw,
            4000,
        )
        .expect("uv tree --invert must compact");
        assert!(uv_inv_out.len() < uv_inv_raw.len(), "{uv_inv_out}");
        assert!(
            uv_inv_out.starts_with("uv tree --invert: certifi v2024.8.30"),
            "{uv_inv_out}"
        );

        // End-to-end `uv pip tree --show-version-specifiers` forest.
        let uv_pip_raw = "\
Using Python 3.12.7 environment at: .venv
fastapi v0.115.4
├── pydantic v2.9.2 [required: >=2.7.0]
│   ├── annotated-types v0.7.0 [required: >=0.6.0]
│   ├── pydantic-core v2.23.4 [required: ==2.23.4]
│   │   └── typing-extensions v4.12.2 [required: >=4.6.0]
│   └── typing-extensions v4.12.2 [required: >=4.6.1] (*)
└── starlette v0.41.2 [required: >=0.40.0]
    └── anyio v4.6.2 [required: >=3.4.0]
        ├── idna v3.10 [required: >=2.8]
        └── sniffio v1.3.1 [required: >=1.1]
httpx v0.27.2
├── anyio v4.6.2 [required: Any] (*)
├── certifi v2024.8.30 [required: Any]
└── httpcore v1.0.6 [required: ==1.*]
    ├── certifi v2024.8.30 [required: Any] (*)
    └── h11 v0.14.0 [required: >=0.13]
(*) Package tree already displayed
";
        let uv_pip_out = format_words(
            &["uv", "pip", "tree", "--show-version-specifiers"],
            uv_pip_raw,
            4000,
        )
        .expect("uv pip tree must compact");
        assert!(uv_pip_out.len() < uv_pip_raw.len(), "{uv_pip_out}");
        assert!(uv_pip_out.starts_with("uv pip tree:"), "{uv_pip_out}");
        assert!(
            uv_pip_out.contains("fastapi v0.115.4") && uv_pip_out.contains("httpx v0.27.2"),
            "{uv_pip_out}"
        );
    }

    #[test]
    fn poetry_show_tree_unicode_ascii_duplicates_and_bypasses() {
        // Detection & fail-closed bypasses.
        for supported in [
            &["poetry", "show", "--tree"][..],
            &["poetry", "show", "-t"][..],
            &["poetry", "show", "--tree", "--no-ansi"][..],
            &["poetry", "--no-ansi", "show", "-t", "fastapi"][..],
            &["poetry", "show", "-nt", "--only", "main"][..],
        ] {
            assert!(is_supported(supported), "expected supported: {supported:?}");
        }
        for rejected in [
            &["poetry", "show"][..],
            &["poetry", "show", "fastapi"][..],
            &["poetry", "show", "--", "--tree"][..],
            &["poetry", "show", "--tree", "--help"][..],
            &["poetry", "show", "-t", "-h"][..],
            &["poetry", "show", "--tree", "--outdated"][..],
            &["poetry", "show", "--tree", "--latest"][..],
            &["poetry", "show", "--tree", "--json"][..],
        ] {
            assert!(!is_supported(rejected), "expected rejected: {rejected:?}");
        }

        // Realistic multi-package Poetry tree with long descriptions, repeated subtrees,
        // ANSI color, a warning, and a concrete multi-version duplicate (`pydantic-core`).
        let mut lines = vec![
            "Warning: The lock file is not up to date with the latest changes in pyproject.toml."
                .to_owned(),
            "\x1b[32mfastapi\x1b[0m 0.115.0 FastAPI framework, high performance, easy to learn, fast to code, ready for production"
                .to_owned(),
            "├── pydantic >=1.7.4,<3.0.0".to_owned(),
            "│   ├── annotated-types >=0.4.0".to_owned(),
            "│   ├── pydantic-core 2.23.4".to_owned(),
            "│   │   └── typing-extensions >=4.6.0,!=4.7.0".to_owned(),
            "│   └── typing-extensions >=4.6.1".to_owned(),
            "└── starlette >=0.37.2,<0.40.0".to_owned(),
            "    └── anyio >=3.4.0,<5".to_owned(),
            "        ├── idna >=2.8".to_owned(),
            "        └── sniffio >=1.1".to_owned(),
        ];
        for i in 1..=5 {
            lines.push(format!(
                "service-client-{i} 1.{i}.0 Internal HTTP client wrapper library for microservice #{i} with retries"
            ));
            lines.push("├── httpx >=0.27.0,<1.0.0".to_owned());
            lines.push("│   ├── anyio >=3.4.0,<5".to_owned());
            lines.push("│   │   ├── idna >=2.8".to_owned());
            lines.push("│   │   └── sniffio >=1.1".to_owned());
            lines.push("│   ├── certifi *".to_owned());
            lines.push("│   └── httpcore ==1.*".to_owned());
            lines.push("│       ├── certifi *".to_owned());
            lines.push("│       └── h11 >=0.13,<0.15".to_owned());
            lines.push("└── pydantic >=1.7.4,<3.0.0".to_owned());
            lines.push("    ├── annotated-types >=0.4.0".to_owned());
            lines.push(if i == 5 {
                "    └── pydantic-core 2.20.1".to_owned()
            } else {
                "    └── pydantic-core 2.23.4".to_owned()
            });
        }
        let raw = lines.join("\n") + "\n";

        let out = format_words(&["poetry", "show", "--tree"], &raw, 4000)
            .expect("poetry show --tree should compact");
        let pct = 100.0 * (1.0 - out.len() as f64 / raw.len() as f64);
        println!(
            "MEASURED poetry show --tree ({}L): {} -> {} B ({pct:.1}%)",
            lines.len(),
            raw.len(),
            out.len()
        );
        assert!(pct > 65.0, "expected >65% savings:\n{out}");
        assert!(out.starts_with("poetry show --tree: 6 top-level"), "{out}");
        assert!(
            out.contains("Warning: The lock file is not up to date") && out.contains("[stdout:1]"),
            "{out}"
        );
        assert!(
            out.contains("duplicates (2):")
                && out.contains("pydantic-core (2.20.1 [stdout:71], 2.23.4 [stdout:5])")
                && out
                    .contains("typing-extensions (>=4.6.0,!=4.7.0 [stdout:6], >=4.6.1 [stdout:7])"),
            "{out}"
        );
        assert!(
            out.contains("fastapi 0.115.0 (+9 transitive) [stdout:2-11]"),
            "{out}"
        );
        assert!(
            out.contains("repeated subtrees:")
                && out.contains("anyio >=3.4.0,<5 (×6) [stdout:9-11]"),
            "{out}"
        );

        // ASCII tree variant (`|--`, `\--`, `|`) must also parse cleanly.
        let ascii = "\
fastapi 0.115.0 FastAPI framework, high performance, easy to learn
|-- pydantic >=1.7.4,<3.0.0
|   |-- annotated-types >=0.4.0
|   \\-- pydantic-core 2.23.4
|       \\-- typing-extensions >=4.6.0
\\-- starlette >=0.37.2,<0.40.0
    \\-- anyio >=3.4.0,<5
        |-- idna >=2.8
        \\-- sniffio >=1.1
httpx 0.27.2 The next generation HTTP client with async support
|-- anyio >=3.4.0,<5
|   |-- idna >=2.8
|   \\-- sniffio >=1.1
|-- certifi *
\\-- httpcore ==1.*
    |-- certifi *
    \\-- h11 >=0.13,<0.15
";
        let ascii_out = format_words(&["poetry", "show", "-t", "--no-ansi"], ascii, 4000)
            .expect("ASCII poetry show --tree should compact");
        assert!(ascii_out.len() < ascii.len(), "{ascii_out}");
        assert!(
            ascii_out.contains("fastapi 0.115.0 (+8 transitive) [stdout:1-9]"),
            "{ascii_out}"
        );
        assert!(
            ascii_out.contains("httpx 0.27.2 (+6 transitive) [stdout:10-17]"),
            "{ascii_out}"
        );

        // Plain flat `poetry show` output (no tree connectors) and JSON must fail closed.
        let flat = "\
annotated-types   0.7.0   Reusable constraint types
anyio             4.6.2   High level compatibility layer
fastapi           0.115.0 FastAPI framework
";
        assert!(format_words(&["poetry", "show", "--tree"], flat, 4000).is_none());
        assert!(format_words(&["poetry", "show", "--tree"], "{\"packages\":[]}", 4000).is_none());
    }

    #[test]
    fn composer_show_tree_unicode_ascii_abandoned_duplicates_and_bypasses() {
        for supported in [
            &["composer", "show", "--tree"][..],
            &["composer", "show", "-t"][..],
            &["composer", "show", "--tree", "--no-ansi"][..],
            &["composer", "--no-ansi", "show", "-t", "laravel/framework"][..],
            &["composer.phar", "show", "--tree"][..],
        ] {
            assert!(is_supported(supported), "expected supported: {supported:?}");
        }
        for rejected in [
            &["composer", "show"][..],
            &["composer", "show", "laravel/framework"][..],
            &["composer", "show", "--", "--tree"][..],
            &["composer", "show", "--tree", "-f", "json"][..],
            &["composer", "show", "--tree", "--format", "json"][..],
            &["composer", "show", "--tree", "--format=json"][..],
            &["composer", "show", "-t", "-fjson"][..],
            &["composer", "show", "-tfjson"][..],
            &["composer", "show", "--tree", "--help"][..],
            &["composer", "show", "-t", "-h"][..],
        ] {
            assert!(!is_supported(rejected), "expected rejected: {rejected:?}");
        }

        let mut lines = vec![
            "Package swiftmailer/swiftmailer is abandoned, you should avoid using it. Use symfony/mailer instead."
                .to_owned(),
            "laravel/framework v11.20.0 The Laravel Framework.".to_owned(),
            "├── nesbot/carbon ^2.72.2 || ^3.8.4".to_owned(),
            "│   ├── psr/clock ^1.0".to_owned(),
            "│   └── symfony/translation ^6.0 || ^7.0".to_owned(),
            "│       ├── psr/container ^1.1 || ^2.0".to_owned(),
            "│       └── symfony/deprecation-contracts ^2.5 || ^3".to_owned(),
            "├── symfony/console ^7.0".to_owned(),
            "│   ├── symfony/deprecation-contracts ^2.5 || ^3".to_owned(),
            "│   ├── symfony/polyfill-mbstring ~1.0".to_owned(),
            "│   └── symfony/service-contracts ^2.5 || ^3".to_owned(),
            "└── php ^8.2".to_owned(),
        ];
        for i in 1..=5 {
            lines.push(format!(
                "acme/bundle-{i} v2.{i}.0 Acme enterprise Symfony and Laravel integration bundle #{i}"
            ));
            lines.push("├── nesbot/carbon ^2.72.2 || ^3.8.4".to_owned());
            lines.push("│   ├── psr/clock ^1.0".to_owned());
            lines.push("│   └── symfony/translation ^6.0 || ^7.0".to_owned());
            lines.push("│       ├── psr/container ^1.1 || ^2.0".to_owned());
            lines.push("│       └── symfony/deprecation-contracts ^2.5 || ^3".to_owned());
            lines.push(if i == 5 {
                "├── symfony/console ^6.0".to_owned()
            } else {
                "├── symfony/console ^7.0".to_owned()
            });
            lines.push("│   ├── symfony/deprecation-contracts ^2.5 || ^3".to_owned());
            lines.push("│   └── symfony/polyfill-mbstring ~1.0".to_owned());
            lines.push("└── ext-json *".to_owned());
        }
        let raw = lines.join("\n") + "\n";

        let out = format_words(&["composer", "show", "--tree"], &raw, 4000)
            .expect("composer show --tree should compact");
        let pct = 100.0 * (1.0 - out.len() as f64 / raw.len() as f64);
        println!(
            "MEASURED composer show --tree ({}L): {} -> {} B ({pct:.1}%)",
            lines.len(),
            raw.len(),
            out.len()
        );
        assert!(pct > 65.0, "expected >65% savings:\n{out}");
        assert!(
            out.starts_with("composer show --tree: 6 top-level"),
            "{out}"
        );
        assert!(
            out.contains("Package swiftmailer/swiftmailer is abandoned")
                && out.contains("[stdout:1]"),
            "{out}"
        );
        assert!(
            out.contains("duplicates (1):")
                && out.contains("symfony/console (^6.0 [stdout:59], ^7.0 [stdout:8])"),
            "{out}"
        );
        assert!(
            out.contains("laravel/framework v11.20.0 (+9 transitive) [stdout:2-12]"),
            "{out}"
        );
        assert!(
            out.contains("repeated subtrees:")
                && out.contains("nesbot/carbon ^2.72.2 || ^3.8.4 (×6) [stdout:3-7]"),
            "{out}"
        );

        // ASCII tree variant (`|--`, `` `-- ``).
        let ascii = "\
laravel/framework v11.20.0 The Laravel Framework.
|-- nesbot/carbon ^2.72.2 || ^3.8.4
|   |-- psr/clock ^1.0
|   `-- symfony/translation ^6.0 || ^7.0
|       |-- psr/container ^1.1 || ^2.0
|       `-- symfony/deprecation-contracts ^2.5 || ^3
`-- symfony/console ^7.0
    |-- symfony/deprecation-contracts ^2.5 || ^3
    `-- symfony/polyfill-mbstring ~1.0
";
        let ascii_out = format_words(&["composer", "show", "-t"], ascii, 4000)
            .expect("ASCII composer show --tree should compact");
        assert!(ascii_out.len() < ascii.len(), "{ascii_out}");
        assert!(
            ascii_out.contains("nesbot/carbon ^2.72.2 || ^3.8.4 (+4 transitive) [stdout:2-6]"),
            "{ascii_out}"
        );
        assert!(
            format_words(&["composer", "show", "--tree"], "{\"installed\":[]}", 4000).is_none()
        );
    }

    #[test]
    fn mix_deps_tree_overrides_umbrella_duplicates_and_bypasses() {
        for supported in [
            &["mix", "deps.tree"][..],
            &["mix", "deps.tree", "--only", "prod"][..],
            &["mix", "deps.tree", "--format", "pretty"][..],
        ] {
            assert!(is_supported(supported), "expected supported: {supported:?}");
        }
        for rejected in [
            &["mix", "deps.tree", "--format", "dot"][..],
            &["mix", "deps.tree", "--format=dot"][..],
            &["mix", "deps.tree", "--help"][..],
            &["mix", "deps.tree", "-h"][..],
            &["mix", "deps.get"][..],
        ] {
            assert!(!is_supported(rejected), "expected rejected: {rejected:?}");
        }

        let raw = "\
my_app
├── phoenix ~> 1.7.14 (Hex package)
│   ├── plug ~> 1.14 (Hex package)
│   │   ├── mime ~> 1.0 or ~> 2.0 (Hex package)
│   │   ├── plug_crypto ~> 1.1.1 or ~> 1.2 or ~> 2.0 (Hex package)
│   │   └── telemetry ~> 0.4.3 or ~> 1.0 (Hex package)
│   ├── jason ~> 1.0 (Hex package)
│   ├── phoenix_pubsub ~> 2.1 (Hex package)
│   └── websock_adapter ~> 0.5.3 (Hex package)
│       ├── bandit >= 0.6.0 (Hex package)
│       │   ├── plug ~> 1.14 (Hex package)
│       │   │   ├── mime ~> 1.0 or ~> 2.0 (Hex package)
│       │   │   └── telemetry ~> 0.4.3 or ~> 1.0 (Hex package)
│       │   └── thousand_island ~> 1.0 (Hex package)
│       │       └── telemetry ~> 0.4 or ~> 1.0 (Hex package)
│       └── plug ~> 1.14 (Hex package)
│           ├── mime ~> 1.0 or ~> 2.0 (Hex package)
│           └── telemetry ~> 0.4.3 or ~> 1.0 (Hex package)
├── ecto_sql ~> 3.11 (Hex package)
│   ├── ecto ~> 3.11.0 (Hex package)
│   │   ├── decimal ~> 2.0 (Hex package)
│   │   ├── jason ~> 1.0 (Hex package)
│   │   └── telemetry ~> 0.4 or ~> 1.0 (Hex package)
│   └── postgrex ~> 0.16 or ~> 1.0 (Hex package)
│       ├── db_connection ~> 2.1 (Hex package)
│       │   └── telemetry ~> 0.4 or ~> 1.0 (Hex package)
│       └── decimal ~> 1.5 or ~> 2.0 (Hex package)
├── telemetry ~> 1.2 (Hex package) * override
└── shared_core (../shared_core)
    └── jason ~> 1.0 (Hex package)
";
        let out =
            format_words(&["mix", "deps.tree"], raw, 4000).expect("mix deps.tree should compact");
        let pct = 100.0 * (1.0 - out.len() as f64 / raw.len() as f64);
        println!(
            "MEASURED mix deps.tree (30L): {} -> {} B ({pct:.1}%)",
            raw.len(),
            out.len()
        );
        assert!(pct > 50.0, "expected >50% savings:\n{out}");
        assert!(out.starts_with("mix deps.tree: my_app"), "{out}");
        // Override pinned in problems AND tagged on direct dep.
        assert!(
            out.contains("problems (1):")
                && out.contains("telemetry ~> 1.2 (Hex package) * override [stdout:28]"),
            "{out}"
        );
        // Duplicate version requirements surfaced (`decimal`, `telemetry`).
        assert!(
            out.contains("duplicates (2):") && out.contains("decimal ("),
            "{out}"
        );
        assert!(
            out.contains("phoenix ~> 1.7.14 (+10 transitive) [stdout:2-18]"),
            "{out}"
        );
        assert!(
            out.contains("ecto_sql ~> 3.11 (+7 transitive) [stdout:19-27]"),
            "{out}"
        );
        assert!(
            out.contains("shared_core [../shared_core] (+1 transitive) [stdout:29-30]"),
            "{out}"
        );
        assert!(
            out.contains("repeated subtrees:") && out.contains("plug ~> 1.14 (×3) [stdout:3-6]"),
            "{out}"
        );

        // Umbrella project with `==> app` banners.
        let umbrella = "\
==> my_core
my_core
├── ecto_sql ~> 3.11 (Hex package)
│   ├── ecto ~> 3.11.0 (Hex package)
│   │   ├── decimal ~> 2.0 (Hex package)
│   │   └── telemetry ~> 1.0 (Hex package)
│   └── postgrex ~> 0.18 (Hex package)
│       ├── db_connection ~> 2.1 (Hex package)
│       └── decimal ~> 2.0 (Hex package)
└── jason ~> 1.4 (Hex package)

==> my_web
my_web
├── my_core (../my_core)
├── phoenix ~> 1.7.14 (Hex package)
│   ├── plug ~> 1.15 (Hex package)
│   │   ├── mime ~> 2.0 (Hex package)
│   │   └── telemetry ~> 1.0 (Hex package)
│   └── jason ~> 1.4 (Hex package)
└── bandit ~> 1.5 (Hex package)
    └── plug ~> 1.15 (Hex package)
        ├── mime ~> 2.0 (Hex package)
        └── telemetry ~> 1.0 (Hex package)
";
        let umb_out =
            format_words(&["mix", "deps.tree"], umbrella, 4000).expect("umbrella mix deps.tree");
        assert!(umb_out.len() < umbrella.len(), "{umb_out}");
        assert!(
            umb_out.starts_with("mix deps.tree: 2 roots (my_core, my_web)"),
            "{umb_out}"
        );
        assert!(
            umb_out.contains("my_core (2 direct) [stdout:2-10]:"),
            "{umb_out}"
        );
        assert!(
            umb_out.contains("my_web (3 direct) [stdout:13-23]:"),
            "{umb_out}"
        );

        // DOT output must fail closed even if invoked without `--format dot`.
        let dot = "digraph \"dependency tree\" {\n  \"my_app\" -> \"phoenix\"\n}\n";
        assert!(format_words(&["mix", "deps.tree"], dot, 4000).is_none());
    }

    #[test]
    fn swift_package_show_dependencies_compacts_urls_and_bypasses_machine_formats() {
        for supported in [
            &["swift", "package", "show-dependencies"][..],
            &["swift", "package", "show-dependencies", "--format", "text"][..],
            &[
                "swift",
                "package",
                "--package-path",
                "packages/core",
                "show-dependencies",
            ][..],
        ] {
            assert!(is_supported(supported), "expected supported: {supported:?}");
        }
        for rejected in [
            &["swift", "package", "show-dependencies", "--format", "json"][..],
            &["swift", "package", "show-dependencies", "--format=dot"][..],
            &[
                "swift",
                "package",
                "show-dependencies",
                "--format",
                "flatlist",
            ][..],
            &["swift", "package", "show-dependencies", "--help"][..],
            &["swift", "package", "show-dependencies", "-h"][..],
            &["swift", "package", "show-dependencies", "-o", "deps.txt"][..],
            &[
                "swift",
                "package",
                "show-dependencies",
                "--output-path",
                "deps.txt",
            ][..],
        ] {
            assert!(!is_supported(rejected), "expected rejected: {rejected:?}");
        }

        // 1. Default SwiftPM output without root line (exact shape from SwiftPM CLI) + repeated subtrees.
        let raw_no_root = "\
|-- vapor<https://github.com/vapor/vapor.git@4.102.0>
|   |-- swift-nio<https://github.com/apple/swift-nio.git@2.70.0>
|   |   |-- swift-atomics<https://github.com/apple/swift-atomics.git@1.2.0>
|   |   |-- swift-collections<https://github.com/apple/swift-collections.git@1.1.2>
|   |   `-- swift-system<https://github.com/apple/swift-system.git@1.3.2>
|   |-- swift-nio-ssl<https://github.com/apple/swift-nio-ssl.git@2.27.2>
|   |   `-- swift-nio<https://github.com/apple/swift-nio.git@2.70.0>
|   |       |-- swift-atomics<https://github.com/apple/swift-atomics.git@1.2.0>
|   |       `-- swift-collections<https://github.com/apple/swift-collections.git@1.1.2>
|   `-- swift-log<https://github.com/apple/swift-log.git@1.6.1>
|-- fluent-postgres-driver<https://github.com/vapor/fluent-postgres-driver.git@2.9.2>
|   |-- postgres-nio<https://github.com/vapor/postgres-nio.git@1.22.0>
|   |   |-- swift-nio<https://github.com/apple/swift-nio.git@2.70.0>
|   |   |   |-- swift-atomics<https://github.com/apple/swift-atomics.git@1.2.0>
|   |   |   `-- swift-collections<https://github.com/apple/swift-collections.git@1.1.2>
|   |   `-- swift-log<https://github.com/apple/swift-log.git@1.6.1>
|   `-- swift-metrics<https://github.com/apple/swift-metrics.git@2.5.0>
`-- internal-kit<git@github.com:acme/internal-kit.git@1.4.0>
    |-- swift-nio<https://github.com/apple/swift-nio.git@2.70.0>
    `-- local-shared</Users/dev/Packages/local-shared@unspecified>
";
        let out = format_words(
            &["swift", "package", "show-dependencies"],
            raw_no_root,
            4000,
        )
        .expect("swift package show-dependencies should compact");
        let pct = 100.0 * (1.0 - out.len() as f64 / raw_no_root.len() as f64);
        println!(
            "MEASURED swift package show-dependencies (20L): {} -> {} B ({pct:.1}%)",
            raw_no_root.len(),
            out.len()
        );
        assert!(pct > 70.0, "expected >70% savings:\n{out}");
        assert!(
            out.starts_with("swift package show-dependencies: 3 top-level"),
            "{out}"
        );
        // Verbose git URLs are stripped into clean `<pkg> <ver>`, with exact `[stdout:A-B]` pointers.
        assert!(!out.contains("https://github.com/"), "{out}");
        assert!(
            out.contains("vapor 4.102.0 (+6 transitive) [stdout:1-10]"),
            "{out}"
        );
        assert!(
            out.contains("fluent-postgres-driver 2.9.2 (+6 transitive) [stdout:11-17]"),
            "{out}"
        );
        assert!(
            out.contains("internal-kit 1.4.0 (+2 transitive) [stdout:18-20]"),
            "{out}"
        );
        assert!(
            out.contains("repeated subtrees:")
                && out.contains("swift-nio 2.70.0 (×4) [stdout:2-5]"),
            "{out}"
        );

        // 2. Explicit root line `App<...>` + Unicode connectors + duplicate detection.
        let raw_with_root = "\
Fetching https://github.com/apple/swift-nio.git
MyServer</Users/dev/MyServer>
├── swift-nio<https://github.com/apple/swift-nio.git@2.70.0>
│   ├── swift-atomics<https://github.com/apple/swift-atomics.git@1.2.0>
│   └── swift-collections<https://github.com/apple/swift-collections.git@1.1.2>
└── swift-log<https://github.com/apple/swift-log.git@1.6.1>
    └── swift-atomics<https://github.com/apple/swift-atomics.git@1.1.0>
";
        let root_out = format_words(
            &["swift", "package", "show-dependencies"],
            raw_with_root,
            4000,
        )
        .expect("rooted swift package show-dependencies should compact");
        assert!(
            root_out.starts_with("swift package show-dependencies: MyServer"),
            "{root_out}"
        );
        assert!(
            root_out.contains("duplicates (1):")
                && root_out.contains("swift-atomics (1.1.0 [stdout:7], 1.2.0 [stdout:4])"),
            "{root_out}"
        );
        assert!(
            root_out.contains("swift-nio 2.70.0 (+2 transitive) [stdout:3-5]"),
            "{root_out}"
        );

        // Fail closed on DOT, JSON, and flatlist output.
        let dot = "digraph DependenciesGraph {\n  \"MyServer\" -> \"swift-nio\"\n}\n";
        let flatlist = "swift-nio\nswift-atomics\nswift-collections\nswift-log\n";
        assert!(format_words(&["swift", "package", "show-dependencies"], dot, 4000).is_none());
        assert!(format_words(&["swift", "package", "show-dependencies"], flatlist, 4000).is_none());
        assert!(
            format_words(
                &["swift", "package", "show-dependencies"],
                "{\"name\":\"MyServer\"}",
                4000
            )
            .is_none()
        );
    }

    #[test]
    fn dotnet_list_package_transitive_grouping_alerts_pinning_and_bypasses() {
        for supported in [
            &["dotnet", "list", "package"][..],
            &["dotnet", "list", "package", "--include-transitive"][..],
            &["dotnet", "list", "MyApp.csproj", "package", "--vulnerable"][..],
            &[
                "dotnet",
                "list",
                "src/Api/Api.csproj",
                "package",
                "-f",
                "net8.0",
                "--deprecated",
            ][..],
            &["dotnet", "list", "package", "--outdated"][..],
            &["dotnet", "list", "package", "--format", "console"][..],
        ] {
            assert!(is_supported(supported), "expected supported: {supported:?}");
        }
        for rejected in [
            &["dotnet", "list", "package", "--format", "json"][..],
            &["dotnet", "list", "package", "--format=json"][..],
            &[
                "dotnet",
                "list",
                "MyApp.csproj",
                "package",
                "--format",
                "json",
            ][..],
            &["dotnet", "list", "package", "--help"][..],
            &["dotnet", "list", "package", "-h"][..],
            &["dotnet", "list", "package", "-?"][..],
            &["dotnet", "list", "package", "--interactive"][..],
            &["dotnet", "list", "package", "--output-version", "1"][..],
            &["dotnet", "list", "reference"][..],
        ] {
            assert!(!is_supported(rejected), "expected rejected: {rejected:?}");
        }

        // 1. Massive `--include-transitive` output (~95 transitive rows across Microsoft.*, System.*, Serilog.*).
        let mut trans_lines = vec![
            "Project 'MyApp' has the following package references".to_owned(),
            "   [net8.0]: ".to_owned(),
            "   Top-level Package                     Requested   Resolved".to_owned(),
            "   > Microsoft.AspNetCore.OpenApi        8.0.8       8.0.8".to_owned(),
            "   > Newtonsoft.Json                     13.0.1      13.0.1".to_owned(),
            "   > Npgsql                              [8.0.0, )   8.0.4".to_owned(),
            "   > Serilog.AspNetCore                  8.0.2       8.0.2   (A)".to_owned(),
            String::new(),
            "   Transitive Package                                Resolved".to_owned(),
        ];
        let ms_first = trans_lines.len() + 1;
        for i in 1..=42 {
            trans_lines.push(format!(
                "   > Microsoft.Extensions.Component{i:02}            8.0.0"
            ));
        }
        let ms_last = trans_lines.len();
        let sys_first = trans_lines.len() + 1;
        for i in 1..=38 {
            trans_lines.push(format!(
                "   > System.Runtime.Feature{i:02}                    8.0.4"
            ));
        }
        let sys_last = trans_lines.len();
        let serilog_first = trans_lines.len() + 1;
        for i in 1..=4 {
            trans_lines.push(format!(
                "   > Serilog.Sinks.Target{i:02}                      5.0.0"
            ));
        }
        let serilog_last = trans_lines.len();
        let polly_line = trans_lines.len() + 1;
        trans_lines.push("   > Polly                                           8.4.1".to_owned());
        let trans_raw = trans_lines.join("\n") + "\n";

        let trans_out = format_words(
            &["dotnet", "list", "package", "--include-transitive"],
            &trans_raw,
            4000,
        )
        .expect("dotnet list package --include-transitive should compact");
        let pct = 100.0 * (1.0 - trans_out.len() as f64 / trans_raw.len() as f64);
        println!(
            "MEASURED dotnet list package --include-transitive ({}L): {} -> {} B ({pct:.1}%)",
            trans_lines.len(),
            trans_raw.len(),
            trans_out.len()
        );
        assert!(pct > 85.0, "expected >85% savings:\n{trans_out}");
        assert!(
            trans_out.starts_with(
                "dotnet list package: Project 'MyApp' [net8.0] · 4 top-level, 85 transitive"
            ),
            "{trans_out}"
        );
        assert!(
            trans_out.contains("Microsoft.AspNetCore.OpenApi 8.0.8 [stdout:4]"),
            "{trans_out}"
        );
        assert!(
            trans_out.contains("Npgsql 8.0.4 (req [8.0.0, )) [stdout:6]"),
            "{trans_out}"
        );
        assert!(
            trans_out.contains("Serilog.AspNetCore 8.0.2 (A) [stdout:7]"),
            "{trans_out}"
        );
        assert!(
            trans_out.contains(&format!("Microsoft.* ×42 [stdout:{ms_first}-{ms_last}]")),
            "{trans_out}"
        );
        assert!(
            trans_out.contains(&format!("System.* ×38 [stdout:{sys_first}-{sys_last}]")),
            "{trans_out}"
        );
        assert!(
            trans_out.contains(&format!(
                "Serilog.* ×4 [stdout:{serilog_first}-{serilog_last}]"
            )),
            "{trans_out}"
        );
        assert!(
            trans_out.contains(&format!("Polly 8.4.1 [stdout:{polly_line}]")),
            "{trans_out}"
        );

        // 2. `--vulnerable` pins ALL vulnerable rows FIRST sorted by severity with exact URLs + [stdout:N].
        let vuln_raw = "\
The following sources were used:
   https://api.nuget.org/v3/index.json

Project 'MyApp' has the following vulnerable packages
   [net8.0]: 
   Top-level Package                                 Resolved   Severity   Advisory URL
   > Newtonsoft.Json                                 12.0.3     Moderate   https://github.com/advisories/GHSA-5crp-9r3c-p9vr
   > System.Net.Http                                 4.3.0      Critical   https://github.com/advisories/GHSA-7jgj-8wvc-jh57

   Transitive Package                                Resolved   Severity   Advisory URL
   > System.Text.Json                                8.0.3      High       https://github.com/advisories/GHSA-hh2w-p6rv-p4pp

Project 'MyTests' has no vulnerable packages given the current sources.
";
        let vuln_out = format_words(
            &["dotnet", "list", "MyApp.csproj", "package", "--vulnerable"],
            vuln_raw,
            4000,
        )
        .expect("dotnet list package --vulnerable should compact");
        assert!(vuln_out.len() < vuln_raw.len(), "{vuln_out}");
        assert!(vuln_out.contains("vulnerable (3):"), "{vuln_out}");
        let pos_crit = vuln_out
            .find("[Critical] MyApp [net8.0] System.Net.Http 4.3.0 — https://github.com/advisories/GHSA-7jgj-8wvc-jh57 [stdout:8]")
            .expect("Critical row must be pinned");
        let pos_high = vuln_out
            .find("[High] MyApp [net8.0] System.Text.Json 8.0.3 (transitive) — https://github.com/advisories/GHSA-hh2w-p6rv-p4pp [stdout:11]")
            .expect("High transitive row must be pinned");
        let pos_mod = vuln_out
            .find("[Moderate] MyApp [net8.0] Newtonsoft.Json 12.0.3 — https://github.com/advisories/GHSA-5crp-9r3c-p9vr [stdout:7]")
            .expect("Moderate row must be pinned");
        assert!(
            pos_crit < pos_high && pos_high < pos_mod,
            "vulnerabilities must be ordered Critical -> High -> Moderate:\n{vuln_out}"
        );

        // 3. `--deprecated` and `--outdated` pin all deprecated/outdated rows + errors first.
        let dep_raw = "\
The following sources were used:
   https://api.nuget.org/v3/index.json

warning : Project 'Legacy' uses an older package format.
Project `MyApp` has the following deprecated packages
   [net8.0]: 
   Top-level Package                     Resolved   Deprecation Reason(s)       Alternative
   > Microsoft.AspNet.Mvc                5.2.7      Legacy                      Microsoft.AspNetCore.Mvc >= 2.2.0
   > Legacy.Crypto                       1.0.0      Critical Bugs, Legacy

   Transitive Package                    Resolved   Deprecation Reason(s)       Alternative
   > System.Data.SqlClient               4.8.6      Legacy                      Microsoft.Data.SqlClient >= 5.0.0
";
        let dep_out = format_words(
            &["dotnet", "list", "package", "--deprecated"],
            dep_raw,
            4000,
        )
        .expect("dotnet list package --deprecated should compact");
        assert!(dep_out.len() < dep_raw.len(), "{dep_out}");
        assert!(
            dep_out.contains("problems (1):")
                && dep_out.contains(
                    "warning : Project 'Legacy' uses an older package format. [stdout:4]"
                ),
            "{dep_out}"
        );
        assert!(
            dep_out.contains(
                "Microsoft.AspNet.Mvc 5.2.7 — Legacy -> Microsoft.AspNetCore.Mvc >= 2.2.0 [stdout:8]"
            ),
            "{dep_out}"
        );
        assert!(
            dep_out.contains("Legacy.Crypto 1.0.0 — Critical Bugs, Legacy [stdout:9]"),
            "{dep_out}"
        );
        assert!(
            dep_out.contains(
                "System.Data.SqlClient 4.8.6 (transitive) — Legacy -> Microsoft.Data.SqlClient >= 5.0.0 [stdout:12]"
            ),
            "{dep_out}"
        );

        let outdated_raw = "\
The following sources were used:
   https://api.nuget.org/v3/index.json

Project 'Api' has the following updates to its packages
   [net8.0]: 
   Top-level Package                     Requested   Resolved   Latest
   > Microsoft.AspNetCore.OpenApi        8.0.8       8.0.8      8.0.11
   > Newtonsoft.Json                     13.0.1      13.0.1     13.0.3
   > Internal.Pkg                        1.0.0       1.0.0      Not found at the sources

Project 'Worker' has the following updates to its packages
   [net8.0]: 
   Top-level Package                     Requested   Resolved   Latest
   > Newtonsoft.Json                     12.0.3      12.0.3     13.0.3
   Transitive Package                                Resolved   Latest
   > System.Text.Json                                8.0.4      8.0.5
";
        let outdated_out = format_words(
            &["dotnet", "list", "package", "--outdated"],
            outdated_raw,
            4000,
        )
        .expect("dotnet list package --outdated should compact");
        assert!(outdated_out.len() < outdated_raw.len(), "{outdated_out}");
        assert!(
            outdated_out.contains("outdated (5):")
                && outdated_out.contains(
                    "Api [net8.0] Microsoft.AspNetCore.OpenApi 8.0.8 -> 8.0.11 [stdout:7]"
                )
                && outdated_out.contains(
                    "Api [net8.0] Internal.Pkg 1.0.0 -> Not found at the sources [stdout:9]"
                )
                && outdated_out.contains(
                    "Worker [net8.0] System.Text.Json 8.0.4 -> 8.0.5 (transitive) [stdout:16]"
                ),
            "{outdated_out}"
        );
        // Cross-project version duplicate highlighted!
        assert!(
            outdated_out.contains("duplicates (1):")
                && outdated_out.contains("Newtonsoft.Json (12.0.3 [stdout:14], 13.0.1 [stdout:8])"),
            "{outdated_out}"
        );

        // Tight budget truncation keeps 100% of problems + vulnerable rows and folds tail with [stdout:A-B].
        let tight = format_words(
            &["dotnet", "list", "package", "--include-transitive"],
            &trans_raw,
            320,
        )
        .expect("tight budget dotnet list package should truncate cleanly");
        assert!(tight.len() <= 320, "exceeded budget: {}", tight.len());
        assert!(tight.contains("+") && tight.contains("[stdout:"), "{tight}");

        // JSON stdout and unrelated prose fail closed.
        assert!(
            format_words(
                &["dotnet", "list", "package"],
                "{\"version\":1,\"projects\":[]}",
                4000
            )
            .is_none()
        );
        assert!(format_words(&["dotnet", "list", "package"], "hello world\n", 4000).is_none());
    }

    #[test]
    fn deep_subtree_conflicts_unmet_peers_deprecated_and_vulns_are_never_swallowed() {
        // 1. npm / pnpm: UNMET PEER DEPENDENCY, invalid:, missing:, extraneous:, deprecated,
        //    [CRITICAL]/[HIGH] vulnerability annotations, and pnpm thin-space WARN + `✕ unmet peer`
        //    buried deep inside collapsed subtrees MUST all be pinned at top with exact [stdout:N].
        let mut npm_lines = vec![
            "web-app@1.0.0 /workspace/web-app".to_owned(),
            "├─┬ express@4.21.1".to_owned(),
        ];
        for i in 0..18 {
            npm_lines.push(format!("│ ├── dep-{i}@1.0.{i}"));
        }
        let unmet_line = npm_lines.len() + 1;
        npm_lines.push("│ ├── UNMET PEER DEPENDENCY react@^18.0.0".to_owned());
        let invalid_line = npm_lines.len() + 1;
        npm_lines.push("│ ├── qs@6.5.2 invalid: \"^6.13.0\" from node_modules/express".to_owned());
        let missing_line = npm_lines.len() + 1;
        npm_lines.push("│ ├── body-parser@1.20.2 missing: ^1.20.3".to_owned());
        let extra_line = npm_lines.len() + 1;
        npm_lines.push("│ ├── debug@2.6.9 extraneous".to_owned());
        let dep_line = npm_lines.len() + 1;
        npm_lines.push("│ ├── request@2.88.2 deprecated".to_owned());
        let vuln_line = npm_lines.len() + 1;
        npm_lines.push("│ └── minimist@1.2.5 [CRITICAL vulnerability CVE-2021-44906]".to_owned());
        npm_lines.push("└── axios@1.7.7".to_owned());
        let npm_raw = npm_lines.join("\n") + "\n";

        let npm_out = format_words(&["npm", "ls", "--all"], &npm_raw, 4096)
            .expect("npm ls with deep subtree problems should compact");
        if std::env::var_os("JUSTLESS_VIEW_BENCH").is_some() {
            println!(
                "BENCH deptree_npm_conflicts: {} B -> {} B ({:.1}%)",
                npm_raw.len(),
                npm_out.len(),
                100.0 * (1.0 - npm_out.len() as f64 / npm_raw.len() as f64)
            );
        }
        assert!(npm_out.len() < npm_raw.len(), "{npm_out}");
        assert!(
            npm_out.contains(&format!(
                "UNMET PEER DEPENDENCY react@^18.0.0 [stdout:{unmet_line}]"
            )),
            "{npm_out}"
        );
        assert!(
            npm_out.contains(&format!(
                "qs@6.5.2 invalid: \"^6.13.0\" from node_modules/express [stdout:{invalid_line}]"
            )),
            "{npm_out}"
        );
        assert!(
            npm_out.contains(&format!(
                "body-parser@1.20.2 missing: ^1.20.3 [stdout:{missing_line}]"
            )),
            "{npm_out}"
        );
        assert!(
            npm_out.contains(&format!("debug@2.6.9 extraneous [stdout:{extra_line}]")),
            "{npm_out}"
        );
        assert!(
            npm_out.contains(&format!("request@2.88.2 deprecated [stdout:{dep_line}]")),
            "{npm_out}"
        );
        assert!(
            npm_out.contains(&format!(
                "minimist@1.2.5 [CRITICAL vulnerability CVE-2021-44906] [stdout:{vuln_line}]"
            )),
            "{npm_out}"
        );

        // pnpm with Unicode thin-space (`\u{2009}`) WARN and `✕ unmet peer`.
        let mut pnpm_lines = vec![
            "WARN\u{2009} Issues with peer dependencies found".to_owned(),
            "app@1.0.0 /workspace/app".to_owned(),
            "dependencies:".to_owned(),
            "next 14.2.5".to_owned(),
        ];
        for i in 0..16 {
            pnpm_lines.push(format!("├── sub-{i} 1.0.{i}"));
        }
        let pnpm_peer_line = pnpm_lines.len() + 1;
        pnpm_lines.push("└── ✕ unmet peer react@^18.2.0: found 17.0.2".to_owned());
        let pnpm_raw = pnpm_lines.join("\n") + "\n";
        let pnpm_out = format_words(&["pnpm", "list", "--depth", "5"], &pnpm_raw, 4096)
            .expect("pnpm list with thin-space WARN and unmet peer should compact");
        assert!(
            pnpm_out.contains("Issues with peer dependencies found [stdout:1]"),
            "{pnpm_out}"
        );
        assert!(
            pnpm_out.contains(&format!(
                "✕ unmet peer react@^18.2.0: found 17.0.2 [stdout:{pnpm_peer_line}]"
            )),
            "{pnpm_out}"
        );

        // 2. Gradle `->` version conflicts + inline deprecated/HIGH vuln pinned even under tight budgets!
        let mut gradle_lines = vec![
            "Project ':api'".to_owned(),
            "compileClasspath - Compile classpath for source set 'main'.".to_owned(),
            "+--- org.springframework.boot:spring-boot-starter-web:3.2.5".to_owned(),
        ];
        for i in 0..20 {
            gradle_lines.push(format!("|    +--- com.example:lib-{i}:1.0.{i}"));
        }
        let gradle_arrow_line = gradle_lines.len() + 1;
        gradle_lines.push("|    +--- com.google.guava:guava:30.1-jre -> 32.1.3-jre".to_owned());
        let gradle_vuln_line = gradle_lines.len() + 1;
        gradle_lines.push(
            "|    \\--- commons-collections:commons-collections:3.2.1 [HIGH vulnerability]"
                .to_owned(),
        );
        gradle_lines.push("\\--- org.slf4j:slf4j-api:2.0.12".to_owned());
        let gradle_raw = gradle_lines.join("\n") + "\n";

        let gradle_out = format_words(&["gradle", "dependencies"], &gradle_raw, 4096)
            .expect("gradle dependencies with deep conflict should compact");
        if std::env::var_os("JUSTLESS_VIEW_BENCH").is_some() {
            println!(
                "BENCH deptree_gradle_conflicts: {} B -> {} B ({:.1}%)",
                gradle_raw.len(),
                gradle_out.len(),
                100.0 * (1.0 - gradle_out.len() as f64 / gradle_raw.len() as f64)
            );
        }
        assert!(
            gradle_out.contains(&format!(
                "com.google.guava:guava (30.1-jre -> 32.1.3-jre [stdout:{gradle_arrow_line}])"
            )),
            "{gradle_out}"
        );
        assert!(
            gradle_out.contains(&format!("commons-collections:commons-collections:3.2.1 [HIGH vulnerability] [stdout:{gradle_vuln_line}]")),
            "{gradle_out}"
        );
        // Tight budget still keeps Gradle `->` version resolution pinned instead of dropping all!
        let gradle_tight = format_words(&["gradle", "dependencies"], &gradle_raw, 420)
            .expect("tight gradle dependencies should fit");
        assert!(gradle_tight.len() <= 420, "{gradle_tight}");
        assert!(
            gradle_tight.contains("30.1-jre -> 32.1.3-jre")
                && gradle_tight.contains("commons-collections"),
            "{gradle_tight}"
        );

        // 3. Cargo: `critical-section` crate is NEVER false-positived, while `(yanked)` / `(deprecated)` ARE pinned!
        let mut cargo_lines = vec![
            "my-svc v0.1.0 (/workspace/my-svc)".to_owned(),
            "├── tokio v1.40.0".to_owned(),
        ];
        for i in 0..16 {
            cargo_lines.push(format!("│   ├── helper-{i} v0.1.{i}"));
        }
        cargo_lines.push("│   ├── critical-section v1.1.2".to_owned());
        let cargo_yanked_line = cargo_lines.len() + 1;
        cargo_lines.push("│   └── old-tls v0.2.0 (yanked)".to_owned());
        cargo_lines.push("└── anyhow v1.0.89".to_owned());
        let cargo_raw = cargo_lines.join("\n") + "\n";
        let cargo_out = format_words(&["cargo", "tree"], &cargo_raw, 4096)
            .expect("cargo tree with deep yanked crate should compact");
        assert!(
            !cargo_out.contains("critical-section"),
            "critical-section must NOT be flagged as a problem:\n{cargo_out}"
        );
        assert!(
            cargo_out.contains(&format!(
                "old-tls v0.2.0 (yanked) [stdout:{cargo_yanked_line}]"
            )),
            "{cargo_out}"
        );

        // 4. Poetry & Composer deep circular dependencies + abandoned/deprecated annotations pinned!
        let mut poetry_lines = vec![
            "fastapi 0.115.0 FastAPI framework".to_owned(),
            "├── starlette >=0.38.0,<0.41.0".to_owned(),
        ];
        for i in 0..16 {
            poetry_lines.push(format!("│   ├── sub-dep-{i} >=1.{i}.0"));
        }
        let poetry_circ_line = poetry_lines.len() + 1;
        poetry_lines
            .push("│   └── fastapi >=0.115.0 (circular dependency aborted here)".to_owned());
        poetry_lines.push("└── pydantic >=2.9.0".to_owned());
        let poetry_raw = poetry_lines.join("\n") + "\n";
        let poetry_out = format_words(&["poetry", "show", "--tree"], &poetry_raw, 4096)
            .expect("poetry tree with deep circular dep should compact");
        assert!(
            poetry_out.contains(&format!(
                "fastapi >=0.115.0 (circular dependency aborted here) [stdout:{poetry_circ_line}]"
            )),
            "{poetry_out}"
        );

        let mut comp_lines = vec![
            "laravel/framework v11.20.0 The Laravel Framework".to_owned(),
            "├── symfony/http-kernel ^7.0".to_owned(),
        ];
        for i in 0..16 {
            comp_lines.push(format!("│   ├── symfony/pkg-{i} ^7.0"));
        }
        let comp_abandoned_line = comp_lines.len() + 1;
        comp_lines.push("│   └── swiftmailer/swiftmailer ^6.0 (abandoned)".to_owned());
        comp_lines.push("└── nesbot/carbon ^3.0".to_owned());
        let comp_raw = comp_lines.join("\n") + "\n";
        let comp_out = format_words(&["composer", "show", "--tree"], &comp_raw, 4096)
            .expect("composer tree with deep abandoned dep should compact");
        assert!(
            comp_out.contains(&format!(
                "swiftmailer/swiftmailer ^6.0 (abandoned) [stdout:{comp_abandoned_line}]"
            )),
            "{comp_out}"
        );

        // 5. Dart/Flutter deep transitive `->` version resolution + `(deprecated)` pinned!
        let mut pub_lines = vec![
            "Dart SDK 3.5.4".to_owned(),
            "Flutter SDK 3.24.5".to_owned(),
            "my_app 1.0.0+1".to_owned(),
            "├── flutter 0.0.0".to_owned(),
        ];
        for i in 0..14 {
            pub_lines.push(format!("│   ├── dep_{i} 1.0.{i}"));
        }
        let pub_arrow_line = pub_lines.len() + 1;
        pub_lines.push("│   ├── http 0.13.6 -> 1.2.2".to_owned());
        let pub_dep_line = pub_lines.len() + 1;
        pub_lines.push("│   └── pedantic 1.11.1 (deprecated)".to_owned());
        pub_lines.push("└── dio 5.7.0".to_owned());
        let pub_raw = pub_lines.join("\n") + "\n";
        let pub_out = format_words(&["flutter", "pub", "deps"], &pub_raw, 4096)
            .expect("flutter pub deps with deep -> upgrade and deprecated pkg should compact");
        if std::env::var_os("JUSTLESS_VIEW_BENCH").is_some() {
            println!(
                "BENCH deptree_flutter_pub_conflicts: {} B -> {} B ({:.1}%)",
                pub_raw.len(),
                pub_out.len(),
                100.0 * (1.0 - pub_out.len() as f64 / pub_raw.len() as f64)
            );
        }
        assert!(
            pub_out.contains(&format!("http (0.13.6 -> 1.2.2 [stdout:{pub_arrow_line}])")),
            "{pub_out}"
        );
        assert!(
            pub_out.contains(&format!(
                "pedantic 1.11.1 (deprecated) [stdout:{pub_dep_line}]"
            )),
            "{pub_out}"
        );

        // 6. dotnet NuGet `NU1904` / `NU1605` diagnostic lines pinned at top!
        let mut dotnet_lines = vec![
            "NU1904: Warning As Error: Package 'System.Text.Json' 6.0.0 has a known critical severity vulnerability".to_owned(),
            "NU1605: Detected package downgrade: System.Memory from 4.5.5 to 4.5.4".to_owned(),
            "Project 'Billing.Api' has the following package references".to_owned(),
            "   [net8.0]: ".to_owned(),
            "   Top-level Package                 Requested   Resolved".to_owned(),
            "   > Serilog                         4.0.1       4.0.1   ".to_owned(),
            "   Transitive Package                Resolved".to_owned(),
        ];
        for i in 0..16 {
            dotnet_lines.push(format!("   > Microsoft.Extensions.Pkg{i}       8.0.{i}"));
        }
        let dotnet_raw = dotnet_lines.join("\n") + "\n";
        let dotnet_out = format_words(
            &["dotnet", "list", "package", "--include-transitive"],
            &dotnet_raw,
            4096,
        )
        .expect("dotnet list package with NU1904/NU1605 should compact");
        assert!(
            dotnet_out.contains("NU1904:") && dotnet_out.contains("[stdout:1]"),
            "{dotnet_out}"
        );
        assert!(
            dotnet_out.contains("NU1605:") && dotnet_out.contains("[stdout:2]"),
            "{dotnet_out}"
        );
    }

    #[test]
    fn deep_1000_node_monorepo_forward_and_inverted_linear_time_no_stack_overflow() {
        // 1. 1,000-node deeply nested monorepo forward tree (UTF-8 BOM + 20 workspace roots
        //    + a depth-500 linear dependency chain + duplicate versions + inline conflict).
        let mut forward = String::from("\u{feff}ws-root-00 v1.0.0 (/work/crates/ws-root-00)\n");
        let mut line_no = 1usize;
        // Deep depth-500 chain under ws-root-00's first direct dep (tests O(N) TreeBuilder pop!).
        for depth in 0..500usize {
            let gutter = "    ".repeat(depth);
            let tag = if depth == 499 {
                " (circular dependency)"
            } else {
                ""
            };
            let _ = writeln!(
                forward,
                "{gutter}└── chain-pkg-{depth:03} v1.0.{}{tag}",
                depth % 3
            );
            line_no += 1;
        }
        let conflict_line = line_no;
        // Plus 19 additional workspace roots with 26 deps each (~500 more nodes) + a duplicate crate.
        for r in 1..20usize {
            let _ = writeln!(
                forward,
                "\nws-root-{r:02} v1.0.0 (/work/crates/ws-root-{r:02})"
            );
            line_no += 2;
            for d in 0..25usize {
                let ver = if d == 0 && r == 10 {
                    "v2.1.0"
                } else {
                    "v1.0.0"
                };
                let name = if d == 0 {
                    "shared-core".to_owned()
                } else {
                    format!("mod-{r:02}-dep-{d:02}")
                };
                let _ = writeln!(forward, "├── {name} {ver}");
                line_no += 1;
            }
            let _ = writeln!(forward, "└── leaf-{r:02} v0.1.0");
            line_no += 1;
        }
        assert!(line_no >= 1_000, "line_no={line_no}");

        let t0 = std::time::Instant::now();
        let fwd_out = format_words(&["cargo", "tree", "--workspace"], &forward, 8192)
            .expect("1,000-node monorepo forward tree should compact");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(3),
            "forward 1,000-node tree took {:?}",
            t0.elapsed()
        );
        assert!(fwd_out.len() <= 8192, "len={}", fwd_out.len());
        assert!(
            fwd_out.contains(&format!("[stdout:{conflict_line}]")),
            "deep cycle/conflict at depth 500 must be pinned:\n{fwd_out}"
        );
        assert!(
            fwd_out.contains("shared-core (v1.0.0") && fwd_out.contains("v2.1.0"),
            "multi-version duplicate must be surfaced:\n{fwd_out}"
        );
        // Subtree line range on ws-root-00's deep chain must reach exact `conflict_line`!
        assert!(
            fwd_out.contains(&format!("[stdout:2-{conflict_line}]")),
            "exact O(N)-propagated subtree span required:\n{fwd_out}"
        );

        // 2. 1,000-node deeply nested inverted `cargo tree -i` chain — previously recursive
        //    `dfs_reverse_chains` would risk stack overflow on small stacks; iterative DFS
        //    handles depth 1,000+ effortlessly in linear time!
        let mut inverted = String::from("target-crate v1.2.3\n");
        for depth in 0..1_000usize {
            let gutter = "    ".repeat(depth);
            let _ = writeln!(inverted, "{gutter}└── caller-{depth:04} v0.1.0");
        }
        // Add a second shallow branch with 120 sibling leaves sharing prefix (tests O(N) grouping!).
        let _ = writeln!(inverted, "\ntarget-crate v1.2.3");
        let _ = writeln!(inverted, "└── shared-mid v1.0.0");
        for leaf in 0..120usize {
            let _ = writeln!(inverted, "    ├── service-{leaf:03} v1.0.0");
        }

        let t1 = std::time::Instant::now();
        let inv_out = format_words(&["cargo", "tree", "-i", "target-crate"], &inverted, 8192)
            .expect("1,000-deep inverted tree should compact without stack overflow");
        assert!(
            t1.elapsed() < std::time::Duration::from_secs(3),
            "inverted 1,000-deep tree took {:?}",
            t1.elapsed()
        );
        assert!(inv_out.len() <= 8192, "len={}", inv_out.len());
        assert!(inv_out.contains("target-crate v1.2.3"), "{inv_out}");
        assert!(inv_out.contains("121 reverse paths"), "{inv_out}");
        assert!(
            inv_out.contains("caller-0000 v0.1.0")
                && inv_out.contains("caller-0999 v0.1.0")
                && inv_out.contains("(+990 hops)"),
            "{inv_out}"
        );
        assert!(inv_out.contains("shared-mid v1.0.0 -> {"), "{inv_out}");

        // 3. Cycle & conflict preservation across npm, Maven, pipdeptree, and cargo `--prefix depth`.
        let mut npm_cyc = String::from("monorepo@1.0.0 /work\n");
        for i in 0..14 {
            let _ = writeln!(npm_cyc, "├── pkg-{i:02}@1.0.0");
            let _ = writeln!(npm_cyc, "│   ├── sub-{i:02}-a@1.0.0");
            let _ = writeln!(npm_cyc, "│   ├── sub-{i:02}-b@1.0.0");
            let _ = writeln!(npm_cyc, "│   └── sub-{i:02}-c@1.0.0");
        }
        npm_cyc.push_str("├── UNMET PEER DEPENDENCY react@^19.0.0\n");
        npm_cyc.push_str("└── cycle-a@1.0.0 (circular dependency)\n");
        let npm_out = format_words(&["npm", "ls"], &npm_cyc, 4096)
            .expect("npm ls with unmet peer & cycle should compact");
        assert!(
            npm_out.contains("UNMET PEER DEPENDENCY react@^19.0.0"),
            "{npm_out}"
        );
        assert!(
            npm_out.contains("cycle-a@1.0.0 (circular dependency)"),
            "{npm_out}"
        );

        let mut cargo_depth = String::from("0my-app v0.1.0\n");
        for i in 0..16 {
            let _ = writeln!(cargo_depth, "1dep-{i:02} v1.0.0");
            let _ = writeln!(cargo_depth, "2sub-{i:02}-a v0.1.0");
            let _ = writeln!(cargo_depth, "2sub-{i:02}-b v0.1.0");
            let _ = writeln!(cargo_depth, "2sub-{i:02}-c v0.1.0");
        }
        cargo_depth.push_str("1bad-loop v0.2.0 (cyclic)\n");
        let depth_out = format_words(&["cargo", "tree", "--prefix", "depth"], &cargo_depth, 4096)
            .expect("cargo tree --prefix depth with cyclic annotation should compact");
        assert!(
            depth_out.contains("bad-loop v0.2.0 (cyclic)"),
            "{depth_out}"
        );
    }

    #[test]
    fn pnpm_why_bun_pm_ls_uv_universal_and_deep_fanout_edge_cases() {
        // 1. Detection for `pnpm why` and `bun pm ls` (plus fail-closed bypasses).
        for supported in [
            &["pnpm", "why", "debug"][..],
            &["pnpm", "-r", "why", "semver"][..],
            &["pnpm", "-F", "@acme/web", "why", "--dev", "chalk"][..],
            &["bun", "pm", "ls"][..],
            &["bun", "pm", "ls", "--all"][..],
            &["bun", "--cwd", "apps/web", "pm", "ls", "-a"][..],
        ] {
            assert!(is_supported(supported), "expected supported: {supported:?}");
        }
        for rejected in [
            &["pnpm", "why", "debug", "--json"][..],
            &["pnpm", "why", "debug", "--parseable"][..],
            &["pnpm", "why", "debug", "--long"][..],
            &["bun", "pm", "ls", "--json"][..],
            &["bun", "pm", "ls", "--help"][..],
            &["bun", "--cwd", "/tmp", "pm", "ls"][..],
            &["bun", "--cwd", "../outside", "pm", "ls"][..],
        ] {
            assert!(!is_supported(rejected), "expected rejected: {rejected:?}");
        }

        // 2. Real `pnpm why debug` with `peer` / `optional` suffixes, workspace roots,
        //    and conflicting versions of `debug`.
        let pnpm_why_raw = "\
Legend: production dependency, optional only, dev only

@acme/web@1.0.0 /workspace/apps/web (PRIVATE)

dependencies:
express 4.21.1
├─┬ body-parser 1.20.3
│ ├── bytes 3.1.2
│ └── debug 2.6.9
├─┬ finalhandler 1.3.1
│ └── debug 2.6.9
└── send 0.19.0
  └── debug 2.6.9

devDependencies:
eslint 9.12.0
├─┬ @eslint/eslintrc 3.1.0
│ ├── debug 4.3.7
│ └── ignore 5.3.2
├─┬ @eslint/js 9.12.0
│ └── debug 4.3.7 peer
└── eslint-plugin-react 7.37.1(eslint@9.12.0)
  └── debug 4.3.7 optional
";
        let pw_out = format_words(&["pnpm", "why", "debug"], pnpm_why_raw, 4000)
            .expect("pnpm why should compact");
        assert!(pw_out.len() < pnpm_why_raw.len(), "{pw_out}");
        assert!(pw_out.starts_with("pnpm why: @acme/web@1.0.0"), "{pw_out}");
        assert!(
            pw_out.contains("debug (2.6.9 [stdout:9], 4.3.7 [stdout:18])"),
            "duplicate debug versions must surface:\n{pw_out}"
        );
        assert!(
            pw_out.contains("express@4.21.1 (+5 transitive) [stdout:6-13]"),
            "{pw_out}"
        );
        assert!(
            pw_out.contains("eslint@9.12.0 [dev] (+5 transitive) [stdout:16-23]"),
            "{pw_out}"
        );

        // 3. Real `bun pm ls --all` with `/workspace/... node_modules (N)` root and nested deps.
        let bun_raw = "\
/workspace/my-app node_modules (48)
├── axios@1.7.7
│   ├── follow-redirects@1.15.9
│   ├── form-data@4.0.1
│   └── proxy-from-env@1.1.0
├── express@4.21.1
│   ├── accepts@1.3.8
│   ├── body-parser@1.20.3
│   │   ├── bytes@3.1.2
│   │   └── debug@2.6.9
│   └── send@0.19.0
│       └── debug@2.6.9
├── vite@5.4.10
│   ├── esbuild@0.21.5
│   ├── postcss@8.4.47
│   ├── rollup@4.24.0
│   └── debug@4.3.7
└── zod@3.23.8
";
        let bun_out = format_words(&["bun", "pm", "ls", "--all"], bun_raw, 4000)
            .expect("bun pm ls --all should compact");
        assert!(bun_out.len() < bun_raw.len(), "{bun_out}");
        assert!(bun_out.starts_with("bun pm ls: my-app"), "{bun_out}");
        assert!(
            bun_out.contains("debug (2.6.9 [stdout:10], 4.3.7 [stdout:17])"),
            "{bun_out}"
        );
        assert!(
            bun_out.contains("express@4.21.1 (+5 transitive) [stdout:6-12]"),
            "{bun_out}"
        );

        // 4. `uv tree` universal output with PEP 508 platform markers, `(*)` dedup,
        //    combined `(group: ...)` + `(extra: ...)`, and cycle footer note.
        let uv_univ = "\
my-api v0.2.0
├── fastapi v0.115.4
│   ├── pydantic v2.9.2
│   │   ├── annotated-types v0.7.0
│   │   ├── pydantic-core v2.23.4
│   │   └── typing-extensions v4.12.2 (python_full_version < '3.12')
│   └── starlette v0.41.2
│       └── anyio v4.6.2
│           ├── idna v3.10
│           └── sniffio v1.3.1
├── uvicorn[standard] v0.32.0 (group: prod) (extra: http)
│   ├── colorama v0.4.6 (sys_platform == 'win32')
│   ├── uvloop v0.21.0 (sys_platform != 'win32')
│   └── anyio v4.6.2 (*)
└── pytest v8.3.3 (group: dev)
    ├── colorama v0.4.6 (sys_platform == 'win32') (*)
    ├── iniconfig v2.0.0
    ├── packaging v24.1
    └── pluggy v1.5.0
(*) Package tree already displayed
(*) Package tree is a cycle and cannot be shown
";
        let uv_out =
            format_words(&["uv", "tree"], uv_univ, 4000).expect("universal uv tree should compact");
        assert!(uv_out.len() < uv_univ.len(), "{uv_out}");
        assert!(uv_out.contains("2 deduped"), "{uv_out}");
        assert!(
            uv_out.contains("uvicorn[standard] v0.32.0 [prod, extra:http]"),
            "{uv_out}"
        );
        assert!(
            uv_out.contains("(*) Package tree is a cycle and cannot be shown [stdout:21]"),
            "cycle warning must be pinned:\n{uv_out}"
        );

        // 5. `go mod graph` with local single-word root (`module myapp`) and Go 1.22+
        //    `go@1.xx` / `toolchain@go1.xx` pseudo-modules excluded from duplicate noise.
        let mut go_raw = String::from(
            "myapp go@1.22.5\n\
             myapp toolchain@go1.22.5\n\
             myapp github.com/acme/a@v1.0.0\n\
             myapp github.com/acme/b@v2.0.0\n\
             github.com/acme/a@v1.0.0 go@1.19\n\
             github.com/acme/b@v2.0.0 go@1.21\n",
        );
        for i in 0..40 {
            let _ = writeln!(
                go_raw,
                "github.com/acme/a@v1.0.0 github.com/shared/lib-{i:02}@v1.0.0"
            );
            let _ = writeln!(
                go_raw,
                "github.com/acme/b@v2.0.0 github.com/shared/lib-{i:02}@v1.0.0"
            );
        }
        let go_out = format_words(&["go", "mod", "graph"], &go_raw, 4000)
            .expect("go mod graph with bare root and go@1.xx should compact");
        assert!(go_out.starts_with("go mod graph: myapp"), "{go_out}");
        assert!(
            !go_out.contains("duplicates ("),
            "go@1.xx pseudo-modules must not pollute duplicates:\n{go_out}"
        );

        // 6. Pathological deep fan-out `cargo tree -i` (depth 2,000 + 2,000 sibling leaves = 4,000 nodes)
        //    verifying O(N) collection & SharedPrefix grouping without O(N²) blowup!
        let mut deep_fan = String::from("core-leaf v0.1.0\n");
        for d in 0..2_000usize {
            let gutter = "    ".repeat(d);
            let _ = writeln!(deep_fan, "{gutter}└── hop-{d:04} v1.0.0");
        }
        let leaf_gutter = "    ".repeat(2_000);
        for k in 0..2_000usize {
            let branch = if k == 1_999 { "└──" } else { "├──" };
            let _ = writeln!(deep_fan, "{leaf_gutter}{branch} app-{k:04} v0.1.0");
        }
        let started = std::time::Instant::now();
        let df_out = format_words(&["cargo", "tree", "-i", "core-leaf"], &deep_fan, 4096)
            .expect("deep fan-out inverted tree should compact in O(N)");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "deep fan-out took {:?}",
            started.elapsed()
        );
        assert!(df_out.contains("2000 reverse paths"), "{df_out}");
        assert!(df_out.contains("… (+1991 hops)"), "{df_out}");
        assert!(df_out.contains("[stdout:2-4001]"), "{df_out}");
    }

    #[test]
    fn dotnet_deprecated_auto_referenced_preserves_full_reason_and_utf8_safety() {
        // 1. `(A)` row with short spacing before `Reason(s)`: previously `line.len() - rest_after_resolved.len()`
        //    shifted right by the stripped `"   (A)"` bytes and silently truncated `Critical Bugs`!
        let dep_raw = concat!(
            "Project `MyApp` has the following deprecated packages\n",
            "   [net8.0]:\n",
            "   Top-level Package      Requested   Resolved   Reason(s)         Alternative\n",
            "   > Legacy.Alpha         1.0.0       1.0.0      Critical Bugs     Modern.Alpha >= 2.0.0   (A)\n",
            "   > Legacy.Beta          1.0.0       1.0.0      Legacy                                    (A)\n",
            "   > Legacy.Utf8          1.0.0       1.0.0      Échec critique    Modern.Utf8 >= 2.0.0    (A)\n",
        );
        let hdr = parse_dotnet_table_header(
            "   Top-level Package      Requested   Resolved   Reason(s)         Alternative",
        )
        .expect("header parses");

        let alpha = parse_dotnet_pkg_row(
            "   > Legacy.Alpha         1.0.0       1.0.0      Critical Bugs     Modern.Alpha >= 2.0.0   (A)",
            hdr,
            4,
        )
        .expect("alpha row parses");
        assert!(alpha.auto_referenced);
        assert_eq!(alpha.deprecation_reason.as_deref(), Some("Critical Bugs"));
        assert_eq!(alpha.alternative.as_deref(), Some("Modern.Alpha >= 2.0.0"));

        let beta = parse_dotnet_pkg_row(
            "   > Legacy.Beta          1.0.0       1.0.0      Legacy                                    (A)",
            hdr,
            5,
        )
        .expect("beta row parses");
        assert!(beta.auto_referenced);
        assert_eq!(beta.deprecation_reason.as_deref(), Some("Legacy"));
        assert_eq!(beta.alternative, None);

        // 2. Direct multibyte UTF-8 panic reproducer: stripping `   (A)` shifts old offset right into
        //    the middle of `É` (`0xC3 0x89`) immediately after `Resolved`.
        let utf8_tight = "   > Pkg.Utf8             1.0.0       1.0.0      ÉÉÉÉ              Modern.Utf8 >= 2.0.0 (A)";
        let utf8_row = parse_dotnet_pkg_row(utf8_tight, hdr, 6).expect("utf8 row parses");
        assert!(utf8_row.auto_referenced);
        assert_eq!(utf8_row.deprecation_reason.as_deref(), Some("ÉÉÉÉ"));
        assert_eq!(
            utf8_row.alternative.as_deref(),
            Some("Modern.Utf8 >= 2.0.0")
        );

        let dep_out = format_words(
            &["dotnet", "list", "package", "--deprecated"],
            dep_raw,
            4000,
        )
        .expect("dotnet deprecated with (A) rows should compact");
        assert!(
            dep_out
                .contains("Legacy.Alpha 1.0.0 — Critical Bugs -> Modern.Alpha >= 2.0.0 [stdout:4]"),
            "{dep_out}"
        );
        assert!(
            dep_out.contains("Legacy.Beta 1.0.0 — Legacy [stdout:5]"),
            "{dep_out}"
        );
        assert!(
            dep_out
                .contains("Legacy.Utf8 1.0.0 — Échec critique -> Modern.Utf8 >= 2.0.0 [stdout:6]"),
            "{dep_out}"
        );
    }
}
