//! `justless map`: a budgeted orientation report built from the repository
//! index. It reads no source files, apart from the Python modules whose imports
//! from their own package `--cycles` follows to submodules, so its cost is the
//! index refresh plus a few linear passes over symbols and links.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{IsTerminal, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Arg, ArgMatches, Command};
use serde_json::{Map, Value, json};

use crate::cargo_cmd::clip_name;
use crate::context::{CachedSource, Report, Since, SourceCache, relationship};
use crate::index::{Definition, Edge, Fingerprint, Index, RustModuleInfo};
use justless_core::workspace::{Location, Workspace, display_path, shell_path};
use justless_syntax::idl_graph::IdlLanguage;
use justless_syntax::polyglot::Grammar;
use justless_syntax::rust_syntax::Kind;

const NAME_BYTES: usize = 80;
const RANKED: usize = 48;
const MAX_RANKED: usize = 256;

/// Priority order when fitting `map` sections into a tight budget without bridges:
/// areas, hubs (scheduled twice per round so core types fill out the architecture map),
/// entry points, cross-area links, tests, then communities. Visual rendering
/// still follows the natural section order.
const MAP_ORDER: [usize; 7] = [0, 1, 4, 3, 5, 1, 2];

/// Priority order when a non-empty `Bridges` section sits at index 3 (between
/// communities and cross-area links).
const MAP_ORDER_WITH_BRIDGES: [usize; 8] = [0, 1, 5, 4, 3, 6, 1, 2];

/// Priority order for `map --explain SYMBOL`: cross-community bridges, callers,
/// dependencies, then reachable tests.
const EXPLAIN_ORDER: [usize; 4] = [0, 1, 2, 3];

pub fn command() -> Command<'static> {
    Command::new("map")
        .about("Orient in the repository: areas, hubs, communities, bridges, cross-area links, entry points and tests")
        .arg(justless_core::cli_args::budget().alias("max-bytes"))
        .arg(
            Arg::new("explain")
                .long("explain")
                .takes_value(true)
                .value_name("SYMBOL")
                .help("Explain one symbol's architectural role, centrality, community, bridges and impact"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .conflicts_with("html")
                .help("Print the selected items as JSON"),
        )
        .arg(
            Arg::new("html")
                .long("html")
                .conflicts_with("json")
                .help("Open a self-contained offline interactive HTML graph explorer on localhost (or print HTML when piped / with --out -)"),
        )
        .arg(
            Arg::new("out")
                .long("out")
                .takes_value(true)
                .allow_invalid_utf8(true)
                .value_name("PATH")
                .requires("html")
                .conflicts_with_all(&["serve", "port", "no-open"])
                .help("With --html, write the HTML explorer to PATH (use - for stdout)"),
        )
        .arg(
            Arg::new("serve")
                .long("serve")
                .requires("html")
                .conflicts_with("out")
                .help("With --html, serve on localhost and open in a browser even when stdout is not a terminal"),
        )
        .arg(
            Arg::new("port")
                .long("port")
                .takes_value(true)
                .value_name("PORT")
                .requires("html")
                .conflicts_with("out")
                .help("With --html, TCP port on 127.0.0.1 for the local server (default: auto)"),
        )
        .arg(
            Arg::new("no-open")
                .long("no-open")
                .requires("html")
                .conflicts_with("out")
                .help("With --html, serve on localhost without opening a browser"),
        )
        .arg(
            Arg::new("cycles")
                .long("cycles")
                .conflicts_with_all(&["html", "explain", "changed", "unused"])
                .help("List circular imports between files, shortest first"),
        )
        .arg(
            Arg::new("unused")
                .long("unused")
                .conflicts_with_all(&["html", "explain", "cycles", "changed"])
                .help("List symbols with no indexed callers or references (private first, then exported)"),
        )
        .arg(
            Arg::new("changed")
                .long("changed")
                .requires("html")
                .conflicts_with_all(&["cycles", "json"])
                .help("With --html, show the blast radius of the Git changes: changed symbols, their callers and tests"),
        )
        .arg(
            Arg::new("staged")
                .long("staged")
                .requires("changed")
                .conflicts_with("base")
                .help("With --changed, use staged changes"),
        )
        .arg(justless_core::cli_args::base_arg().requires("changed").conflicts_with("staged"))
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<()> {
    let budget = justless_core::cli_args::context_budget(workspace, matches)?;
    let index = Index::open(workspace)?;
    run_with_index(workspace, &index, matches, budget)
}

pub fn run_with_index(
    workspace: &Workspace,
    index: &Index,
    matches: &ArgMatches,
    budget: usize,
) -> Result<()> {
    if matches.is_present("html") {
        let focus = matches
            .value_of("explain")
            .map(|symbol| index.select(symbol))
            .transpose()?;
        let changed = matches
            .is_present("changed")
            .then(|| changed_view(workspace, index, matches))
            .transpose()?;
        let title = workspace
            .root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("repository");
        let rendered = build_html_with_workspace(
            Some(workspace),
            index,
            title,
            &workspace.invocation().files,
            focus,
            changed.as_ref(),
        );
        if let Some(note) = changed.as_ref().and_then(|view| view.note.as_deref()) {
            eprintln!("justless: {note}");
        }
        let out = matches.value_of_os("out");
        let out_is_stdout = out.is_some_and(|p| p == "-");
        let port = match matches.value_of("port") {
            Some(raw) => raw
                .parse::<u16>()
                .with_context(|| format!("invalid --port value: {raw}"))?,
            None => 0,
        };
        let serve = matches.is_present("serve")
            || matches.is_present("port")
            || matches.is_present("no-open")
            || (out.is_none() && std::io::stdout().is_terminal());
        let summary_suffix = html_summary_suffix(&rendered);
        if serve {
            let listener = TcpListener::bind(("127.0.0.1", port))
                .with_context(|| format!("bind local map server on 127.0.0.1:{port}"))?;
            let addr = listener.local_addr()?;
            let url = format!("http://{addr}/");
            let status = format!(
                "Serving map at {url} · {summary_suffix}\nPress Ctrl-C to stop. (Use --out FILE to save HTML, or --out - for stdout.)\n"
            );
            justless_state::history::record_graph_files(
                workspace,
                "map",
                status.len() as u64,
                rendered.referenced_files.iter().map(String::as_str),
            );
            {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(status.as_bytes())?;
                stdout.flush()?;
            }
            if !matches.is_present("no-open") {
                open_browser(&url);
            }
            serve_html_listener(listener, Arc::new(rendered.html), None)?;
            return Ok(());
        }
        let shown_bytes = if let Some(out) = out.filter(|_| !out_is_stdout) {
            let path = Path::new(out);
            write_page(workspace, path, &rendered.html)?;
            let status = format!(
                "Wrote {} · {} bytes · {summary_suffix}\n",
                path.display(),
                rendered.html.len(),
            );
            std::io::stdout().lock().write_all(status.as_bytes())?;
            status.len() as u64
        } else {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(rendered.html.as_bytes())?;
            stdout.flush()?;
            rendered.html.len() as u64
        };
        justless_state::history::record_graph_files(
            workspace,
            "map",
            shown_bytes,
            rendered.referenced_files.iter().map(String::as_str),
        );
        return Ok(());
    }
    let json = matches.is_present("json");
    if matches.is_present("cycles") {
        return cycles(workspace, index, budget, json);
    }
    if matches.is_present("unused") {
        return unused(workspace, index, budget, json);
    }
    if let Some(symbol) = matches.value_of("explain") {
        return explain(workspace, index, symbol, budget, json);
    }
    let (header, sections, order, summary) = build(index, budget);
    // `--root` for `expand` also serves `query` and `affected`.
    let footer = [format!(
        "Next: {} expand FILE NAME, query NAME or affected NAME",
        workspace.invocation().files
    )];
    let (shown_bytes, shown) = emit_measured(
        &header,
        &sections,
        &footer,
        order,
        Fill::RoundRobin,
        budget,
        json.then_some(summary),
    )?;
    let files = collect_section_files(&sections, &shown);
    justless_state::history::record_graph_files(workspace, "map", shown_bytes, files);
    Ok(())
}

fn html_summary_suffix(rendered: &HtmlOutput) -> String {
    let comms = if rendered.communities == 1 {
        "1 community".to_owned()
    } else {
        format!("{} communities", rendered.communities)
    };
    let roles = match rendered.roles {
        Some([changed, impacted, context]) => {
            format!(" · {changed} changed, {impacted} impacted, {context} context")
        }
        None => String::new(),
    };
    format!(
        "{} · {} · {comms}{roles}",
        plural(rendered.nodes, "node"),
        plural(rendered.edges, "edge"),
    )
}

/// Best-effort launch of the system default browser for `url`, ignoring errors
/// on headless or remote environments where no browser is available.
fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = ProcessCommand::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = ProcessCommand::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = ProcessCommand::new("xdg-open");
        c.arg(url);
        c
    };
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn serve_html_listener(
    listener: TcpListener,
    html: Arc<String>,
    max_requests: Option<usize>,
) -> Result<()> {
    let mut handled = 0usize;
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let page = Arc::clone(&html);
        if max_requests.is_some() {
            handle_html_connection(stream, &page);
            handled += 1;
            if max_requests.is_some_and(|limit| handled >= limit) {
                break;
            }
        } else {
            std::thread::spawn(move || handle_html_connection(stream, &page));
        }
    }
    Ok(())
}

fn handle_html_connection(mut stream: TcpStream, html: &str) {
    let timeout = Some(Duration::from_secs(5));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let mut buf = [0u8; 8192];
    let Ok(n) = stream.read(&mut buf) else {
        return;
    };
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut parts = req.lines().next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or(target);
    let (status, content_type, body): (&str, &str, &[u8]) = match (method, path) {
        ("GET" | "HEAD", "/" | "/index.html") => {
            ("200 OK", "text/html; charset=utf-8", html.as_bytes())
        }
        ("GET" | "HEAD", "/favicon.ico") => ("204 No Content", "image/x-icon", b""),
        ("GET" | "HEAD", _) => ("404 Not Found", "text/plain; charset=utf-8", b"Not Found\n"),
        _ => (
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            b"Method Not Allowed\n",
        ),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    if method != "HEAD" && !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

/// Writes a `map --html` page to `out`, a path from the current folder, as a
/// temporary file beside it renamed over it, so the write never follows a
/// symlink and no reader sees half a page. Refuses a symlink or any other file
/// that is not a regular file at `out`, a path in `.git/` or `.justless/`, and
/// a path in the workspace whose folder resolves outside it.
fn write_page(workspace: &Workspace, out: &Path, html: &str) -> Result<()> {
    let refuse = |why: &str| anyhow::anyhow!("refusing to write {}: {why}", out.display());
    let failed = || format!("could not write {}", out.display());
    let name = out.file_name().ok_or_else(|| refuse("it names no file"))?;
    let typed = crate::find::lexical(&if out.is_absolute() {
        out.to_path_buf()
    } else {
        std::env::current_dir()
            .and_then(|cwd| cwd.canonicalize())
            .with_context(failed)?
            .join(out)
    });
    // Git's and Justless's folders, below the root for a path in the workspace.
    let tool_folder = |path: &Path| {
        let path = path.strip_prefix(&workspace.root).unwrap_or(path);
        path.components().find_map(|part| match part {
            Component::Normal(part) => [".git", ".justless"]
                .into_iter()
                .find(|tool| part.eq_ignore_ascii_case(tool)),
            _ => None,
        })
    };
    if let Some(tool) = tool_folder(&typed) {
        return Err(refuse(&format!("it is inside {tool}/")));
    }
    let folder = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()
        .with_context(failed)?;
    if typed.starts_with(&workspace.root) && !folder.starts_with(&workspace.root) {
        return Err(refuse("its folder is outside the workspace"));
    }
    let target = folder.join(name);
    if let Some(tool) = tool_folder(&target) {
        return Err(refuse(&format!("it is inside {tool}/")));
    }
    // Renaming over a folder, a FIFO or a device would not write into it.
    let existing = std::fs::symlink_metadata(&target).ok();
    match &existing {
        Some(metadata) if metadata.file_type().is_symlink() => {
            return Err(refuse("it is a symlink"));
        }
        Some(metadata) if !metadata.is_file() => {
            return Err(refuse("it is not a regular file"));
        }
        _ => {}
    }
    // Created as `fs::write` creates a file, then given the permissions of the
    // file it replaces.
    #[cfg(unix)]
    let created = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666))
        .tempfile_in(&folder);
    #[cfg(not(unix))]
    let created = tempfile::NamedTempFile::new_in(&folder);
    let mut temporary = created.with_context(failed)?;
    if let Some(metadata) = existing {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())
            .with_context(failed)?;
    }
    temporary.write_all(html.as_bytes()).with_context(failed)?;
    temporary
        .persist(&target)
        .map_err(|error| error.error)
        .with_context(failed)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Budgeted sections, shared with `affected`

/// A titled group of ranked report lines and their JSON equivalents.
pub struct Section {
    pub key: &'static str,
    pub title: String,
    pub lines: Vec<String>,
    pub values: Vec<Value>,
    /// Lines placed in turn with the other sections before any section grows past it.
    pub floor: usize,
    /// Ranked items left out before rendering, counted in the omissions.
    pub unlisted: usize,
}

impl Section {
    pub fn new(key: &'static str, title: String, floor: usize) -> Self {
        Self {
            key,
            title,
            lines: Vec::new(),
            values: Vec::new(),
            floor,
            unlisted: 0,
        }
    }

    pub fn push(&mut self, line: String, value: Value) {
        self.lines.push(line);
        self.values.push(value);
    }

    /// Every item, including those never turned into lines.
    fn total(&self) -> usize {
        self.lines.len() + self.unlisted
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Fill {
    /// After the floors, sections keep taking turns.
    RoundRobin,
    /// After the floors, each section fills completely in priority order.
    InOrder,
}

/// Exact byte length of `Report::CLIPPED` (`"[context budget reached]\n"`),
/// which `Report` reserves so fitted lines never trigger clipping.
const RESERVE: usize = 25;

fn more(count: usize) -> String {
    format!("  … +{count} more")
}

/// Writes the report lines for `shown` lines per section. A section with
/// nothing shown is listed on one "Not shown" line instead of under its title.
fn render(
    header: &[String],
    sections: &[Section],
    footer: &[String],
    shown: &[usize],
    sink: &mut dyn FnMut(&str),
) {
    for line in header {
        sink(line);
    }
    let mut hidden = Vec::new();
    for (section, &count) in sections.iter().zip(shown) {
        if count == 0 && section.total() > 0 {
            let heading = section.title.split(" · ").next().unwrap_or_default();
            hidden.push(format!("{heading} ({})", section.total()));
            continue;
        }
        sink(&section.title);
        for line in &section.lines[..count] {
            sink(line);
        }
        if count < section.total() {
            sink(&more(section.total() - count));
        }
    }
    if !hidden.is_empty() {
        sink(&format!(
            "Not shown: {} (raise --budget)",
            hidden.join(", ")
        ));
    }
    for line in footer {
        sink(line);
    }
}

/// How many lines of each section fit within `budget`. Sections take turns in
/// `order` up to their floors, then fill as `fill` directs.
fn fit(
    header: &[String],
    sections: &[Section],
    footer: &[String],
    order: &[usize],
    fill: Fill,
    budget: usize,
) -> Vec<usize> {
    let budget = budget.saturating_sub(RESERVE);
    let grow = |section: usize, shown: &mut Vec<usize>| {
        if shown[section] >= sections[section].lines.len() {
            return false;
        }
        shown[section] += 1;
        let mut size = 0;
        render(header, sections, footer, shown, &mut |line| {
            size += line.len() + 1
        });
        if size > budget {
            shown[section] -= 1;
        }
        size <= budget
    };
    let mut shown = vec![0; sections.len()];
    let rounds = |limit: &dyn Fn(&Section) -> usize, shown: &mut Vec<usize>| loop {
        let mut progress = false;
        for &section in order {
            if shown[section] < limit(&sections[section]) {
                progress |= grow(section, shown);
            }
        }
        if !progress {
            break;
        }
    };
    rounds(&|section| section.floor, &mut shown);
    match fill {
        Fill::RoundRobin => rounds(&|_| usize::MAX, &mut shown),
        Fill::InOrder => {
            for &section in order {
                while grow(section, &mut shown) {}
            }
        }
    }
    shown
}

/// Prints the header, each section's fitted lines and the footer, or the same
/// selection as JSON merged into `json`, and returns the bytes printed and how
/// many lines of each section were shown.
pub fn emit_measured(
    header: &[String],
    sections: &[Section],
    footer: &[String],
    order: &[usize],
    fill: Fill,
    budget: usize,
    json: Option<Map<String, Value>>,
) -> Result<(u64, Vec<usize>)> {
    let shown = fit(header, sections, footer, order, fill, budget);
    if let Some(mut object) = json {
        let mut omitted = Map::new();
        for (section, &count) in sections.iter().zip(&shown) {
            let values = object
                .entry(section.key)
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Value::Array(values) = values {
                values.extend_from_slice(&section.values[..count]);
            }
            let missing = section.total() - count;
            if missing > 0 {
                let total = omitted.entry(section.key).or_insert(json!(0));
                *total = json!(total.as_u64().unwrap_or(0) + missing as u64);
            }
        }
        let capped = object.get("capped") == Some(&Value::Bool(true)) || !omitted.is_empty();
        object.insert("omitted".into(), Value::Object(omitted));
        object.insert("capped".into(), Value::Bool(capped));
        let mut out = serde_json::to_string(&object)?;
        out.push('\n');
        std::io::stdout().lock().write_all(out.as_bytes())?;
        return Ok((out.len() as u64, shown));
    }
    let mut report = Report::new(budget);
    render(header, sections, footer, &shown, &mut |line| {
        report.line(line)
    });
    let text = report.into_string();
    let bytes = text.len() as u64;
    std::io::stdout().lock().write_all(text.as_bytes())?;
    Ok((bytes, shown))
}

fn collect_value_files<'a>(value: &'a Value, out: &mut BTreeSet<&'a str>) {
    match value {
        Value::Object(map) => {
            for key in ["file", "file_scope"] {
                if let Some(Value::String(file)) = map.get(key) {
                    out.insert(file.as_str());
                }
            }
            for child in map.values() {
                collect_value_files(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_value_files(item, out);
            }
        }
        _ => {}
    }
}

fn collect_section_files<'a>(sections: &'a [Section], shown: &[usize]) -> BTreeSet<&'a str> {
    let mut files = BTreeSet::new();
    for (section, &count) in sections.iter().zip(shown) {
        for value in &section.values[..count] {
            collect_value_files(value, &mut files);
        }
    }
    files
}

// ---------------------------------------------------------------------------
// Naming helpers, shared with `affected`

pub fn language(file: &str) -> Option<&'static str> {
    if Path::new(file)
        .extension()
        .is_some_and(|extension| extension == "rs")
    {
        return Some("Rust");
    }
    Grammar::for_file(file)
        .map(Grammar::name)
        .or_else(|| IdlLanguage::for_file(file).map(IdlLanguage::name))
}

/// The language the index parsed a file as, which also covers scripts named
/// by their `#!` line, tells Objective-C from MATLAB in `.m` files, and
/// detects content-sniffed OpenAPI/Swagger specs in `.yaml`/`.yml`/`.json`.
fn indexed_language(index: &Index, file: &str) -> Option<&'static str> {
    if Path::new(file)
        .extension()
        .is_some_and(|extension| extension == "rs")
    {
        return Some("Rust");
    }
    index
        .grammar(file)
        .map(Grammar::name)
        .or_else(|| index.idl_language(file).map(IdlLanguage::name))
}

/// The name an agent passes to `expand FILE NAME` or `query`: the path within
/// the file for Tree-sitter languages, and the module path within the crate for Rust.
pub fn name(definition: &Definition) -> &str {
    let qualified = definition.qualified.as_str();
    if definition.kind == "file" {
        return qualified;
    }
    if let Some(rest) = qualified
        .strip_prefix(definition.location.file.as_str())
        .and_then(|rest| rest.strip_prefix("::"))
    {
        return rest;
    }
    qualified
        .split_once("::")
        .map_or(qualified, |(_, rest)| rest)
}

fn kind(definition: &Definition) -> &str {
    if definition.test {
        "test"
    } else {
        &definition.kind
    }
}

/// `name [kind] file:start-end`, or `file:start-end [file]` for a file.
pub fn label(definition: &Definition) -> String {
    if definition.kind == "file" {
        return format!("{} [file]", definition.location);
    }
    format!(
        "{} [{}] {}",
        clip_name(name(definition), NAME_BYTES),
        kind(definition),
        definition.location
    )
}

/// `name file:start-end` without the kind, for compact lists.
fn spot(definition: &Definition) -> String {
    if definition.kind == "file" {
        return definition.location.to_string();
    }
    format!(
        "{} {}",
        clip_name(name(definition), NAME_BYTES),
        definition.location
    )
}

/// `:start` or `:start-end`, matching `Location`'s line formatting without the file path.
fn line_span(location: &Location) -> String {
    if location.start == location.end {
        format!(":{}", location.start)
    } else {
        format!(":{}-{}", location.start, location.end)
    }
}

/// Whether `dir` (ending with `/`) has at least two path segments, making
/// prefix deduplication worthwhile while keeping shallow `src/` / `tests/` paths intact.
fn is_nested_dir(dir: &str) -> bool {
    dir.ends_with('/') && dir.bytes().filter(|&b| b == b'/').count() >= 2
}

/// `name :start-end` when the enclosing file is already named earlier on the line.
fn spot_in_file(definition: &Definition) -> String {
    if definition.kind == "file" {
        return line_span(&definition.location);
    }
    format!(
        "{} {}",
        clip_name(name(definition), NAME_BYTES),
        line_span(&definition.location)
    )
}

/// `name rel:start-end` when `dir` is a nested directory prefix already shown
/// on the same line; otherwise the full `spot`.
fn spot_under_dir(definition: &Definition, dir: &str) -> String {
    if definition.kind != "file"
        && is_nested_dir(dir)
        && let Some(rel) = definition.location.file.strip_prefix(dir)
    {
        let rel = rel.trim_start_matches("./").trim_start_matches('/');
        if !rel.is_empty() {
            return format!(
                "{} {}{}",
                clip_name(name(definition), NAME_BYTES),
                display_path(rel),
                line_span(&definition.location)
            );
        }
    }
    spot(definition)
}

/// `name [kind] rel:start-end` when `dir` is a nested directory prefix already
/// shown on the same line; otherwise the full `label`.
fn label_under_dir(definition: &Definition, dir: &str) -> String {
    if definition.kind != "file"
        && is_nested_dir(dir)
        && let Some(rel) = definition.location.file.strip_prefix(dir)
    {
        let rel = rel.trim_start_matches("./").trim_start_matches('/');
        if !rel.is_empty() {
            return format!(
                "{} [{}] {}{}",
                clip_name(name(definition), NAME_BYTES),
                kind(definition),
                display_path(rel),
                line_span(&definition.location)
            );
        }
    }
    label(definition)
}

/// Formats an integer with ASCII thousands separators (`8321` → `"8,321"`).
fn format_count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        let rem = digits.len() - idx;
        if idx > 0 && rem.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn node(definition: &Definition) -> Value {
    json!({
        "name": name(definition),
        "qualified": definition.qualified,
        "kind": kind(definition),
        "file": definition.location.file,
        "start": definition.location.start,
        "end": definition.location.end,
    })
}

/// Source files that live where test runners look by convention.
pub fn is_test_file(file: &str) -> bool {
    if language(file).is_none() {
        return false;
    }
    let path = Path::new(file);
    let in_test_dir = path
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some("tests" | "test" | "__tests__" | "spec" | "specs")
            )
        });
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    in_test_dir
        || name.contains(".test.")
        || name.contains(".spec.")
        || stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.ends_with("_spec")
        || stem.ends_with("Test")
        || stem.ends_with("Tests")
}

/// Files that belong to tests, fixtures, scripts, examples or benchmarks rather
/// than the project's primary source. Used to keep production code ahead of
/// support code when ranking hubs, communities, links, entry points and packs.
pub fn is_support_file(file: &str) -> bool {
    is_support_path(file, is_test_file(file))
}

fn is_support_dir(path: &Path) -> bool {
    path.components().any(|part| {
        matches!(
            part.as_os_str().to_str(),
            Some(
                "tests"
                    | "test"
                    | "__tests__"
                    | "spec"
                    | "specs"
                    | "fixtures"
                    | "fixture"
                    | "scripts"
                    | "script"
                    | "examples"
                    | "benches"
                    | "bench"
            )
        )
    })
}

fn is_support_path(file: &str, is_test: bool) -> bool {
    is_test || Path::new(file).parent().is_some_and(is_support_dir)
}

/// Whether an area name such as `tests/` or `fixtures/` represents support code.
fn is_support_area(area: &str) -> bool {
    is_support_dir(Path::new(area))
}

/// Whether a test directory belongs to fixtures, examples or benchmarks rather
/// than the project's primary test suites.
fn is_fixture_test_dir(dir: &str) -> bool {
    Path::new(dir).components().any(|part| {
        matches!(
            part.as_os_str().to_str(),
            Some("fixtures" | "fixture" | "examples" | "benches" | "bench")
        )
    })
}

pub use justless_core::text::plural_s as plural;

// ---------------------------------------------------------------------------
// The map

/// Symbols that make sense as hubs. Files, module declarations and tests are
/// connected by construction rather than by design.
fn central(definition: &Definition) -> bool {
    !definition.test && !matches!(definition.kind.as_str(), "file" | "module")
}

/// Precomputed per-file metadata indexed by dense `file_id` (sorted
/// lexicographically by file path, so `file_id` order matches `&str` order).
pub struct FileMeta<'a> {
    pub path: &'a str,
    pub dir: String,
    pub dir_id: usize,
    pub is_test: bool,
    pub is_support: bool,
    pub lang: Option<&'static str>,
    pub indexed_lang: Option<&'static str>,
    pub in_index_files: bool,
}

/// Dense per-file table shared across graph passes (`map`, `map --explain`,
/// `review`) so hot edge/symbol loops use `usize` indexing instead of repeated
/// path parsing, string allocations, or map lookups.
pub struct FileIndex<'a> {
    pub files: Vec<FileMeta<'a>>,
    by_path: HashMap<&'a str, usize>,
    pub def_file: Vec<usize>,
    pub file_def: Vec<Option<usize>>,
}

impl<'a> FileIndex<'a> {
    pub fn new(index: &'a Index) -> Self {
        let mut paths: Vec<&'a str> = index.files.keys().map(String::as_str).collect();
        let mut extras = Vec::<&'a str>::new();
        let mut last_seen = "";
        let mut check_path = |file: &'a str| {
            if file != last_seen {
                last_seen = file;
                if !index.files.contains_key(file) {
                    extras.push(file);
                }
            }
        };
        for def in &index.definitions {
            check_path(def.location.file.as_str());
        }
        for edge in &index.edges {
            check_path(edge.location.file.as_str());
        }
        if !extras.is_empty() {
            paths.extend(extras);
            paths.sort_unstable();
            paths.dedup();
        }

        let mut by_path = HashMap::<&'a str, usize>::with_capacity(paths.len());
        let mut dir_ids = HashMap::<&'a str, usize>::new();
        let mut files = Vec::with_capacity(paths.len());
        for (fid, path) in paths.into_iter().enumerate() {
            by_path.insert(path, fid);
            let parent = Path::new(path)
                .parent()
                .and_then(Path::to_str)
                .unwrap_or("");
            let next_dir_id = dir_ids.len();
            let dir_id = *dir_ids.entry(parent).or_insert(next_dir_id);
            let dir = if parent.is_empty() {
                "(root)".to_owned()
            } else {
                format!("{parent}/")
            };
            let is_test = is_test_file(path);
            let is_support = is_support_path(path, is_test);
            let lang = language(path);
            let indexed_lang = indexed_language(index, path);
            let in_index_files = index.files.contains_key(path);
            files.push(FileMeta {
                path,
                dir,
                dir_id,
                is_test,
                is_support,
                lang,
                indexed_lang,
                in_index_files,
            });
        }

        let mut def_file = Vec::with_capacity(index.definitions.len());
        let mut file_def = vec![None; files.len()];
        let mut cached_path = "";
        let mut cached_fid = 0usize;
        for (id, def) in index.definitions.iter().enumerate() {
            let p = def.location.file.as_str();
            let fid = if !def_file.is_empty() && p == cached_path {
                cached_fid
            } else {
                cached_path = p;
                cached_fid = by_path[p];
                cached_fid
            };
            def_file.push(fid);
            if def.kind == "file" {
                file_def[fid] = Some(id);
            }
        }

        Self {
            files,
            by_path,
            def_file,
            file_def,
        }
    }

    #[inline]
    pub fn id_of(&self, path: &str) -> usize {
        self.by_path[path]
    }
}

/// Distinct dependents (callers, importers, file scopes) and dependencies of
/// each definition, counting all links and certain links separately.
struct Degrees {
    dependents: Vec<usize>,
    dependencies: Vec<usize>,
    certain_dependents: Vec<usize>,
    certain_dependencies: Vec<usize>,
}

impl Degrees {
    fn new(index: &Index, files: &FileIndex<'_>) -> Self {
        let count = index.definitions.len();
        let mut dependents = vec![0usize; count];
        let mut dependencies = vec![0usize; count];
        let mut certain_dependents = vec![0usize; count];
        let mut certain_dependencies = vec![0usize; count];

        let mut scratch = Vec::<(usize, bool)>::with_capacity(32);
        let tally = |buf: &mut Vec<(usize, bool)>| -> (usize, usize) {
            match buf.len() {
                0 => (0, 0),
                1 => (1, usize::from(buf[0].1)),
                _ => {
                    buf.sort_unstable_by_key(|&(k, _)| k);
                    let mut total = 1usize;
                    let mut cur_key = buf[0].0;
                    let mut cur_certain = buf[0].1;
                    let mut certain_count = 0usize;
                    for &(k, c) in &buf[1..] {
                        if k == cur_key {
                            cur_certain |= c;
                        } else {
                            certain_count += usize::from(cur_certain);
                            total += 1;
                            cur_key = k;
                            cur_certain = c;
                        }
                    }
                    certain_count += usize::from(cur_certain);
                    (total, certain_count)
                }
            }
        };

        for to in 0..count {
            scratch.clear();
            for edge in index.incoming(to) {
                if edge.from == Some(to) {
                    continue;
                }
                let key = match edge.from {
                    Some(from) => from,
                    None => count + files.id_of(edge.location.file.as_str()),
                };
                scratch.push((key, !edge.inferred));
            }
            let (all, cert) = tally(&mut scratch);
            dependents[to] = all;
            certain_dependents[to] = cert;
        }

        for from in 0..count {
            scratch.clear();
            for edge in index.outgoing(from) {
                if edge.to == from {
                    continue;
                }
                scratch.push((edge.to, !edge.inferred));
            }
            let (all, cert) = tally(&mut scratch);
            dependencies[from] = all;
            certain_dependencies[from] = cert;
        }

        Self {
            dependents,
            dependencies,
            certain_dependents,
            certain_dependencies,
        }
    }

    /// Ranks certain links first, so a common method name that only matches
    /// by inference cannot outrank a symbol with resolved callers.
    fn rank(&self, id: usize) -> (usize, usize) {
        (
            self.certain_dependents[id] + self.certain_dependencies[id],
            self.dependents[id] + self.dependencies[id],
        )
    }

    /// `in 12 · out 3`, noting how many of those links are only possible.
    fn describe(&self, id: usize) -> String {
        describe_degree(
            self.dependents[id],
            self.certain_dependents[id],
            self.dependencies[id],
            self.certain_dependencies[id],
        )
    }
}

/// Formats `in N [ (P possible)] · out M [ (Q possible)]`.
fn describe_degree(in_all: usize, in_certain: usize, out_all: usize, out_certain: usize) -> String {
    let part = |label: &str, all: usize, certain: usize| {
        if all == certain {
            format!("{label} {all}")
        } else {
            format!("{label} {all} ({} possible)", all - certain)
        }
    };
    format!(
        "{} · {}",
        part("in", in_all, in_certain),
        part("out", out_all, out_certain)
    )
}

/// Dense area mapping for all files in a `FileIndex`.
struct AreaMap {
    /// Unique area names (e.g. `"src/"`, `"(root)"`, `"tests/"`).
    names: Vec<String>,
    is_support: Vec<bool>,
    /// Maps each `file_id` to its dense `area_id`.
    file_area: Vec<usize>,
}

impl AreaMap {
    fn new(index: &Index, files: &FileIndex<'_>) -> Self {
        let assigned = areas(index, files);
        let mut names = Vec::<String>::new();
        let mut by_name = HashMap::<String, usize>::new();
        let mut get_id = |area: &str| -> usize {
            if let Some(&id) = by_name.get(area) {
                return id;
            }
            let id = names.len();
            names.push(area.to_owned());
            by_name.insert(area.to_owned(), id);
            id
        };
        let mut file_area = Vec::with_capacity(files.files.len());
        for (fid, meta) in files.files.iter().enumerate() {
            let name = if meta.in_index_files {
                assigned[fid].as_str()
            } else {
                "(root)"
            };
            file_area.push(get_id(name));
        }
        let is_support = names.iter().map(|n| is_support_area(n)).collect();
        Self {
            names,
            is_support,
            file_area,
        }
    }
}

/// Weighted iterative PageRank centrality and outgoing architectural reach.
///
/// Key properties:
/// - **Transitive hub authority**: symbols referenced by important hubs inherit
///   their callers' authority across up to 32 damped power iterations.
/// - **Per-caller-file diminishing returns** (`1 / (k + 1)^2` decay across
///   callers from the same file): a utility called 50 times inside one file
///   receives at most `pi^2 / 6 ≈ 1.645×` one caller's flow from that file, so
///   cross-file and cross-area connectors decisively outrank local helpers.
/// - **Boundary & certainty weighting**: cross-area links (`3.0`) outrank
///   cross-file (`1.5`) and same-file (`0.5`) links; resolved links and
///   cross-boundary routes/SQL relations outrank name-heuristic inferences;
///   support/test callers are damped when scoring production hubs.
/// - **Deterministic**: all graphs, edge lists, and accumulations iterate in
///   sorted order and quantize to fixed-point `u64` rank keys.
struct Centrality {
    score: Vec<f64>,
    rank_key: Vec<u64>,
    out_reach: Vec<u64>,
    caller_files: Vec<usize>,
    caller_areas: Vec<usize>,
}

impl Centrality {
    const DAMPING: f64 = 0.85;
    /// Virtual self-retention added to each node's outgoing weight denominator so
    /// a single weak same-file or inferred edge does not re-normalize to 1.0.
    const LEAK: f64 = 1.0;
    const MAX_ITERS: usize = 32;
    const EPSILON: f64 = 1e-6;
    const SCALE: f64 = 1_000_000.0;

    fn quantize(value: f64) -> u64 {
        if !value.is_finite() || value <= 0.0 {
            return 0;
        }
        (value * Self::SCALE).round().min(u64::MAX as f64) as u64
    }

    fn new(index: &Index, files: &FileIndex<'_>, area_map: &AreaMap) -> Self {
        let def_count = index.definitions.len();
        let num_files = files.files.len();
        let num_areas = area_map.names.len().max(1);

        // Reuse existing `"file"` definitions and allocate deterministic virtual
        // file-scope nodes in lexicographical file order for any remaining files
        // that emit file-scope edges (`edge.from == None`).
        let mut file_nodes = files.file_def.clone();
        let mut needs_virtual = vec![false; num_files];
        let mut cached_path = "";
        let mut cached_fid = 0usize;
        for edge in &index.edges {
            if edge.from.is_none() {
                let p = edge.location.file.as_str();
                let fid = if p == cached_path && !cached_path.is_empty() {
                    cached_fid
                } else {
                    cached_path = p;
                    cached_fid = files.id_of(p);
                    cached_fid
                };
                if file_nodes[fid].is_none() {
                    needs_virtual[fid] = true;
                }
            }
        }
        let mut node_file: Vec<usize> = files.def_file.clone();
        for (fid, &need) in needs_virtual.iter().enumerate() {
            if need {
                let id = node_file.len();
                file_nodes[fid] = Some(id);
                node_file.push(fid);
            }
        }
        let node_count = node_file.len();
        let node_area: Vec<usize> = node_file.iter().map(|&f| area_map.file_area[f]).collect();
        let node_support: Vec<bool> = node_file
            .iter()
            .map(|&f| files.files[f].is_support)
            .collect();

        // Single pass over raw edges to compute weights, `has_strong_in`, and
        // per-source raw edge counts for CSR bucketing.
        let mut has_strong_in = vec![false; def_count];
        let mut out_deg = vec![0u32; node_count];
        let mut raw_edges = Vec::<(u32, u32, f64)>::with_capacity(index.edges.len());

        cached_path = "";
        cached_fid = 0;
        for edge in &index.edges {
            let src = match edge.from {
                Some(id) => id,
                None => {
                    let p = edge.location.file.as_str();
                    let fid = if p == cached_path && !cached_path.is_empty() {
                        cached_fid
                    } else {
                        cached_path = p;
                        cached_fid = files.id_of(p);
                        cached_fid
                    };
                    file_nodes[fid].unwrap()
                }
            };
            let dst = edge.to;
            if src == dst {
                continue;
            }
            let src_file = node_file[src];
            let dst_file = node_file[dst];
            let src_area = node_area[src];
            let dst_area = node_area[dst];

            let boundary = if src_area != dst_area {
                3.0
            } else if src_file != dst_file {
                1.5
            } else {
                0.5
            };
            let certainty = if !edge.inferred {
                1.0
            } else if matches!(edge.kind, Kind::Route | Kind::Data) {
                0.7
            } else {
                0.2
            };
            let kind_w = match edge.kind {
                Kind::Route | Kind::Data => 1.2,
                Kind::Call | Kind::Method => 1.0,
                Kind::Import => 0.9,
                Kind::Reference => 0.8,
            };
            let support = if node_support[src] && !node_support[dst] {
                0.35
            } else {
                1.0
            };
            let weight = boundary * certainty * kind_w * support;
            raw_edges.push((src as u32, dst as u32, weight));
            out_deg[src] += 1;

            if dst < def_count && (!edge.inferred || matches!(edge.kind, Kind::Route | Kind::Data))
            {
                has_strong_in[dst] = true;
            }
        }

        // Bucket by `src` into outgoing CSR, sort each source's slice by `dst`,
        // deduplicate keeping max weight, and tally `out_sum` + `ext_out_areas`.
        let mut raw_offsets = vec![0u32; node_count + 1];
        for src in 0..node_count {
            raw_offsets[src + 1] = raw_offsets[src] + out_deg[src];
        }
        let mut out_edges = vec![(0u32, 0.0f64); raw_edges.len()];
        let mut cursor = raw_offsets[..node_count].to_vec();
        for (src, dst, weight) in raw_edges {
            let slot = cursor[src as usize] as usize;
            cursor[src as usize] += 1;
            out_edges[slot] = (dst, weight);
        }

        let mut out_offsets = vec![0u32; node_count + 1];
        let mut out_sum = vec![0.0f64; node_count];
        let mut in_deg = vec![0u32; node_count];
        let mut ext_out_areas = vec![0usize; def_count];
        let mut area_stamp = vec![0u32; num_areas];
        let mut write = 0usize;

        for src in 0..node_count {
            let start = raw_offsets[src] as usize;
            let end = raw_offsets[src + 1] as usize;
            out_offsets[src] = write as u32;
            if start == end {
                continue;
            }
            if end - start > 1 {
                out_edges[start..end].sort_unstable_by_key(|&(dst, _)| dst);
            }
            let stamp = (src + 1) as u32;
            let src_area = node_area[src];
            let src_sup = node_support[src];
            let mut out_area_cnt = 0usize;
            let mut sum = 0.0f64;

            let mut cur_dst = out_edges[start].0;
            let mut cur_w = out_edges[start].1;
            let mut emit_edge = |dst: u32, w: f64, buf: &mut [(u32, f64)]| {
                buf[write] = (dst, w);
                write += 1;
                sum += w;
                let d = dst as usize;
                in_deg[d] += 1;
                if src < def_count
                    && src_area != node_area[d]
                    && (!node_support[d] || src_sup)
                    && area_stamp[node_area[d]] != stamp
                {
                    area_stamp[node_area[d]] = stamp;
                    out_area_cnt += 1;
                }
            };
            for r in (start + 1)..end {
                let (dst, w) = out_edges[r];
                if dst == cur_dst {
                    if w > cur_w {
                        cur_w = w;
                    }
                } else {
                    emit_edge(cur_dst, cur_w, &mut out_edges);
                    cur_dst = dst;
                    cur_w = w;
                }
            }
            emit_edge(cur_dst, cur_w, &mut out_edges);
            out_sum[src] = sum;
            if src < def_count {
                ext_out_areas[src] = out_area_cnt;
            }
        }
        out_offsets[node_count] = write as u32;
        out_edges.truncate(write);

        // Bucket deduplicated edges by `dst` to form flat caller-file groups in
        // deterministic `(caller_file_id, src)` order for PageRank, while
        // counting `caller_files` and `caller_areas` in the same pass.
        let mut in_offsets = vec![0u32; node_count + 1];
        for dst in 0..node_count {
            in_offsets[dst + 1] = in_offsets[dst] + in_deg[dst];
        }
        let mut in_raw = vec![(0u32, 0u32, 0.0f64); write];
        cursor.copy_from_slice(&in_offsets[..node_count]);
        for src in 0..node_count {
            let denom = out_sum[src] + Self::LEAK;
            let s_start = out_offsets[src] as usize;
            let s_end = out_offsets[src + 1] as usize;
            let src_file = node_file[src] as u32;
            for &(dst, weight) in &out_edges[s_start..s_end] {
                let d = dst as usize;
                let slot = cursor[d] as usize;
                cursor[d] += 1;
                in_raw[slot] = (src_file, src as u32, weight / denom);
            }
        }

        let mut in_flat = Vec::<(u32, f64)>::with_capacity(write);
        let mut in_groups = Vec::<(u32, u32)>::new();
        let mut dst_groups = vec![(0u32, 0u32); node_count];
        let mut caller_files = vec![0usize; def_count];
        let mut caller_areas = vec![0usize; def_count];
        area_stamp.fill(0);

        for dst in 0..node_count {
            let start = in_offsets[dst] as usize;
            let end = in_offsets[dst + 1] as usize;
            if start == end {
                continue;
            }
            if end - start > 1 {
                in_raw[start..end].sort_unstable_by_key(|&(fid, src, _)| (fid, src));
            }
            let grp_start = in_groups.len() as u32;
            let dst_file = node_file[dst];
            let dst_area = node_area[dst];
            let dst_sup = node_support[dst];
            let stamp = (dst + 1) as u32;
            let mut file_cnt = 0usize;
            let mut area_cnt = 0usize;
            let mut last_counted_file = usize::MAX;

            let mut run_file = in_raw[start].0;
            let mut run_start = in_flat.len() as u32;
            for &(fid, src, trans) in &in_raw[start..end] {
                if fid != run_file {
                    in_groups.push((run_start, in_flat.len() as u32));
                    run_file = fid;
                    run_start = in_flat.len() as u32;
                }
                in_flat.push((src, trans));
                if dst < def_count {
                    let s = src as usize;
                    let count_caller = !node_support[s] || dst_sup;
                    if count_caller {
                        let sf = fid as usize;
                        if sf != dst_file && sf != last_counted_file {
                            last_counted_file = sf;
                            file_cnt += 1;
                        }
                        let sa = node_area[s];
                        if sa != dst_area && area_stamp[sa] != stamp {
                            area_stamp[sa] = stamp;
                            area_cnt += 1;
                        }
                    }
                }
            }
            in_groups.push((run_start, in_flat.len() as u32));
            dst_groups[dst] = (grp_start, in_groups.len() as u32);
            if dst < def_count {
                caller_files[dst] = file_cnt;
                caller_areas[dst] = area_cnt;
            }
        }

        // Active nodes start with base teleportation mass (support files damped).
        let base: Vec<f64> = (0..node_count)
            .map(|u| {
                if out_sum[u] == 0.0 && dst_groups[u].0 == dst_groups[u].1 {
                    0.0
                } else if node_support[u] {
                    0.25
                } else {
                    1.0
                }
            })
            .collect();

        let mut rank = base.clone();
        let mut next = vec![0.0f64; node_count];
        let mut incoming_flow = vec![0.0f64; node_count];
        let mut flows = Vec::<f64>::new();

        for _ in 0..Self::MAX_ITERS {
            let mut max_delta = 0.0f64;
            for dst in 0..node_count {
                let (g_start, g_end) = dst_groups[dst];
                let mut received = 0.0f64;
                for &(e_start, e_end) in &in_groups[g_start as usize..g_end as usize] {
                    let group = &in_flat[e_start as usize..e_end as usize];
                    if group.len() == 1 {
                        let (src, trans) = group[0];
                        received += rank[src as usize] * trans;
                    } else {
                        flows.clear();
                        for &(src, trans) in group {
                            flows.push(rank[src as usize] * trans);
                        }
                        flows.sort_unstable_by(|a, b| b.total_cmp(a));
                        for (k, &flow) in flows.iter().enumerate() {
                            let step = (k + 1) as f64;
                            received += flow / (step * step);
                        }
                    }
                }
                incoming_flow[dst] = received;
                let updated = (1.0 - Self::DAMPING) * base[dst] + Self::DAMPING * received;
                let delta = (updated - rank[dst]).abs();
                if delta > max_delta {
                    max_delta = delta;
                }
                next[dst] = updated;
            }
            std::mem::swap(&mut rank, &mut next);
            if max_delta < Self::EPSILON {
                break;
            }
        }

        let mut score = vec![0.0f64; def_count];
        let mut rank_key = vec![0u64; def_count];
        for id in 0..def_count {
            let files_n = caller_files[id];
            let in_areas = caller_areas[id];
            let out_areas = ext_out_areas[id];
            let mut value = incoming_flow[id];
            if value > 0.0 {
                let area_factor = 1.0 + 0.35 * (in_areas as f64 + 0.5 * out_areas as f64).ln_1p();
                let file_factor = 1.0 + 0.15 * (files_n as f64).ln_1p();
                let kind_factor = if matches!(
                    index.definitions[id].kind.as_str(),
                    "struct"
                        | "class"
                        | "enum"
                        | "trait"
                        | "interface"
                        | "table"
                        | "protocol"
                        | "service"
                        | "message"
                        | "model"
                        | "input"
                        | "union"
                        | "view"
                        | "schema"
                ) {
                    1.25
                } else {
                    1.0
                };
                value *= area_factor * file_factor * kind_factor;
                if !has_strong_in[id] {
                    value *= 0.25;
                }
            }
            score[id] = value;
            rank_key[id] = Self::quantize(value);
        }

        // Propagate outgoing reach a few hops backward so thin entry-point
        // wrappers (`main -> run -> dispatch -> core hubs`) inherit the
        // centrality of the architecture they orchestrate.
        let direct_reach: Vec<f64> = (0..def_count)
            .map(|src| {
                let s_start = out_offsets[src] as usize;
                let s_end = out_offsets[src + 1] as usize;
                out_edges[s_start..s_end]
                    .iter()
                    .map(|&(dst, weight)| {
                        let d = dst as usize;
                        let authority = if d < def_count { 0.25 + score[d] } else { 0.25 };
                        weight * authority
                    })
                    .sum()
            })
            .collect();
        let mut reach = direct_reach.clone();
        let mut next_reach = vec![0.0f64; def_count];
        for _ in 0..4 {
            for src in 0..def_count {
                let s_start = out_offsets[src] as usize;
                let s_end = out_offsets[src + 1] as usize;
                let denom = out_sum[src] + 0.25;
                let downstream: f64 = out_edges[s_start..s_end]
                    .iter()
                    .filter(|&&(dst, _)| (dst as usize) < def_count)
                    .map(|&(dst, weight)| (weight / denom) * reach[dst as usize])
                    .sum();
                next_reach[src] = direct_reach[src] + 0.65 * downstream;
            }
            std::mem::swap(&mut reach, &mut next_reach);
        }
        let out_reach = reach.into_iter().map(Self::quantize).collect();

        Self {
            score,
            rank_key,
            out_reach,
            caller_files,
            caller_areas,
        }
    }
}

/// Groups files into areas: top-level directories, with a directory that holds
/// most of the symbols split into its children so one area cannot swallow the map.
fn areas(index: &Index, files: &FileIndex<'_>) -> Vec<String> {
    let num_files = files.files.len();
    let mut symbols = vec![0usize; num_files];
    let mut total = 0usize;
    for (id, definition) in index.definitions.iter().enumerate() {
        if definition.kind != "file" {
            symbols[files.def_file[id]] += 1;
            total += 1;
        }
    }
    let mut splits = BTreeSet::new();
    let assign = |splits: &BTreeSet<String>| -> Vec<String> {
        files
            .files
            .iter()
            .map(|meta| {
                if !meta.in_index_files {
                    return "(root)".to_owned();
                }
                let file = meta.path;
                let parts: Vec<&str> = file.split('/').collect();
                let mut depth = 1;
                while depth < parts.len() && splits.contains(&parts[..depth].join("/")) {
                    depth += 1;
                }
                if parts.len() == 1 {
                    "(root)".to_owned()
                } else if depth == parts.len() {
                    file.to_owned()
                } else {
                    format!("{}/", parts[..depth].join("/"))
                }
            })
            .collect()
    };
    let mut assigned = assign(&splits);
    for _ in 0..4 {
        let mut sizes = BTreeMap::<&str, usize>::new();
        for (fid, meta) in files.files.iter().enumerate() {
            if meta.in_index_files {
                *sizes.entry(assigned[fid].as_str()).or_default() += symbols[fid];
            }
        }
        let Some((largest, size)) = sizes
            .into_iter()
            .max_by_key(|(area, size)| (*size, Reverse(*area)))
        else {
            break;
        };
        if total == 0 || size * 2 <= total || !largest.ends_with('/') || largest == "(root)" {
            break;
        }
        // Keep a flat directory of many files (such as `src/` with dozens of
        // sibling modules) intact instead of shattering it into single-file
        // areas that all sink below `tests/` or `fixtures/`. Split when it has
        // a small set of direct children or when subdirectories hold at least
        // half of its symbols.
        let mut direct_children = BTreeSet::new();
        let mut subdir_symbols = 0;
        for (fid, meta) in files.files.iter().enumerate() {
            if !meta.in_index_files || assigned[fid].as_str() != largest {
                continue;
            }
            if let Some(rest) = meta.path.strip_prefix(largest) {
                direct_children.insert(rest.split('/').next().unwrap_or(rest));
                if rest.contains('/') {
                    subdir_symbols += symbols[fid];
                }
            }
        }
        if direct_children.len() > 12 && subdir_symbols * 2 < size {
            break;
        }
        splits.insert(largest.trim_end_matches('/').to_owned());
        assigned = assign(&splits);
    }
    assigned
}

/// Minimum symbol count for a single-file cluster to qualify as an architectural
/// community (multi-file clusters always qualify once they have >= 2 files).
const MIN_SINGLE_FILE_COMMUNITY: usize = 5;

struct Community<'a> {
    members: Vec<usize>,
    files: BTreeMap<&'a str, usize>,
    name: String,
    support_only: bool,
}

struct CommunityMap<'a> {
    groups: Vec<Community<'a>>,
    /// Maps each definition id to its owning architectural community index.
    of: Vec<Option<usize>>,
    /// Non-file definitions not belonging to any architectural community.
    isolated_symbols: usize,
}

/// Dense CSR asynchronous label propagation shared by `map` and `review`.
/// Preserves exact deterministic node ordering and smallest-label tie-breaking
/// while avoiding per-node hash tables via dense scratch buffers + dirty flags.
fn run_lpa(index: &Index, files: &FileIndex<'_>, max_iters: usize) -> Vec<usize> {
    let definitions = &index.definitions;
    let def_count = definitions.len();
    let num_files = files.files.len();
    // Rust files have no file definition, so they get a node after the definitions.
    let mut nodes = def_count;
    let mut file_nodes = files.file_def.clone();
    let mut by_file = vec![Vec::<usize>::new(); num_files];
    for (id, definition) in definitions.iter().enumerate() {
        if definition.kind != "file" {
            by_file[files.def_file[id]].push(id);
        }
    }

    let mut raw = Vec::<(u32, u32, u32)>::with_capacity(def_count + index.edges.len());
    let mut add_link = |a: usize, b: usize, weight: u32| {
        if a != b {
            raw.push((a as u32, b as u32, weight));
        }
    };

    for (fid, mut ids) in by_file.into_iter().enumerate() {
        if ids.is_empty() {
            continue;
        }
        let root = *file_nodes[fid].get_or_insert_with(|| {
            let id = nodes;
            nodes += 1;
            id
        });
        ids.sort_by_key(|&id| {
            let span = &definitions[id].location;
            (span.start, Reverse(span.end), id)
        });
        let mut stack: Vec<usize> = Vec::new();
        for id in ids {
            let end = definitions[id].location.end;
            while stack
                .last()
                .is_some_and(|&top| definitions[top].location.end < end)
            {
                stack.pop();
            }
            add_link(id, stack.last().copied().unwrap_or(root), 3);
            stack.push(id);
        }
    }

    let mut cached_path = "";
    let mut cached_fid = 0usize;
    for edge in &index.edges {
        let from = match edge.from {
            Some(id) => id,
            None => {
                let p = edge.location.file.as_str();
                let fid = if p == cached_path && !cached_path.is_empty() {
                    cached_fid
                } else {
                    cached_path = p;
                    cached_fid = files.id_of(p);
                    cached_fid
                };
                *file_nodes[fid].get_or_insert_with(|| {
                    let id = nodes;
                    nodes += 1;
                    id
                })
            }
        };
        // Inferred calls match by name alone. Inferred routes and SQL relations
        // still describe how areas connect.
        let weight = match (edge.inferred, edge.kind) {
            (false, _) => 2,
            (true, Kind::Route | Kind::Data) => 1,
            (true, _) => continue,
        };
        add_link(from, edge.to, weight);
    }

    // Build flat undirected CSR adjacency and coalesce duplicate neighbor pairs.
    let mut deg = vec![0u32; nodes];
    for &(a, b, _) in &raw {
        deg[a as usize] += 1;
        deg[b as usize] += 1;
    }
    let mut raw_offsets = vec![0u32; nodes + 1];
    for u in 0..nodes {
        raw_offsets[u + 1] = raw_offsets[u] + deg[u];
    }
    let mut adj = vec![(0u32, 0u32); raw.len() * 2];
    let mut cursor = raw_offsets[..nodes].to_vec();
    for (a, b, w) in raw {
        let sa = cursor[a as usize] as usize;
        cursor[a as usize] += 1;
        adj[sa] = (b, w);
        let sb = cursor[b as usize] as usize;
        cursor[b as usize] += 1;
        adj[sb] = (a, w);
    }

    let mut offsets = vec![0u32; nodes + 1];
    let mut write = 0usize;
    for u in 0..nodes {
        let start = raw_offsets[u] as usize;
        let end = raw_offsets[u + 1] as usize;
        offsets[u] = write as u32;
        if start == end {
            continue;
        }
        if end - start > 1 {
            adj[start..end].sort_unstable_by_key(|&(other, _)| other);
        }
        let mut cur_other = adj[start].0;
        let mut cur_w = adj[start].1;
        for r in (start + 1)..end {
            let (other, w) = adj[r];
            if other == cur_other {
                cur_w += w;
            } else {
                adj[write] = (cur_other, cur_w);
                write += 1;
                cur_other = other;
                cur_w = w;
            }
        }
        adj[write] = (cur_other, cur_w);
        write += 1;
    }
    offsets[nodes] = write as u32;
    adj.truncate(write);

    let mut labels: Vec<usize> = (0..nodes).collect();
    let mut dirty = vec![true; nodes];
    let mut weights = vec![0u32; nodes];
    let mut touched = Vec::<usize>::with_capacity(64);

    for _ in 0..max_iters {
        let mut changed = false;
        for node in 0..nodes {
            if !dirty[node] {
                continue;
            }
            dirty[node] = false;
            let start = offsets[node] as usize;
            let end = offsets[node + 1] as usize;
            let nbrs = &adj[start..end];
            if nbrs.is_empty() {
                continue;
            }
            let cur = labels[node];
            let choice = if nbrs.len() == 1 {
                labels[nbrs[0].0 as usize]
            } else if nbrs.len() == 2 {
                let l0 = labels[nbrs[0].0 as usize];
                let l1 = labels[nbrs[1].0 as usize];
                let w0 = nbrs[0].1;
                let w1 = nbrs[1].1;
                if l0 == l1 || w0 > w1 {
                    l0
                } else if w1 > w0 {
                    l1
                } else if cur == l0 || cur == l1 {
                    cur
                } else {
                    l0.min(l1)
                }
            } else {
                touched.clear();
                let mut best = 0u32;
                for &(other, w) in nbrs {
                    let lbl = labels[other as usize];
                    let slot = &mut weights[lbl];
                    if *slot == 0 {
                        touched.push(lbl);
                    }
                    *slot += w;
                    if *slot > best {
                        best = *slot;
                    }
                }
                let picked = if weights[cur] == best {
                    cur
                } else {
                    let mut min_lbl = usize::MAX;
                    for &lbl in &touched {
                        if weights[lbl] == best && lbl < min_lbl {
                            min_lbl = lbl;
                        }
                    }
                    min_lbl
                };
                for &lbl in &touched {
                    weights[lbl] = 0;
                }
                picked
            };
            if choice != cur {
                labels[node] = choice;
                changed = true;
                for &(other, _) in nbrs {
                    dirty[other as usize] = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    labels
}

/// Lightweight community membership for `justless review`: runs dense LPA and
/// keeps architectural clusters (`>= 2` files or `>= 5` symbols).
pub fn lpa_communities(
    index: &Index,
    files: &FileIndex<'_>,
    max_iters: usize,
) -> (Vec<Option<usize>>, usize) {
    let definitions = &index.definitions;
    let labels = run_lpa(index, files, max_iters);
    let mut label_to_group = vec![u32::MAX; labels.len()];
    let mut groups = Vec::<(usize, Vec<usize>)>::new();
    for (id, def) in definitions.iter().enumerate() {
        if def.kind == "file" {
            continue;
        }
        let lbl = labels[id];
        let slot = label_to_group[lbl];
        if slot == u32::MAX {
            label_to_group[lbl] = groups.len() as u32;
            groups.push((lbl, vec![id]));
        } else {
            groups[slot as usize].1.push(id);
        }
    }
    groups.sort_unstable_by_key(|&(lbl, _)| lbl);

    let mut community_of = vec![None; definitions.len()];
    let mut next_comm = 0usize;
    for (_, members) in groups {
        let multi_file = if let Some(&first) = members.first() {
            let f0 = files.def_file[first];
            members[1..].iter().any(|&id| files.def_file[id] != f0)
        } else {
            false
        };
        if multi_file || members.len() >= MIN_SINGLE_FILE_COMMUNITY {
            for id in members {
                community_of[id] = Some(next_comm);
            }
            next_comm += 1;
        }
    }
    (community_of, next_comm)
}

/// Asynchronous label propagation in a fixed order with the smallest label
/// winning ties, followed by deterministic satellite consolidation and
/// filtering to genuine architectural communities (>= 2 files OR >= 5 symbols).
/// Isolated / leaf symbols are counted cleanly instead of inflating communities.
fn communities<'a>(index: &'a Index, files: &FileIndex<'a>) -> CommunityMap<'a> {
    let definitions = &index.definitions;
    let num_files = files.files.len();
    let labels = run_lpa(index, files, 32);

    // Grouping in ascending `id` order naturally orders groups by `members[0]`.
    let mut label_to_group = vec![u32::MAX; labels.len()];
    let mut groups = Vec::<Vec<usize>>::new();
    let mut total_non_file = 0usize;
    for (id, definition) in definitions.iter().enumerate() {
        if definition.kind != "file" {
            total_non_file += 1;
            let lbl = labels[id];
            let slot = label_to_group[lbl];
            if slot == u32::MAX {
                label_to_group[lbl] = groups.len() as u32;
                groups.push(vec![id]);
            } else {
                groups[slot as usize].push(id);
            }
        }
    }

    let single_file_of = |members: &[usize]| -> Option<usize> {
        let first = files.def_file[*members.first()?];
        members[1..]
            .iter()
            .all(|&id| files.def_file[id] == first)
            .then_some(first)
    };
    let is_architectural = |members: &[usize]| -> bool {
        members.len() >= MIN_SINGLE_FILE_COMMUNITY
            || (!members.is_empty() && single_file_of(members).is_none())
    };
    let is_test_or_module_only = |members: &[usize]| -> bool {
        members
            .iter()
            .all(|&id| definitions[id].test || definitions[id].kind == "module")
    };

    // Pass 1: attach small single-file satellite groups (< 5 symbols) to a
    // neighboring architectural community when at least half of their certain
    // external links point to that one community. Inferred edges are never
    // merged so cross-boundary HTTP/SQL bridges stay distinct.
    let mut group_of = vec![u32::MAX; definitions.len()];
    let mut ext_pairs = Vec::<(u32, u32)>::new();
    for _ in 0..2 {
        group_of.fill(u32::MAX);
        for (g_idx, members) in groups.iter().enumerate() {
            for &id in members {
                group_of[id] = g_idx as u32;
            }
        }
        ext_pairs.clear();
        for edge in &index.edges {
            if edge.inferred {
                continue;
            }
            let Some(from) = edge.from else {
                continue;
            };
            let g1 = group_of[from];
            let g2 = group_of[edge.to];
            if g1 == u32::MAX || g2 == u32::MAX || g1 == g2 {
                continue;
            }
            ext_pairs.push((g1, g2));
            ext_pairs.push((g2, g1));
        }
        ext_pairs.sort_unstable();
        let mut ext_adj = vec![Vec::<(usize, u32)>::new(); groups.len()];
        let mut i = 0usize;
        while i < ext_pairs.len() {
            let (g1, g2) = ext_pairs[i];
            let mut count = 1u32;
            i += 1;
            while i < ext_pairs.len() && ext_pairs[i] == (g1, g2) {
                count += 1;
                i += 1;
            }
            ext_adj[g1 as usize].push((g2 as usize, count));
        }

        let mut candidates: Vec<usize> = (0..groups.len())
            .filter(|&g| {
                !groups[g].is_empty()
                    && groups[g].len() < MIN_SINGLE_FILE_COMMUNITY
                    && single_file_of(&groups[g]).is_some()
            })
            .collect();
        candidates.sort_by_key(|&g| (groups[g].len(), groups[g][0]));

        let mut merged_any = false;
        for g in candidates {
            let neighbors = &ext_adj[g];
            if neighbors.is_empty() {
                continue;
            }
            let total: u32 = neighbors.iter().map(|&(_, w)| w).sum();
            if total == 0 {
                continue;
            }
            let best = neighbors
                .iter()
                .copied()
                .filter(|&(other, _)| !groups[other].is_empty() && is_architectural(&groups[other]))
                .max_by_key(|&(other, w)| (w, groups[other].len(), Reverse(groups[other][0])));
            if let Some((target, best_w)) = best
                && best_w.saturating_mul(2) >= total
            {
                let moved = std::mem::take(&mut groups[g]);
                groups[target].extend(moved);
                groups[target].sort_unstable();
                merged_any = true;
            }
        }
        if !merged_any {
            break;
        }
    }

    // Pass 2: consolidate remaining single-file sub-clusters (e.g. inline
    // `mod tests` or local helper cliques split off by LPA) into their file's
    // dominant community so one file does not emit multiple duplicate
    // single-file communities while preserving genuine multi-file communities.
    #[derive(Clone, Copy)]
    struct FileDom {
        arch: bool,
        non_test: bool,
        in_file: usize,
        total: usize,
        group: usize,
    }
    let mut dominant_by_file: Vec<Option<FileDom>> = vec![None; num_files];
    let mut file_counts = vec![0usize; num_files];
    let mut touched_files = Vec::<usize>::new();
    for (g_idx, members) in groups.iter().enumerate() {
        if members.is_empty() {
            continue;
        }
        let arch = is_architectural(members);
        let non_test = !is_test_or_module_only(members);
        touched_files.clear();
        for &id in members {
            let fid = files.def_file[id];
            if file_counts[fid] == 0 {
                touched_files.push(fid);
            }
            file_counts[fid] += 1;
        }
        for &fid in &touched_files {
            let in_file = file_counts[fid];
            file_counts[fid] = 0;
            let candidate = (
                arch,
                non_test,
                in_file,
                members.len(),
                usize::MAX - members[0],
            );
            match &mut dominant_by_file[fid] {
                Some(best) => {
                    let best_key = (
                        best.arch,
                        best.non_test,
                        best.in_file,
                        best.total,
                        usize::MAX - groups[best.group][0],
                    );
                    if candidate > best_key {
                        *best = FileDom {
                            arch,
                            non_test,
                            in_file,
                            total: members.len(),
                            group: g_idx,
                        };
                    }
                }
                None => {
                    dominant_by_file[fid] = Some(FileDom {
                        arch,
                        non_test,
                        in_file,
                        total: members.len(),
                        group: g_idx,
                    });
                }
            }
        }
    }
    let mut same_file_merges = Vec::<(usize, usize)>::new();
    for (g_idx, members) in groups.iter().enumerate() {
        let Some(fid) = single_file_of(members) else {
            continue;
        };
        let Some(dom) = dominant_by_file[fid] else {
            continue;
        };
        if dom.group != g_idx {
            same_file_merges.push((g_idx, dom.group));
        }
    }
    for (from_g, to_g) in same_file_merges {
        let moved = std::mem::take(&mut groups[from_g]);
        groups[to_g].extend(moved);
        groups[to_g].sort_unstable();
    }

    let mut architectural = Vec::<Community<'a>>::new();
    let mut accounted = 0usize;
    for mut members in groups {
        if members.is_empty() {
            continue;
        }
        members.sort_unstable();
        if !is_architectural(&members) {
            continue;
        }
        accounted += members.len();
        touched_files.clear();
        for &id in &members {
            let fid = files.def_file[id];
            if file_counts[fid] == 0 {
                touched_files.push(fid);
            }
            file_counts[fid] += 1;
        }
        let mut comm_files = BTreeMap::<&'a str, usize>::new();
        for &fid in &touched_files {
            comm_files.insert(files.files[fid].path, file_counts[fid]);
            file_counts[fid] = 0;
        }
        let name = community_name(&comm_files);
        let support_only = members
            .iter()
            .all(|&id| definitions[id].test || files.files[files.def_file[id]].is_support);
        architectural.push(Community {
            members,
            files: comm_files,
            name,
            support_only,
        });
    }
    architectural.sort_by_key(|c| (c.support_only, Reverse(c.members.len()), c.members[0]));

    let mut of = vec![None; definitions.len()];
    for (idx, community) in architectural.iter().enumerate() {
        for &id in &community.members {
            of[id] = Some(idx);
        }
    }
    CommunityMap {
        groups: architectural,
        of,
        isolated_symbols: total_non_file.saturating_sub(accounted),
    }
}

/// The file holding most of a community's symbols, and how many other files it spans.
fn community_name(files: &BTreeMap<&str, usize>) -> String {
    let (top, _) = files
        .iter()
        .max_by_key(|(file, symbols)| (**symbols, Reverse(**file)))
        .unwrap();
    match files.len() {
        1 => (*top).to_owned(),
        count => format!("{top} +{}", plural(count - 1, "file")),
    }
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

/// Formats one or more cross-language pairs (`source != target`), preserving
/// every language tag while collapsing pairs that share the same target
/// (e.g. `Astro/Svelte/Vue → TypeScript`).
fn format_language_pairs(pairs: &BTreeMap<(&str, &str), usize>) -> String {
    if pairs.is_empty() {
        return String::new();
    }
    if pairs.len() == 1 {
        let (&(source, target), _) = pairs.iter().next().unwrap();
        return format!(" · {source} → {target}");
    }
    let mut by_target = BTreeMap::<&str, (usize, Vec<(&str, usize)>)>::new();
    for (&(source, target), &count) in pairs {
        let entry = by_target.entry(target).or_insert((0, Vec::new()));
        entry.0 += count;
        entry.1.push((source, count));
    }
    let mut grouped: Vec<_> = by_target.into_iter().collect();
    grouped.sort_by_key(|(target, (total, _))| (Reverse(*total), *target));
    let rendered = grouped
        .into_iter()
        .map(|(target, (_, mut sources))| {
            sources.sort_by_key(|&(source, count)| (Reverse(count), source));
            let left = sources
                .into_iter()
                .map(|(source, _)| source)
                .collect::<Vec<_>>()
                .join("/");
            format!("{left} → {target}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(" · {rendered}")
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
struct RankKey<'a> {
    centrality: Reverse<u64>,
    out_reach: Reverse<u64>,
    certain_degree: Reverse<usize>,
    total_degree: Reverse<usize>,
    location: &'a Location,
    id: usize,
}

/// The index with the derived facts every section uses.
struct Graph<'a> {
    index: &'a Index,
    files: FileIndex<'a>,
    area_map: AreaMap,
    degrees: Degrees,
    centrality: Centrality,
    communities: CommunityMap<'a>,
    ranked_limit: usize,
}

impl<'a> Graph<'a> {
    fn new(index: &'a Index, budget: usize) -> Self {
        let files = FileIndex::new(index);
        let degrees = Degrees::new(index, &files);
        let area_map = AreaMap::new(index, &files);
        let centrality = Centrality::new(index, &files, &area_map);
        let communities = communities(index, &files);
        let ranked_limit = (budget / 40).clamp(RANKED, MAX_RANKED);
        Self {
            index,
            files,
            area_map,
            degrees,
            centrality,
            communities,
            ranked_limit,
        }
    }

    #[inline]
    fn definition(&self, id: usize) -> &'a Definition {
        &self.index.definitions[id]
    }

    #[inline]
    fn def_meta(&self, id: usize) -> &FileMeta<'a> {
        &self.files.files[self.files.def_file[id]]
    }

    #[inline]
    fn def_area_id(&self, id: usize) -> usize {
        self.area_map.file_area[self.files.def_file[id]]
    }

    /// Sort key that puts the most architecturally central symbol first,
    /// falling back to outgoing reach and degree when incoming centrality ties.
    fn rank(&self, id: usize) -> RankKey<'a> {
        let (certain, total) = self.degrees.rank(id);
        RankKey {
            centrality: Reverse(self.centrality.rank_key[id]),
            out_reach: Reverse(self.centrality.out_reach[id]),
            certain_degree: Reverse(certain),
            total_degree: Reverse(total),
            location: &self.definition(id).location,
            id,
        }
    }

    /// The most central hub-worthy symbol among `ids`, else the first by location.
    fn leader(&self, ids: &[usize]) -> Option<usize> {
        let central = ids
            .iter()
            .copied()
            .filter(|&id| central(self.definition(id)));
        central.min_by_key(|&id| self.rank(id)).or_else(|| {
            ids.iter()
                .copied()
                .min_by_key(|&id| (&self.definition(id).location, id))
        })
    }
}

fn format_header(
    files: usize,
    symbols: usize,
    links: usize,
    possible: usize,
    by_count: &[(&str, usize)],
    budget: usize,
) -> String {
    let possible_part = if possible > 0 {
        format!(" ({possible} possible)")
    } else {
        String::new()
    };
    let prefix = format!(
        "Map · {} · {} · {}{possible_part}",
        plural(files, "file"),
        plural(symbols, "symbol"),
        plural(links, "link"),
    );
    let all_langs: String = by_count
        .iter()
        .map(|(language, count)| format!(" · {language} {count}"))
        .collect();
    let full = format!("{prefix}{all_langs}");
    // Preserve every language verbatim on normal repos and generous budgets;
    // fold only the long tail on fixture-heavy polyglot repos under tight budgets.
    const KEEP_TOP: usize = 6;
    if by_count.len() <= KEEP_TOP + 1 || full.len().saturating_mul(8) <= budget {
        return full;
    }
    let top: String = by_count[..KEEP_TOP]
        .iter()
        .map(|(language, count)| format!(" · {language} {count}"))
        .collect();
    let rest_langs = by_count.len() - KEEP_TOP;
    let rest_files: usize = by_count[KEEP_TOP..].iter().map(|(_, count)| *count).sum();
    format!("{prefix}{top} · +{rest_langs} langs ({rest_files})")
}

fn build(
    index: &Index,
    budget: usize,
) -> (
    Vec<String>,
    Vec<Section>,
    &'static [usize],
    Map<String, Value>,
) {
    let graph = Graph::new(index, budget);
    let imports = Imports::from_index(None, index, &graph.files);
    let cycle_components = imports.components();
    let cycle_files: usize = cycle_components.iter().map(Vec::len).sum();
    let http_routes = index.routes().count();
    let symbols = index
        .definitions
        .iter()
        .filter(|d| d.kind != "file")
        .count();
    let possible = index.edges.iter().filter(|edge| edge.inferred).count();
    let mut languages = BTreeMap::<&str, usize>::new();
    for meta in &graph.files.files {
        if meta.in_index_files
            && let Some(language) = meta.indexed_lang
        {
            *languages.entry(language).or_default() += 1;
        }
    }
    let mut by_count: Vec<_> = languages.iter().map(|(&l, &n)| (l, n)).collect();
    by_count.sort_by_key(|&(language, files)| (Reverse(files), language));
    let mut header = vec![format_header(
        index.files.len(),
        symbols,
        index.edges.len(),
        possible,
        &by_count,
        budget,
    )];
    if !cycle_components.is_empty() && budget >= 500 {
        header.push(format!(
            "Import cycles · {} in {} ({} map --cycles)",
            plural(cycle_files, "file"),
            plural(cycle_components.len(), "SCC"),
            index.justless,
        ));
    }
    if !index.errors.is_empty() {
        header.push(format!(
            "{} could not be parsed. {} index lists them.",
            plural(index.errors.len(), "file"),
            index.justless
        ));
    }
    let mut summary = Map::new();
    summary.insert("files".into(), json!(index.files.len()));
    summary.insert("symbols".into(), json!(symbols));
    summary.insert("links".into(), json!(index.edges.len()));
    summary.insert("possible_links".into(), json!(possible));
    summary.insert("http_routes".into(), json!(http_routes));
    summary.insert("import_cycle_sccs".into(), json!(cycle_components.len()));
    summary.insert("import_cycle_files".into(), json!(cycle_files));
    summary.insert("languages".into(), json!(languages));
    summary.insert("parse_errors".into(), json!(index.errors.len()));
    summary.insert(
        "isolated_symbols".into(),
        json!(graph.communities.isolated_symbols),
    );
    let bridges = bridge_section(&graph);
    let (sections, order): (Vec<Section>, &'static [usize]) = if bridges.total() > 0 {
        (
            vec![
                area_section(&graph),
                hub_section(&graph),
                community_section(&graph),
                bridges,
                link_section(&graph),
                entry_section(&graph),
                test_section(&graph),
            ],
            &MAP_ORDER_WITH_BRIDGES,
        )
    } else {
        summary.insert("bridges".into(), json!([]));
        (
            vec![
                area_section(&graph),
                hub_section(&graph),
                community_section(&graph),
                link_section(&graph),
                entry_section(&graph),
                test_section(&graph),
            ],
            &MAP_ORDER,
        )
    };
    (header, sections, order, summary)
}

fn area_section(graph: &Graph) -> Section {
    struct Area<'a> {
        files: Vec<&'a str>,
        symbols: Vec<usize>,
        languages: BTreeMap<&'static str, usize>,
    }
    let num_areas = graph.area_map.names.len();
    let mut grouped: Vec<Option<Area<'_>>> = (0..num_areas).map(|_| None).collect();
    for (fid, meta) in graph.files.files.iter().enumerate() {
        if !meta.in_index_files {
            continue;
        }
        let aid = graph.area_map.file_area[fid];
        let area = grouped[aid].get_or_insert_with(|| Area {
            files: Vec::new(),
            symbols: Vec::new(),
            languages: BTreeMap::new(),
        });
        area.files.push(meta.path);
        if let Some(language) = meta.indexed_lang {
            *area.languages.entry(language).or_default() += 1;
        }
    }
    for (id, definition) in graph.index.definitions.iter().enumerate() {
        if definition.kind != "file"
            && let Some(area) = grouped[graph.def_area_id(id)].as_mut()
        {
            area.symbols.push(id);
        }
    }
    let mut ordered: Vec<(usize, Area<'_>)> = grouped
        .into_iter()
        .enumerate()
        .filter_map(|(aid, area)| area.map(|a| (aid, a)))
        .collect();
    ordered.sort_by_key(|(aid, area)| {
        let name = graph.area_map.names[*aid].as_str();
        let tier = if area.symbols.is_empty() {
            2u8
        } else if graph.area_map.is_support[*aid] {
            1u8
        } else {
            0u8
        };
        (
            tier,
            Reverse(area.symbols.len()),
            Reverse(area.files.len()),
            name,
        )
    });
    let mut section = Section::new("areas", format!("Areas · {}", ordered.len()), 5);
    let limit = graph.ranked_limit;
    section.unlisted = ordered.len().saturating_sub(limit);
    for (aid, area) in ordered.iter().take(limit) {
        let name = graph.area_map.names[*aid].as_str();
        let mut languages: Vec<_> = area.languages.iter().collect();
        languages.sort_by_key(|(language, files)| (Reverse(**files), **language));
        let languages: Vec<&str> = languages.iter().take(3).map(|(l, _)| **l).collect();
        let (anchor, anchor_json) = match graph.leader(&area.symbols) {
            Some(id) => {
                let def = graph.definition(id);
                let shown = if def.location.file == name {
                    spot_in_file(def)
                } else {
                    spot_under_dir(def, name)
                };
                (format!("hub {shown}"), node(def))
            }
            None => {
                let first = area.files[0];
                let shown = if is_nested_dir(name)
                    && let Some(rel) = first.strip_prefix(name)
                {
                    let rel = rel.trim_start_matches("./").trim_start_matches('/');
                    if rel.is_empty() {
                        format!("{first}:1")
                    } else {
                        format!("{}:1", display_path(rel))
                    }
                } else {
                    format!("{first}:1")
                };
                (shown, json!({"file": first, "start": 1, "end": 1}))
            }
        };
        section.push(
            format!(
                "  {name} · {} · {} · {} · {anchor}",
                plural(area.files.len(), "file"),
                plural(area.symbols.len(), "symbol"),
                if languages.is_empty() {
                    "text".into()
                } else {
                    languages.join(", ")
                },
            ),
            json!({
                "area": name,
                "files": area.files.len(),
                "symbols": area.symbols.len(),
                "languages": languages,
                "anchor": anchor_json,
            }),
        );
    }
    section
}

/// Minimum number of multi-file production hubs (`caller_files >= 2`) before
/// `hub_section` excludes single-caller-file spokes from the hub pool. Matches
/// the section's round-robin priority so small repos still fill out their hub
/// table while large repos report true multi-file architectural hubs.
const MIN_MULTI_FILE_HUBS: usize = 6;

/// Hubs rank by weighted PageRank centrality so symbols referenced across
/// multiple areas and by other important hubs outrank single-file utilities.
/// Only symbols with incoming dependents (`in > 0`) qualify — uncalled callers
/// belong in `entry_section`, not `hub_section`.
fn hub_section(graph: &Graph) -> Section {
    let degrees = &graph.degrees;
    let centrality = &graph.centrality;
    let mut multi_file_prod = Vec::new();
    let mut cross_file_prod = Vec::new();
    let mut local_multi_prod = Vec::new();
    let mut any_in_prod = Vec::new();
    let mut cross_file_any = Vec::new();
    let mut local_multi = Vec::new();
    let mut any_in = Vec::new();
    for id in 0..graph.index.definitions.len() {
        let in_deg = degrees.dependents[id];
        if in_deg == 0 || !central(graph.definition(id)) {
            continue;
        }
        let caller_files = centrality.caller_files[id];
        let is_support = graph.def_meta(id).is_support;
        if caller_files >= 1 {
            cross_file_any.push(id);
            if !is_support {
                cross_file_prod.push(id);
                if caller_files >= 2 {
                    multi_file_prod.push(id);
                }
            }
        }
        if !is_support {
            any_in_prod.push(id);
            if in_deg >= 2 {
                local_multi_prod.push(id);
            }
        }
        if in_deg >= 2 {
            local_multi.push(id);
        }
        any_in.push(id);
    }
    let mut hubs = if multi_file_prod.len() >= MIN_MULTI_FILE_HUBS {
        multi_file_prod
    } else if !cross_file_prod.is_empty() {
        cross_file_prod
    } else if !local_multi_prod.is_empty() {
        local_multi_prod
    } else if !any_in_prod.is_empty() {
        any_in_prod
    } else if !cross_file_any.is_empty() {
        cross_file_any
    } else if !local_multi.is_empty() {
        local_multi
    } else {
        any_in
    };
    let limit = graph.ranked_limit;
    let hub_key = |id: usize| (graph.def_meta(id).is_support, graph.rank(id));
    if hubs.len() > limit {
        hubs.select_nth_unstable_by_key(limit, |&id| hub_key(id));
        hubs[..limit].sort_unstable_by_key(|&id| hub_key(id));
    } else {
        hubs.sort_unstable_by_key(|&id| hub_key(id));
    }
    let mut section = Section::new("hubs", format!("Hubs · {} · in/out", hubs.len()), 6);
    section.unlisted = hubs.len().saturating_sub(limit);
    for &id in hubs.iter().take(limit) {
        let mut value = node(graph.definition(id));
        value["in"] = json!(degrees.dependents[id]);
        value["out"] = json!(degrees.dependencies[id]);
        value["possible_in"] = json!(degrees.dependents[id] - degrees.certain_dependents[id]);
        value["possible_out"] = json!(degrees.dependencies[id] - degrees.certain_dependencies[id]);
        value["centrality"] = json!((centrality.score[id] * 1000.0).round() / 1000.0);
        value["caller_files"] = json!(centrality.caller_files[id]);
        value["caller_areas"] = json!(centrality.caller_areas[id]);
        section.push(
            format!(
                "  {} · {}",
                label(graph.definition(id)),
                degrees.describe(id)
            ),
            value,
        );
    }
    if hubs.is_empty() {
        section.title = "Hubs · no indexed links".into();
    }
    section
}

fn community_section(graph: &Graph) -> Section {
    let groups = &graph.communities.groups;
    let isolated = graph.communities.isolated_symbols;
    let title = if groups.is_empty() {
        if isolated > 0 {
            format!(
                "Communities · none · {} isolated",
                plural(isolated, "symbol")
            )
        } else {
            "Communities · none".into()
        }
    } else if isolated > 0 {
        format!("Communities · {} · {isolated} isolated", groups.len())
    } else {
        format!("Communities · {}", groups.len())
    };
    let mut section = Section::new("communities", title, 2);
    let limit = graph.ranked_limit;
    section.unlisted = groups.len().saturating_sub(limit);
    let top_two = |ids: &[usize], central_only: bool| -> Vec<usize> {
        let mut best: [Option<usize>; 2] = [None, None];
        for &id in ids {
            if central_only && !central(graph.definition(id)) {
                continue;
            }
            let key = graph.rank(id);
            if best[0].is_none_or(|b0| key < graph.rank(b0)) {
                best[1] = best[0];
                best[0] = Some(id);
            } else if best[1].is_none_or(|b1| key < graph.rank(b1)) {
                best[1] = Some(id);
            }
        }
        best.into_iter().flatten().collect()
    };
    for community in groups.iter().take(limit) {
        let members = &community.members;
        let files = &community.files;
        let mut leaders = top_two(members, true);
        if leaders.is_empty() {
            leaders = top_two(members, false);
        }
        let title = &community.name;
        let single_file = files.len() == 1;
        let mut leader_spots = Vec::with_capacity(leaders.len());
        let mut prev_fid: Option<usize> = None;
        for &id in &leaders {
            let def = graph.definition(id);
            let fid = graph.files.def_file[id];
            let rendered = if single_file || prev_fid == Some(fid) {
                spot_in_file(def)
            } else if let Some(prev) = prev_fid {
                let prev_meta = &graph.files.files[prev];
                if prev_meta.dir != "(root)" && graph.files.files[fid].dir_id == prev_meta.dir_id {
                    spot_under_dir(def, &prev_meta.dir)
                } else {
                    spot(def)
                }
            } else {
                spot(def)
            };
            prev_fid = Some(fid);
            leader_spots.push(rendered);
        }
        section.push(
            format!(
                "  {title} · {} · {}",
                plural(members.len(), "symbol"),
                leader_spots.join(", ")
            ),
            json!({
                "name": title,
                "symbols": members.len(),
                "files": files.keys().collect::<Vec<_>>(),
                "hubs": leaders.iter().map(|&id| node(graph.definition(id))).collect::<Vec<_>>(),
            }),
        );
    }
    section
}

struct Bridge<'a> {
    edge: &'a Edge,
    from_id: usize,
    to_id: usize,
    from_comm: usize,
    to_comm: usize,
    from_lang: &'static str,
    to_lang: &'static str,
    pair_links: usize,
    score: f64,
    support_tier: usize,
}

/// Surprising edges connecting distinct architectural communities across
/// different directories or languages, ranked by pair rarity, target
/// specificity, community scale, centrality and boundary crossing.
fn find_bridges<'a>(graph: &'a Graph<'a>) -> Vec<Bridge<'a>> {
    let mut pair_counts = HashMap::<(usize, usize), usize>::new();
    let mut fanin_pairs = Vec::<(usize, usize)>::new();
    let mut qualifying = Vec::<(&'a Edge, usize, usize, usize, &'static str, &'static str)>::new();

    for edge in &graph.index.edges {
        let Some(from_id) = edge.from else {
            continue;
        };
        if from_id == edge.to {
            continue;
        }
        let from_def = graph.definition(from_id);
        let to_def = graph.definition(edge.to);
        if matches!(from_def.kind.as_str(), "file" | "module")
            || matches!(to_def.kind.as_str(), "file" | "module")
            || from_def.test
            || to_def.test
        {
            continue;
        }
        let (Some(c1), Some(c2)) = (graph.communities.of[from_id], graph.communities.of[edge.to])
        else {
            continue;
        };
        if c1 == c2 {
            continue;
        }
        let from_meta = graph.def_meta(from_id);
        let to_meta = graph.def_meta(edge.to);
        let from_lang = from_meta.indexed_lang.unwrap_or("text");
        let to_lang = to_meta.indexed_lang.unwrap_or("text");
        if from_meta.dir_id == to_meta.dir_id && from_lang == to_lang {
            continue;
        }
        let pair = (c1.min(c2), c1.max(c2));
        *pair_counts.entry(pair).or_default() += 1;
        fanin_pairs.push((edge.to, c1));
        qualifying.push((edge, from_id, c1, c2, from_lang, to_lang));
    }

    fanin_pairs.sort_unstable();
    fanin_pairs.dedup();
    let mut target_comm_fanin = HashMap::<usize, usize>::with_capacity(fanin_pairs.len());
    for (to_id, _) in fanin_pairs {
        *target_comm_fanin.entry(to_id).or_default() += 1;
    }

    let mut best_by_pair = HashMap::<(usize, usize), Bridge<'a>>::with_capacity(pair_counts.len());
    for (edge, from_id, c1, c2, from_lang, to_lang) in qualifying {
        let pair = (c1.min(c2), c1.max(c2));
        let pair_links = pair_counts[&pair];
        let rarity = 1.0 / (pair_links as f64).powf(0.75);
        let fanin = target_comm_fanin.get(&edge.to).copied().unwrap_or(0).max(1) as f64;
        let specificity = 1.0 / fanin.sqrt();
        let c1_len = graph.communities.groups[c1].members.len() as f64;
        let c2_len = graph.communities.groups[c2].members.len() as f64;
        let comm_scale = (c1_len.ln_1p() * c2_len.ln_1p()).sqrt();
        let centrality =
            1.0 + (graph.centrality.score[from_id] + graph.centrality.score[edge.to]).ln_1p();
        let boundary = if from_lang != to_lang || edge.kind == Kind::Route {
            3.0
        } else if graph.def_area_id(from_id) != graph.def_area_id(edge.to) {
            2.0
        } else {
            1.3
        };
        let confidence = if !edge.inferred {
            1.0
        } else if matches!(edge.kind, Kind::Route | Kind::Data) {
            0.85
        } else {
            0.35
        };
        let score = rarity * specificity * comm_scale * centrality * boundary * confidence;
        let support_tier = usize::from(graph.def_meta(from_id).is_support)
            + usize::from(graph.def_meta(edge.to).is_support);
        let candidate = Bridge {
            edge,
            from_id,
            to_id: edge.to,
            from_comm: c1,
            to_comm: c2,
            from_lang,
            to_lang,
            pair_links,
            score,
            support_tier,
        };
        let rank_of = |b: &Bridge<'a>| {
            (
                b.support_tier,
                Reverse(Centrality::quantize(b.score)),
                b.from_lang == b.to_lang,
                b.edge.inferred,
                kind_rank(b.edge.kind),
                &b.edge.location,
                b.to_id,
            )
        };
        match best_by_pair.get(&pair) {
            Some(existing) if rank_of(existing) <= rank_of(&candidate) => {}
            _ => {
                best_by_pair.insert(pair, candidate);
            }
        }
    }

    let mut bridges: Vec<Bridge<'a>> = best_by_pair.into_values().collect();
    bridges.sort_by_key(|b| {
        (
            b.support_tier,
            Reverse(Centrality::quantize(b.score)),
            b.from_lang == b.to_lang,
            b.edge.inferred,
            kind_rank(b.edge.kind),
            &b.edge.location,
            b.to_id,
        )
    });
    bridges
}

fn bridge_section(graph: &Graph) -> Section {
    let bridges = find_bridges(graph);
    let mut section = Section::new("bridges", format!("Bridges · {}", bridges.len()), 2);
    let limit = graph.ranked_limit;
    section.unlisted = bridges.len().saturating_sub(limit);
    for bridge in bridges.iter().take(limit) {
        let from_def = graph.definition(bridge.from_id);
        let to_def = graph.definition(bridge.to_id);
        let origin = format!(
            "{} {}",
            clip_name(name(from_def), NAME_BYTES),
            bridge.edge.location
        );
        let target = spot(to_def);
        let langs = if bridge.from_lang != bridge.to_lang {
            format!(" · {} → {}", bridge.from_lang, bridge.to_lang)
        } else {
            String::new()
        };
        let conf = if bridge.edge.inferred {
            "possible "
        } else {
            ""
        };
        let links_note = if bridge.pair_links > 1 {
            format!(" · {}", plural(bridge.pair_links, "link"))
        } else {
            String::new()
        };
        section.push(
            format!(
                "  {origin} → {target}{langs} · {conf}{}{links_note}",
                relationship(bridge.edge.kind)
            ),
            json!({
                "from": node(from_def),
                "to": node(to_def),
                "at": bridge.edge.location.to_string(),
                "kind": relationship(bridge.edge.kind),
                "possible": bridge.edge.inferred,
                "from_language": bridge.from_lang,
                "to_language": bridge.to_lang,
                "from_community": graph.communities.groups[bridge.from_comm].name,
                "to_community": graph.communities.groups[bridge.to_comm].name,
                "pair_links": bridge.pair_links,
                "score": (bridge.score * 1000.0).round() / 1000.0,
            }),
        );
    }
    section
}

/// Links that cross areas or languages, grouped by unique `(from_area, to_area)`
/// pair so multi-language pairs never emit duplicate area-pair rows.
fn link_section(graph: &Graph) -> Section {
    struct Crossing<'a> {
        count: usize,
        certain: usize,
        kinds: BTreeMap<(bool, &'static str), usize>,
        language_pairs: BTreeMap<(&'static str, &'static str), usize>,
        example: &'a Edge,
    }
    fn example_rank<'e>(
        rank_key: &[u64],
        edge: &'e Edge,
    ) -> (u8, bool, Reverse<u64>, &'e Location) {
        (
            kind_rank(edge.kind),
            edge.inferred,
            Reverse(rank_key[edge.to]),
            &edge.location,
        )
    }
    let rank_key = &graph.centrality.rank_key;
    let mut crossings = HashMap::<(usize, usize), Crossing<'_>>::new();
    let mut cached_path = "";
    let mut cached_fid = 0usize;
    for edge in &graph.index.edges {
        let src_path = edge.location.file.as_str();
        let src_fid = if src_path == cached_path && !cached_path.is_empty() {
            cached_fid
        } else {
            cached_path = src_path;
            cached_fid = graph.files.id_of(src_path);
            cached_fid
        };
        let dst_fid = graph.files.def_file[edge.to];
        let from_area = graph.area_map.file_area[src_fid];
        let to_area = graph.area_map.file_area[dst_fid];
        let from_lang = graph.files.files[src_fid].lang.unwrap_or("text");
        let to_lang = graph.files.files[dst_fid].lang.unwrap_or("text");
        if from_area == to_area && from_lang == to_lang {
            continue;
        }
        let crossing = crossings.entry((from_area, to_area)).or_insert(Crossing {
            count: 0,
            certain: 0,
            kinds: BTreeMap::new(),
            language_pairs: BTreeMap::new(),
            example: edge,
        });
        crossing.count += 1;
        crossing.certain += usize::from(!edge.inferred);
        *crossing
            .kinds
            .entry((edge.inferred, relationship(edge.kind)))
            .or_default() += 1;
        if from_lang != to_lang {
            *crossing
                .language_pairs
                .entry((from_lang, to_lang))
                .or_default() += 1;
        }
        if example_rank(rank_key, edge) < example_rank(rank_key, crossing.example) {
            crossing.example = edge;
        }
    }
    let mut crossings: Vec<_> = crossings.into_iter().collect();
    crossings.sort_by_key(|((from_aid, to_aid), crossing)| {
        let support_tier = usize::from(graph.area_map.is_support[*from_aid])
            + usize::from(graph.area_map.is_support[*to_aid]);
        (
            support_tier,
            from_aid == to_aid,
            crossing.language_pairs.is_empty(),
            Reverse(crossing.certain),
            Reverse(crossing.count),
            graph.area_map.names[*from_aid].as_str(),
            graph.area_map.names[*to_aid].as_str(),
        )
    });
    let mut section = Section::new(
        "cross_area_links",
        format!("Cross-area links · {}", crossings.len()),
        4,
    );
    let limit = graph.ranked_limit;
    section.unlisted = crossings.len().saturating_sub(limit);
    for ((from_aid, to_aid), crossing) in crossings.iter().take(limit) {
        let from = graph.area_map.names[*from_aid].as_str();
        let to = graph.area_map.names[*to_aid].as_str();
        let mut kinds: Vec<_> = crossing.kinds.iter().collect();
        kinds.sort_by_key(|((inferred, kind), count)| (Reverse(**count), *inferred, *kind));
        let kinds = kinds
            .iter()
            .map(|((inferred, kind), count)| {
                format!("{}{kind} {count}", if *inferred { "possible " } else { "" })
            })
            .collect::<Vec<_>>()
            .join(", ");
        let languages = format_language_pairs(&crossing.language_pairs);
        let example = crossing.example;
        let target_def = graph.definition(example.to);
        let origin = match example.from.map(|id| graph.definition(id)) {
            Some(definition) if definition.kind != "file" => format!(
                "{} {}",
                clip_name(name(definition), NAME_BYTES),
                example.location
            ),
            _ => example.location.to_string(),
        };
        let example_src_meta = &graph.files.files[graph.files.id_of(&example.location.file)];
        let example_dst_meta = graph.def_meta(example.to);
        let target_spot = if from_aid == to_aid {
            if example_src_meta.dir != "(root)"
                && example_dst_meta.dir_id == example_src_meta.dir_id
            {
                spot_under_dir(target_def, &example_src_meta.dir)
            } else {
                spot(target_def)
            }
        } else {
            spot(target_def)
        };
        let example_from_lang = example_src_meta.lang.unwrap_or("text");
        let example_to_lang = example_dst_meta.lang.unwrap_or("text");
        let mut value = json!({
            "from_area": from,
            "to_area": to,
            "from_language": example_from_lang,
            "to_language": example_to_lang,
            "count": crossing.count,
            "kinds": crossing.kinds.iter().map(|((inferred, kind), count)| json!({"kind": kind, "possible": inferred, "count": count})).collect::<Vec<_>>(),
            "example": {
                "at": example.location.to_string(),
                "kind": relationship(example.kind),
                "possible": example.inferred,
                "from": example.from.map(|id| node(graph.definition(id))),
                "to": node(target_def),
            },
        });
        if crossing.language_pairs.len() > 1 {
            value["language_pairs"] = json!(
                crossing
                    .language_pairs
                    .iter()
                    .map(|((src, dst), count)| json!({"from": src, "to": dst, "count": count}))
                    .collect::<Vec<_>>()
            );
        }
        section.push(
            format!("  {from} → {to}{languages} · {kinds} · {origin} → {target_spot}"),
            value,
        );
    }
    if crossings.is_empty() {
        section.title = "Cross-area links · none".into();
    }
    section
}

/// Main functions, HTTP route handlers, then uncalled orchestrators ranked by
/// their weighted reach into central symbols.
fn entry_section(graph: &Graph) -> Section {
    let definitions = &graph.index.definitions;
    let degrees = &graph.degrees;
    let centrality = &graph.centrality;

    // Track which definitions have at least one cross-file outgoing edge so
    // secondary uncalled entry points (`out == 2`) surface only true orchestrators.
    let mut has_cross_file_out = vec![false; definitions.len()];
    for edge in &graph.index.edges {
        if let Some(from) = edge.from
            && graph.files.def_file[from] != graph.files.def_file[edge.to]
        {
            has_cross_file_out[from] = true;
        }
    }

    let mut entries: Vec<(u8, usize, String)> = Vec::new();
    for (id, definition) in definitions.iter().enumerate() {
        let last = name(definition).rsplit("::").next().unwrap_or_default();
        if !definition.test
            && matches!(definition.kind.as_str(), "function" | "method")
            && matches!(last, "main" | "Main")
        {
            entries.push((0, id, "main".into()));
        }
    }
    let mut routes_by_handler = BTreeMap::<usize, Vec<&str>>::new();
    for (route, id) in graph.index.routes() {
        let list = routes_by_handler.entry(id).or_default();
        if !list.contains(&route) {
            list.push(route);
        }
    }
    for (id, routes) in routes_by_handler {
        let joined = routes.join(", ");
        entries.push((
            1,
            id,
            format!("HTTP route {}", clip_name(&joined, NAME_BYTES)),
        ));
    }
    let mut roots: Vec<(u8, usize)> = (0..definitions.len())
        .filter_map(|id| {
            let definition = &definitions[id];
            if !central(definition)
                || !matches!(definition.kind.as_str(), "function" | "method")
                || degrees.dependents[id] != 0
            {
                return None;
            }
            let meta = graph.def_meta(id);
            if meta.is_test {
                return None;
            }
            if degrees.dependencies[id] >= 3 {
                Some((2, id))
            } else if degrees.dependencies[id] == 2 && has_cross_file_out[id] && !meta.is_support {
                Some((3, id))
            } else {
                None
            }
        })
        .collect();
    roots.sort_by_key(|&(tier, id)| (tier, Reverse(centrality.out_reach[id]), graph.rank(id)));
    for (tier, id) in roots {
        entries.push((
            tier,
            id,
            format!("uncalled · out {}", degrees.dependencies[id]),
        ));
    }
    let mut listed = vec![false; definitions.len()];
    entries.retain(|(_, id, _)| {
        let first = !listed[*id];
        listed[*id] = true;
        first
    });
    entries.sort_by_key(|(order, id, _)| {
        (
            graph.def_meta(*id).is_support,
            *order,
            Reverse(centrality.out_reach[*id]),
            graph.rank(*id),
        )
    });
    let mut section = Section::new(
        "entry_points",
        format!("Entry points · {}", entries.len()),
        4,
    );
    let limit = graph.ranked_limit;
    section.unlisted = entries.len().saturating_sub(limit);
    for (_, id, reason) in entries.iter().take(limit) {
        let mut value = node(&definitions[*id]);
        value["reason"] = json!(reason);
        section.push(format!("  {} · {reason}", label(&definitions[*id])), value);
    }
    if entries.is_empty() {
        section.title = "Entry points · none detected".into();
    }
    section
}

/// Directories with test definitions or test-convention files.
fn test_section(graph: &Graph) -> Section {
    #[derive(Default)]
    struct Place<'a> {
        files: BTreeSet<&'a str>,
        tests: usize,
        example: Option<usize>,
    }
    let mut places = BTreeMap::<&str, Place>::new();
    for (id, definition) in graph.index.definitions.iter().enumerate() {
        if definition.test {
            let meta = graph.def_meta(id);
            let place = places.entry(meta.dir.as_str()).or_default();
            place.files.insert(meta.path);
            place.tests += 1;
            // Pick a concise representative test name (tie-break by location) so
            // long descriptive test names do not consume disproportionate budget.
            let replace = match place.example {
                None => true,
                Some(current) => {
                    let prev = graph.definition(current);
                    (name(definition).len(), &definition.location, id)
                        < (name(prev).len(), &prev.location, current)
                }
            };
            if replace {
                place.example = Some(id);
            }
        }
    }
    for meta in &graph.files.files {
        if meta.in_index_files && meta.is_test {
            places
                .entry(meta.dir.as_str())
                .or_default()
                .files
                .insert(meta.path);
        }
    }
    let mut places: Vec<_> = places.into_iter().collect();
    places.sort_by_key(|&(name, ref place)| {
        (
            is_fixture_test_dir(name),
            Reverse(place.tests),
            Reverse(place.files.len()),
            name,
        )
    });
    let mut section = Section::new("tests", format!("Tests · {}", places.len()), 3);
    let limit = graph.ranked_limit;
    section.unlisted = places.len().saturating_sub(limit);
    for (dir, place) in places.iter().take(limit) {
        let first = place.files.first().copied().unwrap_or_default();
        let (example, example_json) = match place.example {
            Some(id) => (
                label_under_dir(graph.definition(id), dir),
                node(graph.definition(id)),
            ),
            None => {
                let shown = if is_nested_dir(dir)
                    && let Some(rel) = first.strip_prefix(dir)
                {
                    let rel = rel.trim_start_matches("./").trim_start_matches('/');
                    if rel.is_empty() {
                        format!("{first}:1")
                    } else {
                        format!("{}:1", display_path(rel))
                    }
                } else {
                    format!("{first}:1")
                };
                (shown, json!({"file": first, "start": 1, "end": 1}))
            }
        };
        let count = if place.tests > 0 {
            format!(" · {}", plural(place.tests, "test"))
        } else {
            String::new()
        };
        section.push(
            format!(
                "  {dir} · {}{count} · e.g. {example}",
                plural(place.files.len(), "file"),
            ),
            json!({
                "directory": dir,
                "files": place.files.len(),
                "tests": place.tests,
                "example": example_json,
            }),
        );
    }
    if places.is_empty() {
        section.title = "Tests · none detected".into();
    }
    section
}

// ---------------------------------------------------------------------------
// Architectural node explainer: `justless map --explain SYMBOL`

/// Maximum reverse-call hops surfaced in `map --explain`'s `Reachable tests`
/// section, matching `Index::related_tests`.
const EXPLAIN_TEST_HOPS: usize = 16;

struct BlastRadius {
    hop1_dependents: usize,
    hop3_dependents: usize,
    reachable_tests: Vec<(usize, usize, bool)>,
}

struct ReachableTest {
    id: usize,
    hops: usize,
    inferred: bool,
    in_module: bool,
}

fn is_test_module_member(def: &Definition, module_prefix: &str) -> bool {
    if def.test {
        return true;
    }
    let rel = def
        .qualified
        .strip_prefix(module_prefix)
        .unwrap_or(&def.qualified);
    rel == "tests"
        || rel == "test"
        || rel.starts_with("tests::")
        || rel.starts_with("test::")
        || rel.contains("::tests::")
        || rel.contains("::test::")
        || rel.ends_with("::tests")
        || rel.ends_with("::test")
}

fn module_export_rank(kind: &str) -> u8 {
    match kind {
        "function" | "struct" | "enum" | "trait" | "trait alias" | "union" | "type" | "macro" => 0,
        "module" => 1,
        "method" | "constructor" => 2,
        _ => 3,
    }
}

/// Reverse BFS over incoming edges up to `max_depth` hops from `seeds` (skipping
/// internal `skip_ids` and internal file-scope edges in `skip_files`) to compute
/// 1-hop and 3-hop blast-radius counts plus all reachable tests within `max_depth`
/// hops.
fn blast_radius_from_seeds(
    index: &Index,
    seeds: &[usize],
    skip_ids: &HashSet<usize>,
    skip_files: &BTreeSet<String>,
    max_depth: usize,
) -> BlastRadius {
    let mut visited = BTreeMap::<usize, (usize, bool)>::new();
    let mut file_scopes_1 = BTreeSet::<&str>::new();
    let mut file_scopes_all = BTreeSet::<&str>::new();
    let mut queue: VecDeque<(usize, usize, bool)> =
        seeds.iter().map(|&seed| (seed, 0usize, false)).collect();

    while let Some((curr, depth, path_inferred)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let next_depth = depth + 1;
        for edge in index.incoming(curr) {
            let next_inferred = path_inferred || edge.inferred;
            match edge.from {
                Some(from) => {
                    if skip_ids.contains(&from) {
                        continue;
                    }
                    let update = match visited.get(&from) {
                        None => true,
                        Some(&(prev_depth, prev_inferred)) => {
                            next_depth < prev_depth
                                || (next_depth == prev_depth && prev_inferred && !next_inferred)
                        }
                    };
                    if update {
                        visited.insert(from, (next_depth, next_inferred));
                        queue.push_back((from, next_depth, next_inferred));
                    }
                }
                None => {
                    let file = edge.location.file.as_str();
                    if skip_files.contains(file) {
                        continue;
                    }
                    if next_depth == 1 {
                        file_scopes_1.insert(file);
                    }
                    file_scopes_all.insert(file);
                }
            }
        }
    }

    let mut hop1_files = BTreeSet::<&str>::new();
    let mut hop3_files = BTreeSet::<&str>::new();
    let mut hop1_syms = 0usize;
    let mut hop3_syms = 0usize;
    let mut reachable_tests = Vec::<(usize, usize, bool)>::new();

    for (&dep_id, &(hops, inferred)) in &visited {
        let def = &index.definitions[dep_id];
        if hops == 1 {
            hop1_syms += 1;
            hop1_files.insert(def.location.file.as_str());
        }
        hop3_syms += 1;
        hop3_files.insert(def.location.file.as_str());
        if def.test {
            reachable_tests.push((dep_id, hops, inferred));
        }
    }
    reachable_tests.sort_by_key(|&(test_id, hops, inferred)| {
        (
            hops,
            inferred,
            &index.definitions[test_id].location,
            test_id,
        )
    });

    let extra_1 = file_scopes_1
        .iter()
        .filter(|file| !hop1_files.contains(**file))
        .count();
    let extra_3 = file_scopes_all
        .iter()
        .filter(|file| !hop3_files.contains(**file))
        .count();

    BlastRadius {
        hop1_dependents: hop1_syms + extra_1,
        hop3_dependents: hop3_syms + extra_3,
        reachable_tests,
    }
}

/// 1-based PageRank rank of `id` among all non-file definitions (or all
/// definitions if `id` is a file definition).
fn symbol_rank(graph: &Graph, id: usize) -> (usize, usize) {
    let def = graph.definition(id);
    let include_files = def.kind == "file";
    let target_key = graph.rank(id);
    let mut better = 0usize;
    let mut total = 0usize;
    for (other_id, other_def) in graph.index.definitions.iter().enumerate() {
        if !include_files && other_def.kind == "file" {
            continue;
        }
        total += 1;
        if other_id != id && graph.rank(other_id) < target_key {
            better += 1;
        }
    }
    (better + 1, total.max(1))
}

#[allow(clippy::too_many_arguments)]
fn classify_role(
    graph: &Graph,
    id: usize,
    rank: usize,
    total: usize,
    bridges_count: usize,
    cross_lang_bridge: bool,
    external_comms: usize,
) -> &'static str {
    let def = graph.definition(id);
    if def.test {
        return "test";
    }
    let last = name(def).rsplit("::").next().unwrap_or_default();
    let deg_in = graph.degrees.dependents[id];
    let deg_out = graph.degrees.dependencies[id];
    let is_main =
        matches!(def.kind.as_str(), "function" | "method") && matches!(last, "main" | "Main");
    let is_route = graph.index.routes().any(|(_, route_id)| route_id == id);
    let is_orchestrator = central(def)
        && matches!(def.kind.as_str(), "function" | "method")
        && deg_in == 0
        && deg_out >= 2
        && !graph.def_meta(id).is_test;
    if is_main || is_route || is_orchestrator {
        return "entry point";
    }
    let is_hub = central(def)
        && (graph.centrality.caller_areas[id] >= 2
            || (graph.centrality.caller_files[id] >= 3 && deg_in >= 5)
            || (deg_in >= 3 && rank <= (total / 20).max(3) && graph.centrality.score[id] > 0.0));
    if is_hub && !(deg_in < 5 && cross_lang_bridge && deg_out > 0) {
        return "hub";
    }
    if bridges_count > 0
        && (cross_lang_bridge || (deg_in > 0 && deg_out > 0) || external_comms >= 2)
    {
        return "bridge";
    }
    if deg_out == 0 || (deg_in == 0 && deg_out <= 1) {
        return "leaf";
    }
    "internal"
}

#[allow(clippy::too_many_arguments)]
fn classify_module_role(
    deg_in: usize,
    deg_out: usize,
    caller_files: usize,
    caller_areas: usize,
    rank: usize,
    total: usize,
    score: f64,
    bridges_count: usize,
    cross_lang_bridge: bool,
    external_comms: usize,
) -> &'static str {
    let is_hub = caller_areas >= 2
        || (caller_files >= 3 && deg_in >= 5)
        || (deg_in >= 3 && rank <= (total / 20).max(3) && score > 0.0);
    if is_hub && !(deg_in < 5 && cross_lang_bridge && deg_out > 0) {
        return "hub";
    }
    if bridges_count > 0
        && (cross_lang_bridge || (deg_in > 0 && deg_out > 0) || external_comms >= 2)
    {
        return "bridge";
    }
    if deg_out == 0 || (deg_in == 0 && deg_out <= 1) {
        return "leaf";
    }
    "internal"
}

fn edge_rank(edge: &Edge) -> (bool, u8, &Location) {
    (edge.inferred, kind_rank(edge.kind), &edge.location)
}

fn route_templates_by_def(index: &Index) -> BTreeMap<usize, Vec<&str>> {
    let mut map = BTreeMap::<usize, Vec<&str>>::new();
    for (route, id) in index.routes() {
        let list = map.entry(id).or_default();
        if !list.contains(&route) {
            list.push(route);
        }
    }
    map
}

fn edge_kind_display<'a>(
    edge: &Edge,
    routes_by_def: &'a BTreeMap<usize, Vec<&'a str>>,
) -> (Cow<'static, str>, Option<&'a [&'a str]>) {
    if edge.kind == Kind::Route
        && let Some(paths) = routes_by_def.get(&edge.to)
        && !paths.is_empty()
    {
        let joined = paths.join(", ");
        return (
            Cow::Owned(format!("HTTP route {}", clip_name(&joined, 48))),
            Some(paths.as_slice()),
        );
    }
    (Cow::Borrowed(relationship(edge.kind)), None)
}

fn build_explain<'a>(
    index: &'a Index,
    id: usize,
    budget: usize,
) -> (
    Vec<String>,
    Vec<Section>,
    Map<String, Value>,
    Option<RustModuleInfo>,
) {
    let graph = Graph::new(index, budget);
    let routes_by_def = route_templates_by_def(index);
    let imports = Imports::from_index(None, index, &graph.files);
    let module_info = index.rust_module_info(id, |_| true);
    let def = graph.definition(id);
    let self_fid = graph.files.def_file[id];
    let in_import_cycle = imports.components().iter().any(|component| {
        component.binary_search(&self_fid).is_ok()
            || module_info.as_ref().is_some_and(|info| {
                info.files
                    .iter()
                    .any(|file| component.binary_search(&graph.files.id_of(file)).is_ok())
            })
    });

    // When explaining a file-backed Rust `pub mod`, aggregate external callers,
    // external dependencies, cross-community bridges, blast radius, and both
    // in-module and external tests across the module's backing definitions.
    let module_prefix = format!("{}::", def.qualified);
    let mut module_ids = HashSet::<usize>::new();
    let mut prod_members = Vec::<usize>::new();
    let mut in_module_tests = Vec::<usize>::new();
    let mut direct_top_by_name = HashMap::<&str, usize>::new();
    if let Some(ref info) = module_info {
        module_ids.insert(id);
        for &mid in &info.members {
            module_ids.insert(mid);
            let mdef = graph.definition(mid);
            if mdef.test {
                in_module_tests.push(mid);
            } else if !is_test_module_member(mdef, &module_prefix) {
                prod_members.push(mid);
                if let Some(rel) = mdef.qualified.strip_prefix(&module_prefix)
                    && !rel.contains("::")
                {
                    direct_top_by_name.entry(rel).or_insert(mid);
                }
            }
        }
        in_module_tests.sort_by(|&a, &b| {
            let da = graph.definition(a);
            let db = graph.definition(b);
            (da.location.file.as_str(), da.location.start, a).cmp(&(
                db.location.file.as_str(),
                db.location.start,
                b,
            ))
        });
    } else {
        module_ids.insert(id);
    }

    let (self_file, self_dir_id, self_lang) = if let Some(ref info) = module_info {
        let root_fid = graph.files.id_of(&info.root_file);
        let meta = &graph.files.files[root_fid];
        (meta.path, meta.dir_id, meta.indexed_lang.unwrap_or("Rust"))
    } else {
        let self_meta = graph.def_meta(id);
        (
            self_meta.path,
            self_meta.dir_id,
            self_meta.indexed_lang.unwrap_or("text"),
        )
    };

    let self_comm = if module_info.is_some() {
        let mut counts = BTreeMap::<usize, usize>::new();
        for &mid in &prod_members {
            if central(graph.definition(mid))
                && let Some(comm) = graph.communities.of[mid]
            {
                *counts.entry(comm).or_default() += 1;
            }
        }
        if counts.is_empty() {
            for &mid in &prod_members {
                if let Some(comm) = graph.communities.of[mid] {
                    *counts.entry(comm).or_default() += 1;
                }
            }
        }
        counts
            .into_iter()
            .max_by_key(|&(comm, count)| (count, Reverse(comm)))
            .map(|(comm, _)| comm)
            .or(graph.communities.of[id])
    } else {
        graph.communities.of[id]
    };

    let limit = graph.ranked_limit;
    let related_limit = limit.max(64);
    let empty_files = BTreeSet::<String>::new();
    let blast_seeds: Vec<usize> = if module_info.is_some() {
        let mut seeds = Vec::with_capacity(prod_members.len() + 1);
        seeds.push(id);
        seeds.extend(prod_members.iter().copied());
        seeds
    } else {
        vec![id]
    };
    let skip_files = module_info
        .as_ref()
        .map_or(&empty_files, |info| &info.files);
    let blast = blast_radius_from_seeds(index, &blast_seeds, &module_ids, skip_files, 3);

    // Combine ≤3-hop blast-radius tests (all edge kinds) with ≤16-hop reverse-call
    // `Index::related_tests`, plus in-module tests for file-backed Rust modules.
    let reachable_tests: Vec<ReachableTest> = if module_info.is_some() {
        let mut best_external = BTreeMap::<usize, (usize, bool)>::new();
        let mut record_ext = |test_id: usize, hops: usize, inferred: bool| {
            if module_ids.contains(&test_id) {
                return;
            }
            best_external
                .entry(test_id)
                .and_modify(|prev| {
                    if (hops, inferred) < *prev {
                        *prev = (hops, inferred);
                    }
                })
                .or_insert((hops, inferred));
        };
        for &(test_id, hops, inferred) in &blast.reachable_tests {
            record_ext(test_id, hops, inferred);
        }
        for (test_id, hops, inferred) in index.related_tests_from_seeds_where(
            &blast_seeds,
            &[],
            &module_ids,
            related_limit,
            |_| true,
        ) {
            record_ext(test_id, hops, inferred);
        }
        let mut external: Vec<ReachableTest> = best_external
            .into_iter()
            .map(|(test_id, (hops, inferred))| ReachableTest {
                id: test_id,
                hops,
                inferred,
                in_module: false,
            })
            .collect();
        external.sort_by_key(|t| (t.hops, t.inferred, &index.definitions[t.id].location, t.id));
        let in_mod: Vec<ReachableTest> = in_module_tests
            .iter()
            .map(|&tid| ReachableTest {
                id: tid,
                hops: 0,
                inferred: false,
                in_module: true,
            })
            .collect();
        let mut combined = Vec::with_capacity(in_mod.len() + external.len());
        if in_mod.len() > 8 && !external.is_empty() {
            let mut in_iter = in_mod.into_iter();
            let mut ext_iter = external.into_iter();
            combined.extend(in_iter.by_ref().take(8));
            combined.extend(ext_iter.by_ref().take(8));
            combined.extend(in_iter);
            combined.extend(ext_iter);
        } else {
            combined.extend(in_mod);
            combined.extend(external);
        }
        combined
    } else {
        let mut best = BTreeMap::<usize, (usize, bool)>::new();
        let mut record = |test_id: usize, hops: usize, inferred: bool| {
            if test_id == id {
                return;
            }
            best.entry(test_id)
                .and_modify(|prev| {
                    if (hops, inferred) < *prev {
                        *prev = (hops, inferred);
                    }
                })
                .or_insert((hops, inferred));
        };
        for &(test_id, hops, inferred) in &blast.reachable_tests {
            record(test_id, hops, inferred);
        }
        for (test_id, hops, inferred) in index.related_tests(id, related_limit) {
            record(test_id, hops, inferred);
        }
        let mut tests: Vec<ReachableTest> = best
            .into_iter()
            .map(|(test_id, (hops, inferred))| ReachableTest {
                id: test_id,
                hops,
                inferred,
                in_module: false,
            })
            .collect();
        tests.sort_by_key(|t| (t.hops, t.inferred, &index.definitions[t.id].location, t.id));
        tests
    };

    // Cross-community & cross-language bridges incident to `id` (or the module).
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum Dir {
        Out,
        In,
    }
    struct NodeBridge<'b> {
        dir: Dir,
        other: usize,
        edge: &'b Edge,
        sites: usize,
        other_lang: &'static str,
        other_comm: Option<usize>,
    }
    let mut bridge_map = BTreeMap::<(Dir, usize), NodeBridge<'a>>::new();
    let mut record_bridge = |dir: Dir, other: usize, edge: &'a Edge| {
        if module_ids.contains(&other) {
            return;
        }
        let other_def = graph.definition(other);
        if matches!(other_def.kind.as_str(), "file" | "module") || other_def.test {
            return;
        }
        let other_meta = graph.def_meta(other);
        let other_lang = other_meta.indexed_lang.unwrap_or("text");
        let other_comm = graph.communities.of[other];
        let crosses_lang = other_lang != self_lang;
        let crosses_comm = match (self_comm, other_comm) {
            (Some(c1), Some(c2)) => c1 != c2,
            (Some(_), None) | (None, Some(_)) => other_meta.dir_id != self_dir_id,
            (None, None) => false,
        };
        let crosses_route = edge.kind == Kind::Route;
        if !crosses_lang && !crosses_comm && !crosses_route {
            return;
        }
        bridge_map
            .entry((dir, other))
            .and_modify(|entry| {
                entry.sites += 1;
                if edge_rank(edge) < edge_rank(entry.edge) {
                    entry.edge = edge;
                }
            })
            .or_insert(NodeBridge {
                dir,
                other,
                edge,
                sites: 1,
                other_lang,
                other_comm,
            });
    };
    if let Some(ref info) = module_info {
        for &src_id in &blast_seeds {
            for edge in index.outgoing(src_id) {
                record_bridge(Dir::Out, edge.to, edge);
            }
        }
        for target_id in std::iter::once(id).chain(info.members.iter().copied()) {
            for edge in index.incoming(target_id) {
                if let Some(from) = edge.from {
                    record_bridge(Dir::In, from, edge);
                }
            }
        }
    } else {
        for edge in index.outgoing(id) {
            record_bridge(Dir::Out, edge.to, edge);
        }
        for edge in index.incoming(id) {
            if let Some(from) = edge.from {
                record_bridge(Dir::In, from, edge);
            }
        }
    }
    let mut node_bridges: Vec<NodeBridge<'_>> = bridge_map.into_values().collect();
    node_bridges.sort_by_key(|b| {
        (
            b.other_lang == self_lang && b.edge.kind != Kind::Route,
            b.edge.inferred,
            kind_rank(b.edge.kind),
            graph.rank(b.other),
        )
    });
    let cross_lang_bridge = node_bridges
        .iter()
        .any(|b| b.other_lang != self_lang || b.edge.kind == Kind::Route);
    let external_comms = node_bridges
        .iter()
        .filter_map(|b| b.other_comm)
        .filter(|&c| Some(c) != self_comm)
        .collect::<BTreeSet<_>>()
        .len();

    // Grouped inward callers (aggregated externally for file-backed Rust modules).
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum CallerKey<'a> {
        Symbol(usize),
        FileScope(&'a str),
    }
    struct GroupedEdge<'a> {
        edge: &'a Edge,
        sites: usize,
    }
    let mut callers_map = BTreeMap::<CallerKey<'_>, GroupedEdge<'_>>::new();
    let mut external_ref_counts = HashMap::<usize, usize>::new();
    let mut mod_caller_files = BTreeSet::<usize>::new();
    let mut mod_caller_areas = BTreeSet::<usize>::new();
    if let Some(ref info) = module_info {
        for target_id in std::iter::once(id).chain(info.members.iter().copied()) {
            for edge in index.incoming(target_id) {
                let is_internal = match edge.from {
                    Some(from) => module_ids.contains(&from),
                    None => info.files.contains(&edge.location.file),
                };
                if is_internal {
                    continue;
                }
                if target_id != id {
                    *external_ref_counts.entry(target_id).or_default() += 1;
                    if let Some(rel) = graph
                        .definition(target_id)
                        .qualified
                        .strip_prefix(&module_prefix)
                        && let Some((owner, _)) = rel.split_once("::")
                        && let Some(&owner_id) = direct_top_by_name.get(owner)
                        && graph.definition(owner_id).kind != "module"
                    {
                        *external_ref_counts.entry(owner_id).or_default() += 1;
                    }
                }
                let (key, caller_fid, caller_is_test) = match edge.from {
                    Some(from) => {
                        let cfid = graph.files.def_file[from];
                        let is_t = graph.definition(from).test || graph.files.files[cfid].is_test;
                        (CallerKey::Symbol(from), cfid, is_t)
                    }
                    None => {
                        let cfid = graph.files.id_of(edge.location.file.as_str());
                        (
                            CallerKey::FileScope(edge.location.file.as_str()),
                            cfid,
                            graph.files.files[cfid].is_test,
                        )
                    }
                };
                if !caller_is_test && !info.files.contains(graph.files.files[caller_fid].path) {
                    mod_caller_files.insert(caller_fid);
                    mod_caller_areas.insert(graph.area_map.file_area[caller_fid]);
                }
                callers_map
                    .entry(key)
                    .and_modify(|entry| {
                        entry.sites += 1;
                        if edge_rank(edge) < edge_rank(entry.edge) {
                            entry.edge = edge;
                        }
                    })
                    .or_insert(GroupedEdge { edge, sites: 1 });
            }
        }
    } else {
        for edge in index.incoming(id) {
            if edge.from == Some(id) {
                continue;
            }
            let key = match edge.from {
                Some(from) => CallerKey::Symbol(from),
                None => CallerKey::FileScope(edge.location.file.as_str()),
            };
            callers_map
                .entry(key)
                .and_modify(|entry| {
                    entry.sites += 1;
                    if edge_rank(edge) < edge_rank(entry.edge) {
                        entry.edge = edge;
                    }
                })
                .or_insert(GroupedEdge { edge, sites: 1 });
        }
    }
    let mut callers: Vec<(CallerKey<'_>, GroupedEdge<'_>)> = callers_map.into_iter().collect();
    callers.sort_by_key(|(key, grouped)| {
        let is_test = match *key {
            CallerKey::Symbol(from) => graph.definition(from).test,
            CallerKey::FileScope(file) => is_test_file(file),
        };
        let central_score = match *key {
            CallerKey::Symbol(from) => graph.centrality.rank_key[from],
            CallerKey::FileScope(_) => 0,
        };
        (
            is_test,
            grouped.edge.inferred,
            Reverse(central_score),
            Reverse(grouped.sites),
            &grouped.edge.location,
        )
    });

    // Grouped outward dependencies (aggregated externally for file-backed Rust modules).
    let mut deps_map = BTreeMap::<usize, GroupedEdge<'_>>::new();
    if module_info.is_some() {
        for &src_id in &blast_seeds {
            for edge in index.outgoing(src_id) {
                if module_ids.contains(&edge.to) {
                    continue;
                }
                deps_map
                    .entry(edge.to)
                    .and_modify(|entry| {
                        entry.sites += 1;
                        if edge_rank(edge) < edge_rank(entry.edge) {
                            entry.edge = edge;
                        }
                    })
                    .or_insert(GroupedEdge { edge, sites: 1 });
            }
        }
    } else {
        for edge in index.outgoing(id) {
            if edge.to == id {
                continue;
            }
            deps_map
                .entry(edge.to)
                .and_modify(|entry| {
                    entry.sites += 1;
                    if edge_rank(edge) < edge_rank(entry.edge) {
                        entry.edge = edge;
                    }
                })
                .or_insert(GroupedEdge { edge, sites: 1 });
        }
    }
    let mut deps: Vec<(usize, GroupedEdge<'_>)> = deps_map.into_iter().collect();
    deps.sort_by_key(|&(target, ref grouped)| {
        (
            grouped.edge.inferred,
            kind_rank(grouped.edge.kind),
            graph.rank(target),
        )
    });

    // Rank, degrees, centrality summary, and architectural role.
    let (
        rank,
        total_symbols,
        centrality_score,
        caller_files_count,
        caller_areas_count,
        deg_in,
        certain_in,
        deg_out,
        certain_out,
        role,
    ) = if module_info.is_some() {
        let peak_id = prod_members
            .iter()
            .copied()
            .filter(|&mid| central(graph.definition(mid)))
            .min_by_key(|&mid| graph.rank(mid))
            .or_else(|| {
                prod_members
                    .iter()
                    .copied()
                    .min_by_key(|&mid| graph.rank(mid))
            })
            .unwrap_or(id);
        let (rank, total_symbols) = symbol_rank(&graph, peak_id);
        let score = graph.centrality.score[peak_id];
        let deg_in = callers.len();
        let certain_in = callers.iter().filter(|(_, g)| !g.edge.inferred).count();
        let deg_out = deps.len();
        let certain_out = deps.iter().filter(|(_, g)| !g.edge.inferred).count();
        let cf = mod_caller_files.len();
        let ca = mod_caller_areas.len();
        let role = classify_module_role(
            deg_in,
            deg_out,
            cf,
            ca,
            rank,
            total_symbols,
            score,
            node_bridges.len(),
            cross_lang_bridge,
            external_comms,
        );
        (
            rank,
            total_symbols,
            score,
            cf,
            ca,
            deg_in,
            certain_in,
            deg_out,
            certain_out,
            role,
        )
    } else {
        let (rank, total_symbols) = symbol_rank(&graph, id);
        let role = classify_role(
            &graph,
            id,
            rank,
            total_symbols,
            node_bridges.len(),
            cross_lang_bridge,
            external_comms,
        );
        (
            rank,
            total_symbols,
            graph.centrality.score[id],
            graph.centrality.caller_files[id],
            graph.centrality.caller_areas[id],
            graph.degrees.dependents[id],
            graph.degrees.certain_dependents[id],
            graph.degrees.dependencies[id],
            graph.degrees.certain_dependencies[id],
            role,
        )
    };

    // Header lines: Identity & Role, (optional Module backing file & exports),
    // Centrality & Blast Radius, Owning Community.
    let self_routes = routes_by_def.get(&id).map(Vec::as_slice).unwrap_or(&[]);
    let route_suffix = if self_routes.is_empty() {
        String::new()
    } else {
        format!(
            " · HTTP route {}",
            clip_name(&self_routes.join(", "), NAME_BYTES)
        )
    };
    let mut header = vec![format!(
        "Explain · {} [{}] {} · role: {role}{route_suffix}",
        def.qualified,
        kind(def),
        def.location
    )];
    if let Some(ref info) = module_info {
        let extra_files = info.files.len().saturating_sub(1);
        let file_part = if extra_files == 0 {
            format!("file: {}", display_path(&info.root_file))
        } else {
            let noun = if extra_files == 1 {
                "submodule file"
            } else {
                "submodule files"
            };
            format!(
                "file: {} (+{extra_files} {noun})",
                display_path(&info.root_file)
            )
        };
        let counts_part = if in_module_tests.is_empty() {
            plural(prod_members.len(), "symbol")
        } else {
            format!(
                "{}, {}",
                plural(prod_members.len(), "symbol"),
                plural(in_module_tests.len(), "test")
            )
        };
        let mut exports: Vec<(usize, &str, usize)> = prod_members
            .iter()
            .copied()
            .filter_map(|mid| {
                let rel = graph
                    .definition(mid)
                    .qualified
                    .strip_prefix(&module_prefix)?;
                if rel.contains("::") {
                    return None;
                }
                let ext = external_ref_counts.get(&mid).copied().unwrap_or(0);
                Some((mid, rel, ext))
            })
            .collect();
        exports.sort_by(|&(id_a, _, ext_a), &(id_b, _, ext_b)| {
            let da = graph.definition(id_a);
            let db = graph.definition(id_b);
            (
                Reverse(ext_a > 0),
                module_export_rank(&da.kind),
                Reverse(ext_a),
                da.location.file.as_str(),
                da.location.start,
                id_a,
            )
                .cmp(&(
                    Reverse(ext_b > 0),
                    module_export_rank(&db.kind),
                    Reverse(ext_b),
                    db.location.file.as_str(),
                    db.location.start,
                    id_b,
                ))
        });
        let exports_part = if exports.is_empty() {
            String::new()
        } else {
            let names = exports
                .iter()
                .take(3)
                .map(|&(_, rel, _)| clip_name(rel, NAME_BYTES))
                .collect::<Vec<_>>()
                .join(", ");
            format!(" · exports: {names}")
        };
        header.push(format!(
            "Module · {file_part} · {counts_part}{exports_part}"
        ));
    }
    header.push(format!(
        "Centrality · rank #{} of {} · {} · blast: {} (1-hop), {} (3-hop), {}",
        format_count(rank),
        format_count(total_symbols),
        describe_degree(deg_in, certain_in, deg_out, certain_out),
        plural(blast.hop1_dependents, "dependent"),
        plural(blast.hop3_dependents, "dependent"),
        plural(reachable_tests.len(), "test"),
    ));

    let cycle_suffix = if in_import_cycle {
        " · import cycle (map --cycles)"
    } else {
        ""
    };
    let community_json = match self_comm {
        Some(comm_idx) => {
            let comm = &graph.communities.groups[comm_idx];
            let mut peers: Vec<usize> = comm
                .members
                .iter()
                .copied()
                .filter(|&member| {
                    !module_ids.contains(&member) && central(graph.definition(member))
                })
                .collect();
            peers.sort_by_key(|&member| graph.rank(member));
            peers.truncate(3);
            let peer_text = if peers.is_empty() {
                String::new()
            } else {
                let names = peers
                    .iter()
                    .map(|&peer| clip_name(name(graph.definition(peer)), NAME_BYTES))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" · peers: {names}")
            };
            header.push(format!(
                "Community · {} · {}, {}{peer_text}{cycle_suffix}",
                comm.name,
                plural(comm.members.len(), "symbol"),
                plural(comm.files.len(), "file"),
            ));
            json!({
                "name": comm.name,
                "symbols": comm.members.len(),
                "files": comm.files.keys().collect::<Vec<_>>(),
                "peers": peers.iter().map(|&peer| node(graph.definition(peer))).collect::<Vec<_>>(),
            })
        }
        None => {
            header.push(format!("Community · isolated ({self_file}){cycle_suffix}"));
            Value::Null
        }
    };

    // Section 0: Cross-community bridges.
    let mut bridges_section = Section::new(
        "bridges",
        if node_bridges.is_empty() {
            "Cross-community bridges · none".into()
        } else {
            format!("Cross-community bridges · {}", node_bridges.len())
        },
        3,
    );
    bridges_section.unlisted = node_bridges.len().saturating_sub(limit);
    for bridge in node_bridges.iter().take(limit) {
        let other_def = graph.definition(bridge.other);
        let arrow = match bridge.dir {
            Dir::Out => "→",
            Dir::In => "←",
        };
        let direction = match bridge.dir {
            Dir::Out => "outgoing",
            Dir::In => "incoming",
        };
        let conf = if bridge.edge.inferred {
            "possible "
        } else {
            ""
        };
        let sites = if bridge.sites > 1 {
            format!(" ×{}", bridge.sites)
        } else {
            String::new()
        };
        let lang_note = if bridge.other_lang != self_lang {
            match bridge.dir {
                Dir::Out => format!(" · {self_lang} → {}", bridge.other_lang),
                Dir::In => format!(" · {} → {self_lang}", bridge.other_lang),
            }
        } else {
            String::new()
        };
        let comm_name = bridge
            .other_comm
            .map(|c| graph.communities.groups[c].name.as_str());
        let comm_note = comm_name
            .map(|name| format!(" · {name}"))
            .unwrap_or_default();
        let (kind_text, route_paths) = edge_kind_display(bridge.edge, &routes_by_def);
        let mut item = json!({
            "direction": direction,
            "symbol": node(other_def),
            "kind": relationship(bridge.edge.kind),
            "possible": bridge.edge.inferred,
            "at": bridge.edge.location.to_string(),
            "sites": bridge.sites,
            "language": bridge.other_lang,
            "community": comm_name,
        });
        if let Some(paths) = route_paths {
            item["routes"] = json!(paths);
        }
        bridges_section.push(
            format!(
                "  {arrow} {} · {conf}{kind_text} at {}{sites}{lang_note}{comm_note}",
                label(other_def),
                bridge.edge.location,
            ),
            item,
        );
    }

    // Section 1: Grouped inward callers.
    let mut callers_section = Section::new(
        "callers",
        if callers.is_empty() {
            "Callers · none".into()
        } else {
            format!("Callers · {}", callers.len())
        },
        4,
    );
    callers_section.unlisted = callers.len().saturating_sub(limit);
    for (key, grouped) in callers.iter().take(limit) {
        let conf = if grouped.edge.inferred {
            "possible "
        } else {
            ""
        };
        let sites = if grouped.sites > 1 {
            format!(" ×{}", grouped.sites)
        } else {
            String::new()
        };
        let (kind_text, route_paths) = edge_kind_display(grouped.edge, &routes_by_def);
        match *key {
            CallerKey::Symbol(from) => {
                let caller_def = graph.definition(from);
                let mut item = json!({
                    "symbol": node(caller_def),
                    "kind": relationship(grouped.edge.kind),
                    "possible": grouped.edge.inferred,
                    "at": grouped.edge.location.to_string(),
                    "sites": grouped.sites,
                });
                if let Some(paths) = route_paths {
                    item["routes"] = json!(paths);
                }
                callers_section.push(
                    format!(
                        "  {} · {conf}{kind_text} at {}{sites}",
                        label(caller_def),
                        grouped.edge.location,
                    ),
                    item,
                );
            }
            CallerKey::FileScope(file) => {
                let mut item = json!({
                    "file_scope": file,
                    "kind": relationship(grouped.edge.kind),
                    "possible": grouped.edge.inferred,
                    "at": grouped.edge.location.to_string(),
                    "sites": grouped.sites,
                });
                if let Some(paths) = route_paths {
                    item["routes"] = json!(paths);
                }
                callers_section.push(
                    format!(
                        "  file scope · {conf}{kind_text} at {}{sites}",
                        grouped.edge.location,
                    ),
                    item,
                );
            }
        }
    }

    // Section 2: Grouped outward dependencies.
    let mut deps_section = Section::new(
        "dependencies",
        if deps.is_empty() {
            "Dependencies · none".into()
        } else {
            format!("Dependencies · {}", deps.len())
        },
        4,
    );
    deps_section.unlisted = deps.len().saturating_sub(limit);
    for (target, grouped) in deps.iter().take(limit) {
        let target_def = graph.definition(*target);
        let conf = if grouped.edge.inferred {
            "possible "
        } else {
            ""
        };
        let sites = if grouped.sites > 1 {
            format!(" ×{}", grouped.sites)
        } else {
            String::new()
        };
        let (kind_text, route_paths) = edge_kind_display(grouped.edge, &routes_by_def);
        let mut item = json!({
            "symbol": node(target_def),
            "kind": relationship(grouped.edge.kind),
            "possible": grouped.edge.inferred,
            "at": grouped.edge.location.to_string(),
            "sites": grouped.sites,
        });
        if let Some(paths) = route_paths {
            item["routes"] = json!(paths);
        }
        deps_section.push(
            format!(
                "  {} · {conf}{kind_text} at {}{sites}",
                label(target_def),
                grouped.edge.location,
            ),
            item,
        );
    }

    // Section 3: Reachable tests (up to 16 hops, plus in-module tests for Rust modules).
    let mut tests_section = Section::new(
        "reachable_tests",
        if reachable_tests.is_empty() {
            format!("Reachable tests (≤{EXPLAIN_TEST_HOPS} hops) · none")
        } else {
            format!(
                "Reachable tests (≤{EXPLAIN_TEST_HOPS} hops) · {}",
                reachable_tests.len()
            )
        },
        3,
    );
    tests_section.unlisted = reachable_tests.len().saturating_sub(limit);
    for test in reachable_tests.iter().take(limit) {
        let test_def = graph.definition(test.id);
        if test.in_module {
            tests_section.push(
                format!("  {} · in module", label(test_def)),
                json!({
                    "symbol": node(test_def),
                    "hops": 0,
                    "in_module": true,
                    "possible": false,
                }),
            );
        } else {
            let possible = if test.inferred { " (possible)" } else { "" };
            tests_section.push(
                format!(
                    "  {} · {}{possible}",
                    label(test_def),
                    plural(test.hops, "hop")
                ),
                json!({
                    "symbol": node(test_def),
                    "hops": test.hops,
                    "possible": test.inferred,
                }),
            );
        }
    }

    let mut summary = Map::new();
    summary.insert("symbol".into(), node(def));
    summary.insert("role".into(), json!(role));
    if let Some(ref info) = module_info {
        summary.insert(
            "module".into(),
            json!({
                "file": info.root_file,
                "files": info.files.iter().collect::<Vec<_>>(),
                "definitions": prod_members.len(),
                "tests": in_module_tests.len(),
            }),
        );
    }
    if !self_routes.is_empty() {
        summary.insert("routes".into(), json!(self_routes));
    }
    if in_import_cycle {
        summary.insert("in_import_cycle".into(), json!(true));
    }
    summary.insert(
        "centrality".into(),
        json!({
            "rank": rank,
            "total_symbols": total_symbols,
            "score": (centrality_score * 1000.0).round() / 1000.0,
            "caller_files": caller_files_count,
            "caller_areas": caller_areas_count,
        }),
    );
    summary.insert(
        "degree".into(),
        json!({
            "in": deg_in,
            "out": deg_out,
            "possible_in": deg_in - certain_in,
            "possible_out": deg_out - certain_out,
        }),
    );
    summary.insert(
        "blast_radius".into(),
        json!({
            "hop_1": blast.hop1_dependents,
            "hop_3": blast.hop3_dependents,
            "reachable_tests": reachable_tests.len(),
        }),
    );
    summary.insert("community".into(), community_json);

    let sections = vec![
        bridges_section,
        callers_section,
        deps_section,
        tests_section,
    ];
    (header, sections, summary, module_info)
}

fn explain(
    workspace: &Workspace,
    index: &Index,
    symbol: &str,
    budget: usize,
    json: bool,
) -> Result<()> {
    let id = index.select(symbol)?;
    let def = &index.definitions[id];
    let (header, sections, summary, module_info) = build_explain(index, id, budget);
    let sym_name = name(def);
    let footer = [match module_info.as_ref() {
        Some(info) => format!(
            "Next: {} read {} --outline, query {sym_name} or affected {sym_name}",
            workspace.invocation().files,
            shell_path(&info.root_file),
        ),
        None => format!(
            "Next: {} expand {} L{}-{}, query {sym_name} or affected {sym_name}",
            workspace.invocation().files,
            shell_path(&def.location.file),
            def.location.start,
            def.location.end,
        ),
    }];
    let (shown_bytes, shown) = emit_measured(
        &header,
        &sections,
        &footer,
        &EXPLAIN_ORDER,
        Fill::RoundRobin,
        budget,
        json.then_some(summary),
    )?;
    let mut files = collect_section_files(&sections, &shown);
    files.insert(def.location.file.as_str());
    if let Some(ref info) = module_info {
        for file in &info.files {
            files.insert(file.as_str());
        }
    }
    justless_state::history::record_graph_files(workspace, "map", shown_bytes, files);
    Ok(())
}

// ---------------------------------------------------------------------------
// Circular imports: `justless map --cycles`

/// Cycles kept per strongly connected component, and in all.
const CYCLES_PER_COMPONENT: usize = 32;
const MAX_CYCLES: usize = 256;
/// Import links the cycle search may follow in all before it stops.
const CYCLE_SEARCH_LINKS: usize = 8_000_000;

/// Which files import which, in compressed sparse rows over [`FileIndex`] ids:
/// file `a` imports file `b` when a certain import in `a` names a definition
/// in `b` or a module that `b` holds, including a Python submodule `b` that `a`
/// imports from a package it is in, as `from . import b` does. Each row is
/// sorted by file, so by path, and keeps the first line of the imports between
/// the two files.
struct Imports {
    offsets: Vec<u32>,
    targets: Vec<(u32, usize)>,
    /// The first line where a file imports its own module. Importing an item
    /// of the same file, as `use super::x` in a nested module does, is no
    /// self-import, and neither is a Python package's `__init__.py` taking names
    /// from its own package, which runs nothing again.
    itself: Vec<Option<usize>>,
}

impl Imports {
    fn new(workspace: &Workspace, index: &Index, files: &FileIndex<'_>) -> Self {
        Self::from_index(Some(workspace), index, files)
    }

    fn from_index(workspace: Option<&Workspace>, index: &Index, files: &FileIndex<'_>) -> Self {
        let count = files.files.len();
        // A Rust `mod x;` line declares a module whose items are in another file,
        // so `use crate::x` imports that file and not the declaring one, even
        // when the module has no items of its own. Other modules, such as C#
        // namespaces, hold their items in their own file.
        let mut module_files = HashMap::<&str, usize>::new();
        for (id, definition) in index.definitions.iter().enumerate() {
            if let Some((parent, _)) = definition.qualified.rsplit_once("::") {
                let file = module_files.entry(parent).or_insert(files.def_file[id]);
                *file = (*file).min(files.def_file[id]);
            }
        }
        let mut itself = vec![None::<usize>; count];
        // Imports of a Python package from a module inside it, its `__init__.py`
        // included, by module: the package's `__init__.py` and the line. As
        // `from . import x` they can name submodules rather than the package.
        let mut packaged = BTreeMap::<usize, Vec<(usize, usize)>>::new();
        let mut links = Vec::new();
        for edge in &index.edges {
            if edge.kind != Kind::Import || edge.inferred {
                continue;
            }
            let target = &index.definitions[edge.to];
            let declared = files.def_file[edge.to];
            let to = match target.kind.as_str() {
                "module" => module_files
                    .get(target.qualified.as_str())
                    .copied()
                    .or_else(|| module_file(files, &target.qualified, declared))
                    .unwrap_or(declared),
                _ => declared,
            };
            let from = files.id_of(&edge.location.file);
            let line = edge.location.start;
            if target.kind == "file" && in_package(files, from, to) {
                packaged.entry(from).or_default().push((to, line));
            } else if from != to {
                links.push((from as u32, to as u32, line));
            } else if target.kind == "file" {
                let first = &mut itself[from];
                *first = Some(first.map_or(line, |seen| seen.min(line)));
            }
        }
        if !packaged.is_empty()
            && let Some(workspace) = workspace
        {
            let defined = package_names(index, files, &packaged);
            let mut parsers = justless_syntax::polyglot::Parsers::default();
            for (&from, imports) in &packaged {
                let found = package_links(workspace, files, &defined, &mut parsers, from, imports);
                links.extend(
                    found
                        .into_iter()
                        .filter(|&(to, _)| to != from)
                        .map(|(to, line)| (from as u32, to as u32, line)),
                );
            }
        }
        links.sort_unstable();
        links.dedup_by_key(|link| (link.0, link.1));
        let mut offsets = vec![0u32; count + 1];
        for &(from, _, _) in &links {
            offsets[from as usize + 1] += 1;
        }
        for file in 0..count {
            offsets[file + 1] += offsets[file];
        }
        let targets = links.into_iter().map(|(_, to, line)| (to, line)).collect();
        Self {
            offsets,
            targets,
            itself,
        }
    }

    fn of(&self, file: usize) -> &[(u32, usize)] {
        &self.targets[self.offsets[file] as usize..self.offsets[file + 1] as usize]
    }

    /// The line in `from` that imports `to`, if it does.
    fn import(&self, from: usize, to: usize) -> Option<usize> {
        if from == to {
            return self.itself[from];
        }
        let row = self.of(from);
        let at = row
            .binary_search_by_key(&(to as u32), |&(target, _)| target)
            .ok()?;
        Some(row[at].1)
    }

    /// Who imports each file, as rows of the same shape.
    fn reversed(&self) -> (Vec<u32>, Vec<u32>) {
        let count = self.offsets.len() - 1;
        let mut offsets = vec![0u32; count + 1];
        for &(to, _) in &self.targets {
            offsets[to as usize + 1] += 1;
        }
        for file in 0..count {
            offsets[file + 1] += offsets[file];
        }
        let mut sources = vec![0u32; self.targets.len()];
        let mut cursor = offsets[..count].to_vec();
        for from in 0..count {
            for &(to, _) in self.of(from) {
                sources[cursor[to as usize] as usize] = from as u32;
                cursor[to as usize] += 1;
            }
        }
        (offsets, sources)
    }

    /// Tarjan's strongly connected components with more than one file, or one
    /// file that imports itself, each sorted, in the order of their first file.
    fn components(&self) -> Vec<Vec<usize>> {
        const UNSEEN: usize = usize::MAX;
        let count = self.offsets.len() - 1;
        let (mut order, mut low) = (vec![UNSEEN; count], vec![0usize; count]);
        let mut on_stack = vec![false; count];
        let (mut stack, mut calls, mut components) = (Vec::new(), Vec::new(), Vec::new());
        let mut next = 0;
        for root in 0..count {
            if order[root] != UNSEEN {
                continue;
            }
            calls.push((root, 0usize));
            while let Some(&(file, at)) = calls.last() {
                if at == 0 && order[file] == UNSEEN {
                    (order[file], low[file]) = (next, next);
                    next += 1;
                    stack.push(file);
                    on_stack[file] = true;
                }
                if let Some(&(target, _)) = self.of(file).get(at) {
                    calls.last_mut().expect("a call in progress").1 += 1;
                    let target = target as usize;
                    if order[target] == UNSEEN {
                        calls.push((target, 0));
                    } else if on_stack[target] {
                        low[file] = low[file].min(order[target]);
                    }
                    continue;
                }
                calls.pop();
                if let Some(&(parent, _)) = calls.last() {
                    low[parent] = low[parent].min(low[file]);
                }
                if low[file] == order[file] {
                    let mut component = Vec::new();
                    while let Some(member) = stack.pop() {
                        on_stack[member] = false;
                        component.push(member);
                        if member == file {
                            break;
                        }
                    }
                    if component.len() > 1 || self.itself[file].is_some() {
                        component.sort_unstable();
                        components.push(component);
                    }
                }
            }
        }
        components.sort_unstable_by_key(|component| component[0]);
        components
    }

    /// The shortest cycle through each file of each component, listed once from
    /// its first file: shortest first, then by its files in path order. Keeps
    /// [`CYCLES_PER_COMPONENT`] per component and [`MAX_CYCLES`] in all, and
    /// says how many more it found and whether it stopped searching early.
    fn cycles(&self, components: &[Vec<usize>]) -> (Vec<Vec<usize>>, usize, bool) {
        let count = self.offsets.len() - 1;
        let (into_offsets, sources) = self.reversed();
        let mut component_of = vec![usize::MAX; count];
        for (id, component) in components.iter().enumerate() {
            for &file in component {
                component_of[file] = id;
            }
        }
        // Links from each file back to the start file of the current search.
        let mut hops = vec![u32::MAX; count];
        let (mut reached, mut queue) = (Vec::new(), VecDeque::new());
        let (mut followed, mut stopped) = (0usize, false);
        let (mut kept, mut more) = (Vec::new(), 0usize);
        'components: for (id, component) in components.iter().enumerate() {
            let mut found = BTreeSet::new();
            for &start in component {
                if self.itself[start].is_some() {
                    found.insert((1, vec![start]));
                }
                let next_of = |file: usize| self.of(file).iter().map(|&(to, _)| to as usize);
                hops[start] = 0;
                reached.push(start);
                queue.push_back(start);
                let mut shortest = u32::MAX;
                while let Some(file) = queue.pop_front() {
                    if hops[file] >= shortest {
                        break;
                    }
                    let into =
                        &sources[into_offsets[file] as usize..into_offsets[file + 1] as usize];
                    for &source in into {
                        followed += 1;
                        let source = source as usize;
                        if component_of[source] != id || hops[source] != u32::MAX {
                            continue;
                        }
                        hops[source] = hops[file] + 1;
                        reached.push(source);
                        queue.push_back(source);
                        if self.import(start, source).is_some() {
                            shortest = shortest.min(hops[source]);
                        }
                    }
                }
                if shortest != u32::MAX {
                    // Each step takes the first file one link nearer the start.
                    let mut cycle = vec![start];
                    for want in (1..=shortest).rev() {
                        let last = *cycle.last().expect("the cycle has a start");
                        let step = next_of(last)
                            .find(|&to| component_of[to] == id && hops[to] == want)
                            .expect("a shortest path continues");
                        cycle.push(step);
                    }
                    let first = (0..cycle.len()).min_by_key(|&at| cycle[at]).unwrap_or(0);
                    cycle.rotate_left(first);
                    found.insert((cycle.len(), cycle));
                }
                for file in reached.drain(..) {
                    hops[file] = u32::MAX;
                }
                queue.clear();
                if followed > CYCLE_SEARCH_LINKS {
                    stopped = true;
                    more += found.len().saturating_sub(CYCLES_PER_COMPONENT);
                    kept.extend(found.into_iter().take(CYCLES_PER_COMPONENT));
                    break 'components;
                }
            }
            more += found.len().saturating_sub(CYCLES_PER_COMPONENT);
            kept.extend(found.into_iter().take(CYCLES_PER_COMPONENT));
        }
        kept.sort_unstable();
        more += kept.len().saturating_sub(MAX_CYCLES);
        kept.truncate(MAX_CYCLES);
        (
            kept.into_iter().map(|(_, cycle)| cycle).collect(),
            more,
            stopped,
        )
    }
}

/// The own file of the Rust module `qualified` that has no items, such as one
/// that only re-exports, from the file `declared` that declares it with `mod
/// name;`: `name.rs` or `name/mod.rs` beside a crate root or a `mod.rs`, and in
/// the folder named after any other file.
fn module_file(files: &FileIndex<'_>, qualified: &str, declared: usize) -> Option<usize> {
    let (parent, name) = qualified.rsplit_once("::")?;
    let source = files.files[declared].path.strip_suffix(".rs")?;
    let (folder, stem) = source.rsplit_once('/').unwrap_or(("", source));
    // The parent of a module that a crate root declares is the crate's name alone.
    let base = if parent.contains("::") && stem != "mod" {
        source
    } else {
        folder
    };
    let base = if base.is_empty() {
        String::new()
    } else {
        format!("{base}/")
    };
    [format!("{base}{name}.rs"), format!("{base}{name}/mod.rs")]
        .iter()
        .find_map(|candidate| files.by_path.get(candidate.as_str()).copied())
}

fn is_package_init(path: &str) -> bool {
    path.rsplit_once('/').map_or(path, |(_, name)| name) == "__init__.py"
}

/// The folder of a package's `__init__.py`: empty, or ending in `/`.
fn package_folder(init: &str) -> &str {
    init.strip_suffix("__init__.py").unwrap_or(init)
}

/// Whether `to` is a Python package's `__init__.py` and `from` a Python
/// module inside that package, the `__init__.py` itself included.
fn in_package(files: &FileIndex<'_>, from: usize, to: usize) -> bool {
    let (module, init) = (files.files[from].path, files.files[to].path);
    is_package_init(init) && module.ends_with(".py") && module.starts_with(package_folder(init))
}

/// The names that each package `__init__.py` in `packaged` defines at its top
/// level, as the index records them.
fn package_names<'a>(
    index: &'a Index,
    files: &FileIndex<'_>,
    packaged: &BTreeMap<usize, Vec<(usize, usize)>>,
) -> HashMap<usize, HashSet<&'a str>> {
    let mut names: HashMap<usize, HashSet<&str>> = packaged
        .values()
        .flatten()
        .map(|&(package, _)| (package, HashSet::new()))
        .collect();
    for (id, definition) in index.definitions.iter().enumerate() {
        let file = files.def_file[id];
        if let Some(defined) = names.get_mut(&file)
            && let Some(name) = definition
                .qualified
                .strip_prefix(files.files[file].path)
                .and_then(|path| path.strip_prefix("::"))
                .filter(|path| !path.contains("::"))
        {
            defined.insert(name);
        }
    }
    names
}

/// Where the imports that the Python module `from` makes from the packages it
/// is in lead, given as each package's `__init__.py` and the line, as `from .
/// import x` or `from pkg import x` writes them. A name the package's
/// `__init__.py` defines comes from the package, since Python looks there
/// first; any other name with a submodule `x.py` or `x/__init__.py` beside the
/// `__init__.py` imports that file; and anything else, such as `VERSION` or
/// `*`, comes from the package. An import missing from the module's source
/// keeps its link to the package.
fn package_links(
    workspace: &Workspace,
    files: &FileIndex<'_>,
    defined: &HashMap<usize, HashSet<&str>>,
    parsers: &mut justless_syntax::polyglot::Parsers,
    from: usize,
    imports: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let module = files.files[from].path;
    let facts = workspace
        .source_path(module)
        .ok()
        .and_then(|path| justless_core::text::read_regular_to_string(&path).ok())
        .and_then(|source| parsers.parse(Grammar::Python, &source).ok());
    let mut found = Vec::new();
    for &(package, line) in imports {
        let folder = package_folder(files.files[package].path);
        let statements: Vec<_> = facts
            .iter()
            .flat_map(|facts| &facts.imports)
            .filter(|import| import.line == line && names_package(module, &import.path, folder))
            .collect();
        if statements.is_empty() {
            found.push((package, line));
        }
        for import in statements {
            if import.bindings.is_empty() {
                found.push((package, line));
            }
            for name in import.bindings.values() {
                let submodule = defined
                    .get(&package)
                    .is_none_or(|names| !names.contains(name.as_str()))
                    .then(|| submodule_file(files, folder, name))
                    .flatten();
                found.push((submodule.unwrap_or(package), line));
            }
        }
    }
    found
}

/// The submodule `name` of the package whose `__init__.py` is in `folder`.
fn submodule_file(files: &FileIndex<'_>, folder: &str, name: &str) -> Option<usize> {
    [
        format!("{folder}{name}.py"),
        format!("{folder}{name}/__init__.py"),
    ]
    .iter()
    .find_map(|candidate| files.by_path.get(candidate.as_str()).copied())
}

/// Whether `written`, the module of a `from … import` in the Python file
/// `module`, names the package whose `__init__.py` is in `folder`: `.` from
/// `pkg/a.py` or `pkg/__init__.py`, `..` from `pkg/sub/a.py`, or `pkg`.
fn names_package(module: &str, written: &str, folder: &str) -> bool {
    let folder = Path::new(folder);
    let dots = written.bytes().take_while(|&byte| byte == b'.').count();
    let named = written[dots..].replace('.', "/");
    if dots == 0 {
        return !named.is_empty() && folder.ends_with(&named);
    }
    Path::new(module)
        .parent()
        .and_then(|parent| parent.ancestors().nth(dots - 1))
        .is_some_and(|base| base.join(&named) == folder)
}

/// The report of `map --cycles`: its header, a section of the shortest
/// circular import chains between files, each link with the line that
/// imports, and the JSON summary.
fn build_cycles(
    workspace: &Workspace,
    index: &Index,
) -> (Vec<String>, Vec<Section>, Map<String, Value>) {
    let files = FileIndex::new(index);
    let imports = Imports::new(workspace, index, &files);
    let components = imports.components();
    let (cycles, more, stopped) = imports.cycles(&components);
    let in_cycles: usize = components.iter().map(Vec::len).sum();
    let path = |file: usize| files.files[file].path;
    let mut summary = Map::new();
    summary.insert("scc_count".into(), json!(components.len()));
    summary.insert("affected_files".into(), json!(in_cycles));
    summary.insert("cycles".into(), json!([]));
    summary.insert("capped".into(), json!(stopped));
    if components.is_empty() {
        return (vec!["Import cycles: none".into()], Vec::new(), summary);
    }
    let mut section = Section::new("cycles", "Cycles · shortest first".into(), 0);
    for cycle in &cycles {
        let links: Vec<(usize, usize, usize)> = (0..cycle.len())
            .map(|at| {
                let (from, to) = (cycle[at], cycle[(at + 1) % cycle.len()]);
                (from, to, imports.import(from, to).unwrap_or(0))
            })
            .collect();
        let chain: String = links
            .iter()
            .map(|&(from, _, line)| format!("{}:{line} → ", path(from)))
            .collect();
        section.push(
            format!("  {chain}{}", path(cycle[0])),
            json!({
                "length": cycle.len(),
                "files": cycle.iter().map(|&file| path(file)).collect::<Vec<_>>(),
                "edges": links.iter().map(|&(from, to, line)| json!({
                    "from": path(from), "to": path(to), "line": line,
                })).collect::<Vec<_>>(),
            }),
        );
    }
    section.unlisted = more;
    let header = format!(
        "Import cycles: {}{} across {} ({})",
        plural(cycles.len() + more, "cycle"),
        if stopped { " or more" } else { "" },
        plural(components.len(), "SCC"),
        plural(in_cycles, "file"),
    );
    (vec![header], vec![section], summary)
}

/// `map --cycles`, within `budget`.
fn cycles(workspace: &Workspace, index: &Index, budget: usize, json: bool) -> Result<()> {
    let (header, sections, summary) = build_cycles(workspace, index);
    let footer: Vec<String> = sections
        .iter()
        .map(|_| {
            format!(
                "Next: {} expand FILE LN-N shows the import at FILE:N",
                workspace.invocation().files
            )
        })
        .collect();
    let (shown_bytes, shown) = emit_measured(
        &header,
        &sections,
        &footer,
        &[0][..sections.len()],
        Fill::InOrder,
        budget,
        json.then_some(summary),
    )?;
    let files: BTreeSet<&str> = sections
        .iter()
        .zip(&shown)
        .flat_map(|(section, &count)| &section.values[..count])
        .flat_map(|cycle| cycle["files"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    justless_state::history::record_graph_files(workspace, "map", shown_bytes, files);
    Ok(())
}

// ---------------------------------------------------------------------------
// Conservative unreferenced symbols report: `justless map --unused`

const UNUSED_CAVEAT: &str = "static graph only — verify reflection, dynamic dispatch, macros, or external crate API before deleting.";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum UnusedVisibility {
    Private,
    Internal,
    Exported,
}

impl UnusedVisibility {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Internal => "internal",
            Self::Exported => "exported",
        }
    }

    const fn is_exported(self) -> bool {
        matches!(self, Self::Exported)
    }
}

#[derive(Clone, Debug)]
struct UnusedItem {
    def_id: usize,
    name: String,
    qualified: String,
    kind: String,
    file: String,
    line: usize,
    end_line: usize,
    visibility: UnusedVisibility,
}

impl UnusedItem {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "qualified": self.qualified,
            "kind": self.kind,
            "file": self.file,
            "line": self.line,
            "end_line": self.end_line,
            "visibility": self.visibility.as_str(),
        })
    }
}

struct UnusedReport {
    private: Vec<UnusedItem>,
    exported: Vec<UnusedItem>,
    total_files: usize,
}

impl UnusedReport {
    fn total(&self) -> usize {
        self.private.len() + self.exported.len()
    }
}

/// Only top-level and type-member code definitions qualify as unused-symbol
/// candidates; files, imports, modules, tests, fields, locals, docs, config
/// keys, and SQL schema objects are excluded by construction.
fn is_unused_candidate_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function"
            | "method"
            | "struct"
            | "enum"
            | "union"
            | "trait"
            | "trait alias"
            | "interface"
            | "class"
            | "type"
            | "constant"
            | "static"
            | "macro"
            | "record"
            | "protocol"
            | "actor"
            | "mixin"
    )
}

fn is_type_like_unused_kind(kind: &str) -> bool {
    matches!(
        kind,
        "struct"
            | "enum"
            | "union"
            | "trait"
            | "trait alias"
            | "interface"
            | "class"
            | "type"
            | "record"
            | "protocol"
            | "actor"
            | "mixin"
    )
}

fn is_excluded_unused_file(file: &str, lang: Option<&str>) -> bool {
    let Some(lang) = lang else {
        return true;
    };
    if matches!(
        lang,
        "SQL" | "HCL" | "Protobuf" | "GraphQL" | "Prisma" | "OpenAPI" | "AsyncAPI"
    ) {
        return true;
    }
    let path = Path::new(file);
    if path.parent().is_some_and(|parent| {
        parent.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some(
                    "migrations"
                        | "migration"
                        | "testdata"
                        | "mocks"
                        | "mock"
                        | "__mocks__"
                        | "stubs"
                        | "fakes"
                        | "docs"
                        | "doc"
                        | "site"
                        | "fuzz"
                )
            )
        })
    }) {
        return true;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if matches!(
        file_name,
        "build.rs" | "setup.py" | "conftest.py" | "manage.py" | "gulpfile.js" | "Gruntfile.js"
    ) {
        return true;
    }
    if file_name.contains(".config.")
        && matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("js" | "ts" | "mjs" | "cjs" | "mts" | "cts")
        )
    {
        return true;
    }
    false
}

fn is_route_module_file(file: &str) -> bool {
    Path::new(file).components().any(|part| {
        matches!(
            part.as_os_str().to_str(),
            Some("routes" | "pages" | "api" | "app")
        )
    })
}

fn short_symbol_name(def: &Definition) -> &str {
    let n = name(def);
    n.rsplit("::").next().unwrap_or(n)
}

fn is_entry_point_name(file: &str, lang: &str, kind: &str, short: &str) -> bool {
    if short == "_" {
        return true;
    }
    if matches!(kind, "function" | "method") {
        if matches!(short, "main" | "Main" | "WinMain" | "wWinMain" | "DllMain") {
            return true;
        }
        if lang == "Go" && short == "init" {
            return true;
        }
        if matches!(
            lang,
            "JavaScript" | "TypeScript" | "TSX" | "Svelte" | "Astro" | "Vue"
        ) && is_route_module_file(file)
            && matches!(
                short,
                "GET"
                    | "POST"
                    | "PUT"
                    | "PATCH"
                    | "DELETE"
                    | "HEAD"
                    | "OPTIONS"
                    | "loader"
                    | "action"
                    | "middleware"
                    | "default"
            )
        {
            return true;
        }
    }
    false
}

fn is_polyglot_lifecycle_or_protocol(lang: &str, kind: &str, short: &str) -> bool {
    if lang == "Rust" {
        return false;
    }
    if lang == "Python" && short.len() > 4 && short.starts_with("__") && short.ends_with("__") {
        return true;
    }
    if !matches!(kind, "method" | "function") {
        return false;
    }
    match lang {
        "JavaScript" | "TypeScript" | "TSX" | "Vue" | "Svelte" | "Astro" => matches!(
            short,
            "constructor"
                | "render"
                | "componentDidMount"
                | "componentDidUpdate"
                | "componentWillUnmount"
                | "shouldComponentUpdate"
                | "getDerivedStateFromProps"
                | "getSnapshotBeforeUpdate"
                | "componentDidCatch"
                | "getDerivedStateFromError"
                | "ngOnInit"
                | "ngOnDestroy"
                | "ngOnChanges"
                | "ngDoCheck"
                | "ngAfterContentInit"
                | "ngAfterContentChecked"
                | "ngAfterViewInit"
                | "ngAfterViewChecked"
                | "connectedCallback"
                | "disconnectedCallback"
                | "adoptedCallback"
                | "attributeChangedCallback"
                | "toJSON"
                | "valueOf"
                | "toString"
        ),
        "Go" => matches!(
            short,
            "init"
                | "String"
                | "Error"
                | "Unwrap"
                | "Is"
                | "As"
                | "ServeHTTP"
                | "MarshalJSON"
                | "UnmarshalJSON"
                | "MarshalText"
                | "UnmarshalText"
                | "MarshalBinary"
                | "UnmarshalBinary"
                | "MarshalYAML"
                | "UnmarshalYAML"
                | "Read"
                | "Write"
                | "Close"
                | "Flush"
                | "Seek"
                | "Len"
                | "Less"
                | "Swap"
                | "Scan"
                | "Value"
                | "Format"
                | "GoString"
                | "LogValue"
        ),
        "Java" | "Kotlin" | "Groovy" => matches!(
            short,
            "toString"
                | "equals"
                | "hashCode"
                | "compareTo"
                | "clone"
                | "finalize"
                | "close"
                | "iterator"
                | "run"
                | "call"
                | "apply"
                | "accept"
                | "invoke"
                | "onCreate"
                | "onStart"
                | "onResume"
                | "onPause"
                | "onStop"
                | "onDestroy"
                | "onBind"
        ),
        "C#" => matches!(
            short,
            "ToString"
                | "Equals"
                | "GetHashCode"
                | "CompareTo"
                | "Dispose"
                | "DisposeAsync"
                | "GetEnumerator"
                | "MoveNext"
                | "Reset"
                | "Configure"
                | "ConfigureServices"
        ),
        "Dart" => matches!(
            short,
            "build"
                | "createState"
                | "initState"
                | "dispose"
                | "didUpdateWidget"
                | "didChangeDependencies"
                | "deactivate"
                | "reassemble"
                | "shouldRepaint"
                | "shouldRebuild"
                | "paint"
                | "toString"
                | "hashCode"
        ),
        "Swift" => matches!(
            short,
            "init"
                | "deinit"
                | "hash"
                | "encode"
                | "body"
                | "viewDidLoad"
                | "viewWillAppear"
                | "viewDidAppear"
                | "viewWillDisappear"
                | "viewDidDisappear"
        ),
        "Ruby" => matches!(
            short,
            "initialize"
                | "to_s"
                | "to_i"
                | "to_f"
                | "to_a"
                | "to_h"
                | "to_json"
                | "inspect"
                | "hash"
                | "eql?"
                | "method_missing"
                | "respond_to_missing?"
                | "each"
                | "call"
        ),
        "PHP" => matches!(
            short,
            "__construct"
                | "__destruct"
                | "__call"
                | "__callStatic"
                | "__get"
                | "__set"
                | "__isset"
                | "__unset"
                | "__sleep"
                | "__wakeup"
                | "__serialize"
                | "__unserialize"
                | "__toString"
                | "__invoke"
                | "__clone"
                | "__debugInfo"
        ),
        _ => matches!(
            short,
            "constructor" | "init" | "toString" | "equals" | "hashCode"
        ),
    }
}

/// Fallback list of common Rust trait methods used only when a Rust source file
/// cannot be read from disk to perform structural `impl <Trait> for <Type>` analysis.
fn is_common_rust_trait_method(short: &str) -> bool {
    short.starts_with("visit_")
        || matches!(
            short,
            "fmt"
                | "default"
                | "drop"
                | "from"
                | "try_from"
                | "into"
                | "try_into"
                | "clone"
                | "clone_from"
                | "eq"
                | "ne"
                | "cmp"
                | "partial_cmp"
                | "hash"
                | "deref"
                | "deref_mut"
                | "as_ref"
                | "as_mut"
                | "next"
                | "size_hint"
                | "into_iter"
                | "from_iter"
                | "extend"
                | "poll"
                | "serialize"
                | "deserialize"
                | "index"
                | "index_mut"
                | "add"
                | "sub"
                | "mul"
                | "div"
                | "rem"
                | "bitand"
                | "bitor"
                | "bitxor"
                | "shl"
                | "shr"
                | "not"
                | "neg"
                | "from_str"
                | "borrow"
                | "borrow_mut"
                | "to_owned"
                | "source"
                | "provide"
                | "read"
                | "write"
                | "flush"
                | "seek"
                | "wake"
                | "wake_by_ref"
        )
}

fn line_in_ranges(line: usize, ranges: &[(usize, usize)]) -> bool {
    ranges
        .iter()
        .any(|&(start, end)| line >= start && line <= end)
}

/// Evaluates whether a Rust attribute body like `cfg(test)` or `cfg(all(unix, test))`
/// gates an item exclusively on `cfg(test)` (ignoring `not(test)` and string literals).
fn attr_is_cfg_test(attr_body: &str) -> bool {
    let trimmed = attr_body.trim();
    let Some(rest) = trimmed.strip_prefix("cfg") else {
        return false;
    };
    let rest = rest.trim_start();
    let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return false;
    };
    cfg_expr_has_test(inner)
}

fn cfg_expr_has_test(expr: &str) -> bool {
    let s = expr.trim();
    if s == "test" {
        return true;
    }
    if let Some(rest) = s.strip_prefix("not")
        && rest.trim_start().starts_with('(')
    {
        return false;
    }
    let inner = if let Some(rest) = s.strip_prefix("all") {
        rest.trim_start()
            .strip_prefix('(')
            .and_then(|t| t.strip_suffix(')'))
    } else if let Some(rest) = s.strip_prefix("any") {
        rest.trim_start()
            .strip_prefix('(')
            .and_then(|t| t.strip_suffix(')'))
    } else {
        None
    };
    let Some(inner) = inner else {
        return false;
    };
    let bytes = inner.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => in_str = true,
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    if cfg_expr_has_test(&inner[start..i]) {
                        return true;
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    cfg_expr_has_test(&inner[start..])
}

fn extract_serde_quoted_names(attr_body: &str, out: &mut HashSet<String>) {
    let trimmed = attr_body.trim();
    if !trimmed.starts_with("serde(") && !trimmed.starts_with("serde::") {
        return;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let k_start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let key = &trimmed[k_start..i];
            if matches!(
                key,
                "default"
                    | "serialize_with"
                    | "deserialize_with"
                    | "with"
                    | "skip_serializing_if"
                    | "from"
                    | "try_from"
                    | "into"
            ) {
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'=' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'"' {
                        j += 1;
                        let v_start = j;
                        while j < bytes.len() && bytes[j] != b'"' {
                            if bytes[j] == b'\\' && j + 1 < bytes.len() {
                                j += 2;
                            } else {
                                j += 1;
                            }
                        }
                        if j < bytes.len() {
                            let val = &trimmed[v_start..j];
                            if let Some(last) = val.rsplit("::").next()
                                && !last.is_empty()
                            {
                                out.insert(last.to_owned());
                            }
                            i = j + 1;
                            continue;
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
}

struct RustFileFacts {
    trait_impl_ranges: Vec<(usize, usize)>,
    cfg_test_ranges: Vec<(usize, usize)>,
    serde_quoted_names: HashSet<String>,
    macro_call_lines: HashMap<String, Vec<usize>>,
    /// Code identifier occurrences outside comments/strings/declarations:
    /// `(line, preceded_by_coloncolon, followed_by_single_colon)`.
    ident_uses: HashMap<String, Vec<(usize, bool, bool)>>,
    /// `.ident` member/method accesses in code: `line`.
    dot_uses: HashMap<String, Vec<usize>>,
    /// `{ident}` or `{ident:...}` format-string interpolations: `line`.
    format_uses: HashMap<String, Vec<usize>>,
}

/// Extracts `{ident}` / `{ident:...}` format-string argument names from a Rust
/// string literal body (ignoring escaped `{{` and positional `{0}`).
fn extract_rust_format_idents(
    text: &str,
    start: usize,
    end: usize,
    start_line: usize,
    out: &mut HashMap<String, Vec<usize>>,
) {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut line = start_line;
    while i < end {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
        } else if b == b'{' {
            if i + 1 < end && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            let id_start = i + 1;
            if id_start < end && (bytes[id_start].is_ascii_alphabetic() || bytes[id_start] == b'_')
            {
                let mut j = id_start + 1;
                while j < end && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j < end && (bytes[j] == b'}' || bytes[j] == b':') {
                    out.entry(text[id_start..j].to_owned())
                        .or_default()
                        .push(line);
                }
                i = j;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
}

/// Single-pass lexer over a Rust source file that extracts:
/// - exact line spans of `impl ... Trait ... for ... { ... }` blocks,
/// - exact line spans of `#[cfg(test)]` (and `#![cfg(test)]`) blocks,
/// - identifiers referenced via `#[serde(... = "...")]` string attributes,
/// - lines where `<ident>!` macro invocations appear (excluding `macro_rules!`),
/// - code identifier, `.method`, `::path`, and `{CONST}` format uses.
fn scan_rust_file(text: &str) -> RustFileFacts {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PrevTok {
        Other,
        Dot,
        ColonColon,
        DeclKw,
    }
    struct BraceFrame {
        start_line: usize,
        is_trait_impl: bool,
        is_cfg_test: bool,
    }
    struct ImplHeader {
        start_line: usize,
        saw_where: bool,
        is_trait: bool,
        angle: usize,
        paren: usize,
        bracket: usize,
        cfg_test: bool,
        /// `(ident, line, preceded_by_coloncolon, after_for, in_nested_or_where)`
        idents: Vec<(String, usize, bool, bool, bool)>,
    }

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut facts = RustFileFacts {
        trait_impl_ranges: Vec::new(),
        cfg_test_ranges: Vec::new(),
        serde_quoted_names: HashSet::new(),
        macro_call_lines: HashMap::new(),
        ident_uses: HashMap::new(),
        dot_uses: HashMap::new(),
        format_uses: HashMap::new(),
    };
    let mut line = 1usize;
    let mut i = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_stack = Vec::<BraceFrame>::new();
    let mut at_item_start = true;
    let mut pending_cfg_test: Option<usize> = None;
    let mut item_cfg_test: Option<usize> = None;
    let mut impl_header: Option<ImplHeader> = None;
    let mut skip_next_macro_name = false;
    let mut prev = PrevTok::Other;

    let is_ident_start = |b: u8| b.is_ascii_alphabetic() || b == b'_';
    let is_ident_cont = |b: u8| b.is_ascii_alphanumeric() || b == b'_';

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `//...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`
        if let Some((after_open, hashes)) = match_rust_raw_string_start(bytes, i) {
            let is_text_str = bytes[i] == b'r';
            let str_start = after_open;
            let str_start_line = line;
            i = after_open;
            let mut str_end = len;
            while i < len {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'"' {
                    let close_quote = i;
                    i += 1;
                    let mut matched = 0usize;
                    while matched < hashes && i + matched < len && bytes[i + matched] == b'#' {
                        matched += 1;
                    }
                    if matched == hashes {
                        str_end = close_quote;
                        i += hashes;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if is_text_str {
                extract_rust_format_idents(
                    text,
                    str_start,
                    str_end,
                    str_start_line,
                    &mut facts.format_uses,
                );
            }
            prev = PrevTok::Other;
            continue;
        }
        // Normal / byte / C string literal: `"..."`, `b"..."`, `c"..."`
        if b == b'"' || ((b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"') {
            let is_text_str = b == b'"';
            let str_start_line = line;
            i += if b == b'"' { 1 } else { 2 };
            let str_start = i;
            let mut str_end = len;
            while i < len {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'\\' && i + 1 < len {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                } else if bytes[i] == b'"' {
                    str_end = i;
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            if is_text_str {
                extract_rust_format_idents(
                    text,
                    str_start,
                    str_end,
                    str_start_line,
                    &mut facts.format_uses,
                );
            }
            prev = PrevTok::Other;
            continue;
        }
        // Char / byte char literal vs lifetime `'a`
        if b == b'\'' || (b == b'b' && i + 1 < len && bytes[i + 1] == b'\'') {
            let quote_pos = if b == b'\'' { i } else { i + 1 };
            if let Some(after_char) = match_rust_char_literal_end(text, quote_pos) {
                for &ch in &bytes[quote_pos..after_char] {
                    if ch == b'\n' {
                        line += 1;
                    }
                }
                i = after_char;
                prev = PrevTok::Other;
                continue;
            }
            i = quote_pos + 1;
            while i < len && is_ident_cont(bytes[i]) {
                i += 1;
            }
            prev = PrevTok::Other;
            continue;
        }
        // Attributes: `#[...]` and `#![...]`
        if b == b'#'
            && (bytes.get(i + 1) == Some(&b'[')
                || (bytes.get(i + 1) == Some(&b'!') && bytes.get(i + 2) == Some(&b'[')))
        {
            let inner_attr = bytes.get(i + 1) == Some(&b'!');
            let attr_start_line = line;
            let open_pos = if inner_attr { i + 2 } else { i + 1 };
            i = open_pos + 1;
            let body_start = i;
            let mut attr_depth = 1usize;
            while i < len && attr_depth > 0 {
                let c = bytes[i];
                if c == b'\n' {
                    line += 1;
                    i += 1;
                } else if c == b'"' {
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\n' {
                            line += 1;
                            i += 1;
                        } else if bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else if bytes[i] == b'"' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                } else if c == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                    i += 2;
                    while i < len && bytes[i] != b'\n' {
                        i += 1;
                    }
                } else if c == b'[' {
                    attr_depth += 1;
                    i += 1;
                } else if c == b']' {
                    attr_depth -= 1;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            let body_end = i.saturating_sub(1).max(body_start);
            let attr_body = &text[body_start..body_end];
            extract_serde_quoted_names(attr_body, &mut facts.serde_quoted_names);
            if attr_is_cfg_test(attr_body) {
                if inner_attr && brace_stack.is_empty() {
                    facts.cfg_test_ranges.push((1, usize::MAX));
                } else if !inner_attr && pending_cfg_test.is_none() {
                    pending_cfg_test = Some(attr_start_line);
                }
            }
            prev = PrevTok::Other;
            continue;
        }

        // Two-char arrows `->` and `=>` so `>` never decrements `impl` angle depth.
        if (b == b'-' || b == b'=') && bytes.get(i + 1) == Some(&b'>') {
            prev = PrevTok::Other;
            i += 2;
            continue;
        }
        // Path separator `::`
        if b == b':' && bytes.get(i + 1) == Some(&b':') {
            prev = PrevTok::ColonColon;
            i += 2;
            continue;
        }

        // Active `impl` header tracking.
        if let Some(ref mut hdr) = impl_header {
            match b {
                b'<' => {
                    hdr.angle += 1;
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
                b'>' => {
                    hdr.angle = hdr.angle.saturating_sub(1);
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
                b'(' => {
                    hdr.paren += 1;
                    paren_depth += 1;
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
                b')' => {
                    hdr.paren = hdr.paren.saturating_sub(1);
                    paren_depth = paren_depth.saturating_sub(1);
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
                b'[' => {
                    hdr.bracket += 1;
                    bracket_depth += 1;
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
                b']' => {
                    hdr.bracket = hdr.bracket.saturating_sub(1);
                    bracket_depth = bracket_depth.saturating_sub(1);
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
                b'{' if hdr.angle == 0 && hdr.paren == 0 && hdr.bracket == 0 => {
                    let finished = impl_header.take().unwrap();
                    // Flush non-self-type identifiers from the `impl` header
                    // (trait names, generic bounds, type arguments, `where` clauses).
                    for (id_name, id_line, cc, after_for, nested_or_where) in finished.idents {
                        let is_self_ty = if finished.is_trait {
                            after_for && !nested_or_where
                        } else {
                            !nested_or_where
                        };
                        if !is_self_ty {
                            facts
                                .ident_uses
                                .entry(id_name)
                                .or_default()
                                .push((id_line, cc, false));
                        }
                    }
                    let frame = BraceFrame {
                        start_line: finished.start_line,
                        is_trait_impl: finished.is_trait,
                        is_cfg_test: finished.cfg_test,
                    };
                    brace_stack.push(frame);
                    pending_cfg_test = None;
                    item_cfg_test = None;
                    at_item_start = true;
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
                b';' if hdr.angle == 0 && hdr.paren == 0 && hdr.bracket == 0 => {
                    impl_header = None;
                    pending_cfg_test = None;
                    item_cfg_test = None;
                    at_item_start = true;
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
                _ if is_ident_start(b) => {
                    let start = i;
                    let ident_line = line;
                    i += 1;
                    while i < len && is_ident_cont(bytes[i]) {
                        i += 1;
                    }
                    let ident = &text[start..i];
                    let nested = hdr.angle > 0 || hdr.paren > 0 || hdr.bracket > 0;
                    if !nested {
                        if ident == "where" {
                            hdr.saw_where = true;
                            prev = PrevTok::Other;
                            continue;
                        } else if ident == "for" && !hdr.saw_where {
                            let mut j = i;
                            while j < len && bytes[j].is_ascii_whitespace() {
                                j += 1;
                            }
                            if bytes.get(j) != Some(&b'<') {
                                hdr.is_trait = true;
                                prev = PrevTok::Other;
                                continue;
                            }
                        }
                    }
                    if !matches!(ident, "dyn" | "const" | "mut" | "unsafe" | "for") {
                        hdr.idents.push((
                            ident.to_owned(),
                            ident_line,
                            prev == PrevTok::ColonColon,
                            hdr.is_trait,
                            nested || hdr.saw_where,
                        ));
                    }
                    prev = PrevTok::Other;
                    continue;
                }
                _ => {
                    prev = PrevTok::Other;
                    i += 1;
                    continue;
                }
            }
        }

        // Standard delimiters & tokens outside `impl` headers.
        match b {
            b'.' => {
                if bytes.get(i + 1) == Some(&b'.') {
                    prev = PrevTok::Other;
                    i += 2;
                } else {
                    prev = PrevTok::Dot;
                    i += 1;
                }
            }
            b'(' => {
                paren_depth += 1;
                prev = PrevTok::Other;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                prev = PrevTok::Other;
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                prev = PrevTok::Other;
                i += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                prev = PrevTok::Other;
                i += 1;
            }
            b'{' => {
                let cfg_line = item_cfg_test.take().or_else(|| {
                    (paren_depth == 0 && bracket_depth == 0)
                        .then(|| pending_cfg_test.take())
                        .flatten()
                });
                brace_stack.push(BraceFrame {
                    start_line: cfg_line.unwrap_or(line),
                    is_trait_impl: false,
                    is_cfg_test: cfg_line.is_some(),
                });
                pending_cfg_test = None;
                at_item_start = true;
                prev = PrevTok::Other;
                i += 1;
            }
            b'}' => {
                if let Some(frame) = brace_stack.pop() {
                    if frame.is_trait_impl {
                        facts.trait_impl_ranges.push((frame.start_line, line));
                    }
                    if frame.is_cfg_test {
                        facts.cfg_test_ranges.push((frame.start_line, line));
                    }
                }
                pending_cfg_test = None;
                item_cfg_test = None;
                at_item_start = true;
                prev = PrevTok::Other;
                i += 1;
            }
            b';' => {
                if paren_depth == 0 && bracket_depth == 0 {
                    pending_cfg_test = None;
                    item_cfg_test = None;
                    at_item_start = true;
                }
                prev = PrevTok::Other;
                i += 1;
            }
            _ if is_ident_start(b) => {
                let start = i;
                let ident_line = line;
                i += 1;
                while i < len && is_ident_cont(bytes[i]) {
                    i += 1;
                }
                let ident = &text[start..i];
                let ident = if ident == "r" && bytes.get(i) == Some(&b'#') {
                    let after_hash = i + 1;
                    if after_hash < len && is_ident_start(bytes[after_hash]) {
                        i = after_hash + 1;
                        while i < len && is_ident_cont(bytes[i]) {
                            i += 1;
                        }
                        &text[after_hash..i]
                    } else {
                        ident
                    }
                } else {
                    ident
                };

                if skip_next_macro_name {
                    skip_next_macro_name = false;
                    at_item_start = false;
                    prev = PrevTok::Other;
                    continue;
                }

                // Check for macro invocation `<ident>!` (not `!=`).
                let mut look = i;
                while look < len && (bytes[look] == b' ' || bytes[look] == b'\t') {
                    look += 1;
                }
                if bytes.get(look) == Some(&b'!') && bytes.get(look + 1) != Some(&b'=') {
                    if ident == "macro_rules" {
                        skip_next_macro_name = true;
                        at_item_start = false;
                        prev = PrevTok::Other;
                        i = look + 1;
                        continue;
                    }
                    facts
                        .macro_call_lines
                        .entry(ident.to_owned())
                        .or_default()
                        .push(ident_line);
                }

                let followed_by_single_colon =
                    bytes.get(look) == Some(&b':') && bytes.get(look + 1) != Some(&b':');
                let is_decl_kw = matches!(
                    ident,
                    "fn" | "mod" | "struct" | "enum" | "union" | "trait" | "type" | "static"
                ) || (ident == "const" && prev != PrevTok::Dot);

                match prev {
                    PrevTok::Dot => {
                        facts
                            .dot_uses
                            .entry(ident.to_owned())
                            .or_default()
                            .push(ident_line);
                    }
                    PrevTok::DeclKw => {}
                    PrevTok::Other | PrevTok::ColonColon => {
                        if !is_decl_kw
                            && !matches!(
                                ident,
                                "pub"
                                    | "unsafe"
                                    | "async"
                                    | "extern"
                                    | "impl"
                                    | "let"
                                    | "mut"
                                    | "ref"
                                    | "if"
                                    | "else"
                                    | "match"
                                    | "for"
                                    | "in"
                                    | "while"
                                    | "loop"
                                    | "return"
                                    | "break"
                                    | "continue"
                                    | "use"
                                    | "as"
                                    | "where"
                                    | "move"
                                    | "dyn"
                                    | "true"
                                    | "false"
                                    | "self"
                                    | "Self"
                                    | "super"
                                    | "crate"
                            )
                        {
                            facts.ident_uses.entry(ident.to_owned()).or_default().push((
                                ident_line,
                                prev == PrevTok::ColonColon,
                                followed_by_single_colon,
                            ));
                        }
                    }
                }

                if at_item_start && paren_depth == 0 && bracket_depth == 0 {
                    match ident {
                        "pub" => {
                            if let Some(l) = pending_cfg_test.take() {
                                item_cfg_test.get_or_insert(l);
                            }
                            let mut j = i;
                            while j < len && bytes[j].is_ascii_whitespace() {
                                if bytes[j] == b'\n' {
                                    line += 1;
                                }
                                j += 1;
                            }
                            if bytes.get(j) == Some(&b'(') {
                                i = j + 1;
                                let mut d = 1usize;
                                while i < len && d > 0 {
                                    if bytes[i] == b'\n' {
                                        line += 1;
                                    } else if bytes[i] == b'(' {
                                        d += 1;
                                    } else if bytes[i] == b')' {
                                        d -= 1;
                                    }
                                    i += 1;
                                }
                            }
                            prev = PrevTok::Other;
                        }
                        "unsafe" | "async" | "extern" | "default" => {
                            if let Some(l) = pending_cfg_test.take() {
                                item_cfg_test.get_or_insert(l);
                            }
                            prev = PrevTok::Other;
                        }
                        "const" => {
                            if let Some(l) = pending_cfg_test.take() {
                                item_cfg_test.get_or_insert(l);
                            }
                            prev = PrevTok::DeclKw;
                        }
                        "impl" => {
                            let cfg_l = item_cfg_test.take().or_else(|| pending_cfg_test.take());
                            impl_header = Some(ImplHeader {
                                start_line: cfg_l.unwrap_or(ident_line),
                                saw_where: false,
                                is_trait: false,
                                angle: 0,
                                paren: 0,
                                bracket: 0,
                                cfg_test: cfg_l.is_some(),
                                idents: Vec::new(),
                            });
                            at_item_start = false;
                            prev = PrevTok::Other;
                        }
                        "fn" | "mod" | "struct" | "enum" | "union" | "trait" | "type"
                        | "static" => {
                            if let Some(l) = pending_cfg_test.take() {
                                item_cfg_test.get_or_insert(l);
                            }
                            at_item_start = false;
                            prev = PrevTok::DeclKw;
                        }
                        _ => {
                            pending_cfg_test = None;
                            item_cfg_test = None;
                            at_item_start = false;
                            prev = PrevTok::Other;
                        }
                    }
                } else if is_decl_kw {
                    prev = PrevTok::DeclKw;
                } else {
                    prev = PrevTok::Other;
                }
            }
            _ => {
                prev = PrevTok::Other;
                i += 1;
            }
        }
    }

    facts
}

fn match_rust_raw_string_start(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let len = bytes.len();
    let r_pos = if bytes[i] == b'r' {
        i
    } else if matches!(bytes[i], b'b' | b'c') && bytes.get(i + 1) == Some(&b'r') {
        i + 1
    } else {
        return None;
    };
    let mut j = r_pos + 1;
    let mut hashes = 0usize;
    while j < len && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) == Some(&b'"') {
        Some((j + 1, hashes))
    } else {
        None
    }
}

fn match_rust_char_literal_end(text: &str, quote_pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let next = quote_pos + 1;
    if next >= len {
        return None;
    }
    if bytes[next] == b'\\' {
        let mut j = next + 1;
        if j >= len {
            return None;
        }
        match bytes[j] {
            b'x' => j = (j + 3).min(len),
            b'u' if bytes.get(j + 1) == Some(&b'{') => {
                j += 2;
                while j < len && bytes[j] != b'}' {
                    j += 1;
                }
                if j < len {
                    j += 1;
                }
            }
            _ => j += 1,
        }
        return (bytes.get(j) == Some(&b'\'')).then_some(j + 1);
    }
    let ch = text[next..].chars().next()?;
    if ch == '\n' || ch == '\r' || ch == '\'' {
        return None;
    }
    let after = next + ch.len_utf8();
    (bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

struct RustHeaderInfo {
    excluded: bool,
    visibility: UnusedVisibility,
}

/// Inspects a Rust definition's attribute + declaration header lines
/// (`def.location.start..=def.declaration`) to detect test/FFI/proc-macro
/// attributes, `extern "C"` ABI exports, and exact visibility (`private`,
/// `internal` for `pub(crate)`/`pub(super)`/`pub(in ...)`, or `exported`).
fn inspect_rust_item_header(source: &CachedSource, def: &Definition) -> RustHeaderInfo {
    let start = def.location.start.max(1);
    let end = def.declaration.max(start).min(source.line_count().max(1));
    let mut header = String::new();
    for line_no in start..=end {
        if let Some(text) = source.line(line_no) {
            header.push_str(text);
            header.push('\n');
        }
    }

    let mut excluded = false;
    let mut has_macro_export = false;
    let bytes = header.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let decl_offset;

    loop {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut d = 1usize;
            while i < len && d > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    d += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    d -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'#' && bytes[i + 1] == b'[' {
            i += 2;
            let body_start = i;
            let mut d = 1usize;
            while i < len && d > 0 {
                if bytes[i] == b'"' {
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else if bytes[i] == b'"' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                } else if bytes[i] == b'[' {
                    d += 1;
                    i += 1;
                } else if bytes[i] == b']' {
                    d -= 1;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            let body_end = i.saturating_sub(1).max(body_start);
            let attr = header[body_start..body_end].trim();
            if attr == "macro_export" {
                has_macro_export = true;
            }
            if rust_attr_excludes_unused(attr) {
                excluded = true;
            }
            continue;
        }
        decl_offset = i;
        break;
    }

    let decl = header[decl_offset..].trim_start();
    if has_non_rust_extern_abi(decl) {
        excluded = true;
    }

    let visibility = if def.kind == "macro" {
        if has_macro_export {
            UnusedVisibility::Exported
        } else {
            UnusedVisibility::Private
        }
    } else if let Some(rest) = decl.strip_prefix("pub") {
        let trimmed = rest.trim_start();
        if trimmed.starts_with('(') {
            UnusedVisibility::Internal
        } else if rest.chars().next().is_some_and(char::is_whitespace) {
            UnusedVisibility::Exported
        } else {
            UnusedVisibility::Private
        }
    } else {
        UnusedVisibility::Private
    };

    RustHeaderInfo {
        excluded,
        visibility,
    }
}

fn rust_attr_excludes_unused(attr: &str) -> bool {
    if attr_is_cfg_test(attr) {
        return true;
    }
    let normalized = attr
        .strip_prefix("unsafe")
        .map(str::trim_start)
        .and_then(|s| s.strip_prefix('('))
        .and_then(|s| s.strip_suffix(')'))
        .map(str::trim)
        .unwrap_or(attr);
    let head = normalized
        .split(|c: char| c == '(' || c == '=' || c.is_whitespace())
        .next()
        .unwrap_or("");
    let last = head.rsplit("::").next().unwrap_or(head);
    matches!(
        last,
        "test"
            | "bench"
            | "rstest"
            | "proptest"
            | "quickcheck"
            | "no_mangle"
            | "export_name"
            | "link_section"
            | "used"
            | "proc_macro"
            | "proc_macro_derive"
            | "proc_macro_attribute"
            | "wasm_bindgen"
            | "pyfunction"
            | "pymethods"
            | "pyclass"
            | "pymodule"
            | "napi"
            | "ctor"
            | "dtor"
    ) || head == "tauri::command"
        || head.ends_with("::command")
}

fn has_non_rust_extern_abi(decl: &str) -> bool {
    let mut rest = decl;
    while let Some(pos) = rest.find("extern") {
        let before_ok = pos == 0
            || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric()
                && rest.as_bytes()[pos - 1] != b'_';
        let after = &rest[pos + "extern".len()..];
        let after_ok = after
            .as_bytes()
            .first()
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');
        if before_ok && after_ok {
            let abi = after.trim_start();
            if let Some(quoted) = abi.strip_prefix('"')
                && let Some(end) = quoted.find('"')
            {
                let name = &quoted[..end];
                if name != "Rust" {
                    return true;
                }
            }
        }
        rest = after;
    }
    false
}

/// Inspects a non-Rust declaration line (and up to 3 preceding decorator/annotation
/// lines) to detect framework hooks / overrides and classify visibility.
fn inspect_polyglot_header(
    source: &CachedSource,
    def: &Definition,
    lang: &str,
    short: &str,
) -> (bool, UnusedVisibility) {
    let start = def.location.start.max(1);
    let decl_line = source
        .line(start)
        .or_else(|| source.line(def.declaration))
        .unwrap_or("")
        .trim_start();
    let mut excluded = false;
    let look_from = start.saturating_sub(3).max(1);
    for line_no in look_from..=start {
        let Some(raw) = source.line(line_no) else {
            continue;
        };
        let trimmed = raw.trim();
        if line_no < start
            && !trimmed.starts_with('@')
            && !trimmed.starts_with('[')
            && !trimmed.is_empty()
        {
            continue;
        }
        if trimmed.starts_with("@Override")
            || trimmed.starts_with("@override")
            || trimmed.starts_with("@abstractmethod")
            || trimmed.starts_with("@abc.abstractmethod")
            || trimmed.starts_with("@overload")
            || trimmed.starts_with("@typing.overload")
            || trimmed.starts_with("@pytest.fixture")
            || trimmed.starts_with("@fixture")
            || trimmed.starts_with("@Test")
            || trimmed.starts_with("@Bean")
            || trimmed.starts_with("@EventListener")
            || trimmed.starts_with("@Scheduled")
            || trimmed.starts_with("@PostConstruct")
            || trimmed.starts_with("@PreDestroy")
            || trimmed.starts_with("[Fact")
            || trimmed.starts_with("[Theory")
            || trimmed.starts_with("[Test")
        {
            excluded = true;
            break;
        }
    }
    if decl_line.starts_with("override ")
        || decl_line.contains(" override ")
        || decl_line.starts_with("public override ")
        || decl_line.starts_with("protected override ")
        || decl_line.starts_with("internal override ")
    {
        excluded = true;
    }

    let visibility = classify_polyglot_visibility(lang, def, decl_line, short);
    (excluded, visibility)
}

fn classify_polyglot_visibility(
    lang: &str,
    def: &Definition,
    decl_line: &str,
    short: &str,
) -> UnusedVisibility {
    match lang {
        "JavaScript" | "TypeScript" | "TSX" | "Vue" | "Svelte" | "Astro" => {
            if decl_line.starts_with("export ") || decl_line.starts_with("export\t") {
                UnusedVisibility::Exported
            } else if decl_line.starts_with("private ")
                || decl_line.starts_with("protected ")
                || short.starts_with('#')
                || short.starts_with('_')
            {
                UnusedVisibility::Private
            } else if def.kind == "method" && decl_line.starts_with("public ") {
                UnusedVisibility::Exported
            } else {
                UnusedVisibility::Private
            }
        }
        "Python" => {
            if short.starts_with('_') {
                UnusedVisibility::Private
            } else {
                UnusedVisibility::Exported
            }
        }
        "Go" => {
            if short.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                UnusedVisibility::Exported
            } else {
                UnusedVisibility::Private
            }
        }
        "Java" | "C#" => {
            if decl_line.starts_with("public ") || decl_line.contains(" public ") {
                UnusedVisibility::Exported
            } else if decl_line.starts_with("internal ") || decl_line.contains(" internal ") {
                UnusedVisibility::Internal
            } else {
                UnusedVisibility::Private
            }
        }
        "Kotlin" => {
            if decl_line.starts_with("private ") || decl_line.starts_with("protected ") {
                UnusedVisibility::Private
            } else if decl_line.starts_with("internal ") {
                UnusedVisibility::Internal
            } else {
                UnusedVisibility::Exported
            }
        }
        "Swift" => {
            if decl_line.starts_with("public ") || decl_line.starts_with("open ") {
                UnusedVisibility::Exported
            } else if decl_line.starts_with("private ") || decl_line.starts_with("fileprivate ") {
                UnusedVisibility::Private
            } else {
                UnusedVisibility::Internal
            }
        }
        "Dart" => {
            if short.starts_with('_') {
                UnusedVisibility::Private
            } else {
                UnusedVisibility::Exported
            }
        }
        "C" | "C++" => {
            if decl_line.starts_with("static ") || decl_line.contains(" static ") {
                UnusedVisibility::Private
            } else {
                UnusedVisibility::Exported
            }
        }
        "Zig" => {
            if decl_line.starts_with("pub ") {
                UnusedVisibility::Exported
            } else {
                UnusedVisibility::Private
            }
        }
        "Elixir" => {
            if decl_line.starts_with("defp ") || decl_line.starts_with("defmacrop ") {
                UnusedVisibility::Private
            } else {
                UnusedVisibility::Exported
            }
        }
        "Lua" => {
            if decl_line.starts_with("local ") {
                UnusedVisibility::Private
            } else {
                UnusedVisibility::Exported
            }
        }
        "PHP" => {
            if decl_line.starts_with("private ") || decl_line.starts_with("protected ") {
                UnusedVisibility::Private
            } else {
                UnusedVisibility::Exported
            }
        }
        _ => {
            if short.starts_with('_') || decl_line.starts_with("private ") {
                UnusedVisibility::Private
            } else {
                UnusedVisibility::Exported
            }
        }
    }
}

fn is_same_or_member(qualified: &str, owner: &str) -> bool {
    qualified == owner
        || qualified
            .strip_prefix(owner)
            .is_some_and(|rest| rest.starts_with("::"))
}

fn rust_facts_reference(
    facts: &RustFileFacts,
    short: &str,
    kind: &str,
    own_span: Option<(usize, usize)>,
) -> bool {
    let outside = |l: usize| own_span.is_none_or(|(s, e)| l < s || l > e);
    if kind == "macro" {
        return facts
            .macro_call_lines
            .get(short)
            .is_some_and(|ls| ls.iter().any(|&l| outside(l)));
    }
    if facts.serde_quoted_names.contains(short) {
        return true;
    }
    if kind == "method" {
        if facts
            .dot_uses
            .get(short)
            .is_some_and(|ls| ls.iter().any(|&l| outside(l)))
        {
            return true;
        }
        return facts
            .ident_uses
            .get(short)
            .is_some_and(|ls| ls.iter().any(|&(l, cc, _)| cc && outside(l)));
    }
    let allow_colon_label = is_type_like_unused_kind(kind) || matches!(kind, "constant" | "static");
    if facts.ident_uses.get(short).is_some_and(|ls| {
        ls.iter()
            .any(|&(l, _, followed_colon)| outside(l) && (allow_colon_label || !followed_colon))
    }) {
        return true;
    }
    if matches!(kind, "constant" | "static")
        && facts
            .format_uses
            .get(short)
            .is_some_and(|ls| ls.iter().any(|&l| outside(l)))
    {
        return true;
    }
    false
}

/// Returns the crate root directory prefix (`""` or `"crates/foo/"`) containing
/// `file`, determined by finding the deepest indexed `Cargo.toml` ancestor.
fn rust_crate_prefix<'a>(file: &str, cargo_dirs: &[&'a str]) -> &'a str {
    cargo_dirs
        .iter()
        .copied()
        .filter(|dir| dir.is_empty() || file.starts_with(dir))
        .max_by_key(|dir| dir.len())
        .unwrap_or("")
}

/// Whether `other_rs` can legally access a private item defined in `def_file`
/// via `super::` / `crate::` (i.e. `other_rs` is a child submodule file of `def_file`).
fn is_rust_child_submodule(def_file: &str, other_rs: &str) -> bool {
    let Some(stem) = def_file.strip_suffix(".rs") else {
        return false;
    };
    let (dir, name) = stem.rsplit_once('/').unwrap_or(("", stem));
    if matches!(name, "lib" | "main" | "mod") {
        if dir.is_empty() {
            true
        } else {
            other_rs
                .strip_prefix(dir)
                .is_some_and(|rest| rest.starts_with('/'))
        }
    } else {
        other_rs
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Scans a non-Rust source file (skipping comments and string literals) to check
/// whether `short` is lexically referenced as a code identifier outside `own_span`.
fn polyglot_source_references(
    text: &str,
    lang: &str,
    short: &str,
    kind: &str,
    own_span: Option<(usize, usize)>,
) -> bool {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let short_bytes = short.as_bytes();
    if short_bytes.is_empty() {
        return false;
    }
    let hash_comments = matches!(
        lang,
        "Python" | "Ruby" | "Bash" | "Elixir" | "PowerShell" | "Julia" | "PHP"
    );
    let dash_comments = lang == "Lua";
    let slash_comments = !matches!(
        lang,
        "Python" | "Ruby" | "Bash" | "Elixir" | "Lua" | "Julia"
    );
    let is_method = kind == "method";
    let allow_colon_label = is_type_like_unused_kind(kind);

    let mut line = 1usize;
    let mut i = 0usize;
    let mut prev_member_op = false;

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if hash_comments && b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if dash_comments && b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if slash_comments && b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if slash_comments && b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < len {
                if bytes[i] == b'\n' {
                    line += 1;
                    i += 1;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    i += 2;
                    break;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            // Python triple-quoted strings `"""..."""` / `'''...'''`
            if lang == "Python"
                && (quote == b'"' || quote == b'\'')
                && bytes.get(i + 1) == Some(&quote)
                && bytes.get(i + 2) == Some(&quote)
            {
                i += 3;
                while i < len {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == quote
                        && bytes.get(i + 1) == Some(&quote)
                        && bytes.get(i + 2) == Some(&quote)
                    {
                        i += 3;
                        break;
                    } else {
                        i += 1;
                    }
                }
            } else {
                i += 1;
                while i < len {
                    if bytes[i] == b'\n' {
                        line += 1;
                        i += 1;
                    } else if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else if bytes[i] == quote {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            prev_member_op = false;
            continue;
        }
        if b == b'.' && bytes.get(i + 1) != Some(&b'.') {
            prev_member_op = true;
            i += 1;
            continue;
        }
        if (b == b':' && bytes.get(i + 1) == Some(&b':'))
            || (b == b'-' && bytes.get(i + 1) == Some(&b'>'))
        {
            prev_member_op = true;
            i += 2;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' || b == b'$' {
            let start = i;
            let ident_line = line;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric()
                    || bytes[i] == b'_'
                    || bytes[i] == b'$'
                    || (lang == "Ruby" && matches!(bytes[i], b'?' | b'!')))
            {
                i += 1;
            }
            let outside = own_span.is_none_or(|(s, e)| ident_line < s || ident_line > e);
            if outside && &bytes[start..i] == short_bytes {
                let mut look = i;
                while look < len && (bytes[look] == b' ' || bytes[look] == b'\t') {
                    look += 1;
                }
                let followed_by_single_colon =
                    bytes.get(look) == Some(&b':') && bytes.get(look + 1) != Some(&b':');
                if is_method {
                    if prev_member_op {
                        return true;
                    }
                } else if allow_colon_label || !followed_by_single_colon {
                    return true;
                }
            }
            prev_member_op = false;
            continue;
        }
        prev_member_op = false;
        i += 1;
    }
    false
}

/// Collects conservatively classified unreferenced symbols from `index`,
/// separating `Private / internal` from `Exported` items and sorting each tier
/// deterministically by file group `(Reverse(file_count), file_path)` then
/// `(line, end_line, name)`.
fn build_unused(workspace: &Workspace, index: &Index) -> UnusedReport {
    let files = FileIndex::new(index);
    let degrees = Degrees::new(index, &files);
    build_unused_with_graph(Some(workspace), index, &files, &degrees)
}

fn build_unused_with_graph(
    workspace: Option<&Workspace>,
    index: &Index,
    files: &FileIndex<'_>,
    degrees: &Degrees,
) -> UnusedReport {
    let route_handlers: HashSet<usize> = index.routes().map(|(_, id)| id).collect();

    // 1. Track `(qualified, kind)` pairs that already have >= 1 dependent
    //    (prevents duplicate `#[cfg(unix)]`/`#[cfg(not(unix))]` definitions
    //    from flagging the inactive sibling).
    let mut referenced_qualified = HashSet::<(&str, &str)>::new();
    // 2. Track type-like owners whose members have external callers (or routes),
    //    and function-qualified names (so JS/TS object-literal shorthand methods
    //    nested inside a function call, e.g. `editor.add({ async execute() {} })`,
    //    are not misreported as dead class methods).
    let mut type_qualified = HashSet::<&str>::new();
    let mut function_qualified = HashSet::<&str>::new();
    // 3. Per-file interface/trait/protocol spans and module definitions that
    //    contain at least one `#[test]` definition.
    let mut interface_spans = vec![Vec::<(usize, usize, usize)>::new(); files.files.len()];
    let mut module_spans = vec![Vec::<(usize, usize)>::new(); files.files.len()];
    let mut test_lines_by_file = vec![Vec::<usize>::new(); files.files.len()];

    for (id, def) in index.definitions.iter().enumerate() {
        let fid = files.def_file[id];
        if degrees.dependents[id] > 0 {
            referenced_qualified.insert((def.qualified.as_str(), def.kind.as_str()));
        }
        if is_type_like_unused_kind(&def.kind) {
            type_qualified.insert(def.qualified.as_str());
        } else if def.kind == "function" {
            function_qualified.insert(def.qualified.as_str());
        }
        if matches!(def.kind.as_str(), "trait" | "interface" | "protocol") {
            interface_spans[fid].push((id, def.location.start, def.location.end));
        } else if def.kind == "module" {
            module_spans[fid].push((def.location.start, def.location.end));
        }
        if def.test {
            test_lines_by_file[fid].push(def.location.start);
        }
    }

    // Inline modules that directly contain any test definition are test modules
    // even when written without `#[cfg(test)]`.
    let mut test_module_ranges = vec![Vec::<(usize, usize)>::new(); files.files.len()];
    for fid in 0..files.files.len() {
        if test_lines_by_file[fid].is_empty() || module_spans[fid].is_empty() {
            continue;
        }
        for &(start, end) in &module_spans[fid] {
            if test_lines_by_file[fid]
                .iter()
                .any(|&tline| tline >= start && tline <= end)
            {
                test_module_ranges[fid].push((start, end));
            }
        }
    }

    // Mark any type-like owner as used when one of its owned members is called
    // from outside the type (or is a route handler / `main`).
    let mut used_owners = HashSet::<&str>::new();
    for (id, def) in index.definitions.iter().enumerate() {
        let mut prefix = def.qualified.as_str();
        let mut matched_owners = Vec::<&str>::new();
        while let Some((parent, _)) = prefix.rsplit_once("::") {
            if type_qualified.contains(parent) {
                matched_owners.push(parent);
            }
            prefix = parent;
        }
        if matched_owners.is_empty() {
            continue;
        }
        let is_entry_member = route_handlers.contains(&id)
            || (matches!(def.kind.as_str(), "function" | "method")
                && matches!(short_symbol_name(def), "main" | "Main"));
        for owner in matched_owners {
            if used_owners.contains(owner) {
                continue;
            }
            if is_entry_member {
                used_owners.insert(owner);
                continue;
            }
            let has_external_caller = index.incoming(id).any(|edge| match edge.from {
                None => true,
                Some(from) => !is_same_or_member(&index.definitions[from].qualified, owner),
            }) || index.c_cpp_impl_of(id).is_some_and(|impl_id| {
                index.incoming(impl_id).any(|edge| match edge.from {
                    None => true,
                    Some(from) => {
                        from != id
                            && from != impl_id
                            && !is_same_or_member(&index.definitions[from].qualified, owner)
                    }
                })
            });
            if has_external_caller {
                used_owners.insert(owner);
            }
        }
    }

    // 4. Collect preliminary zero-dependent candidates grouped by file so each
    //    candidate file is read and scanned at most once.
    let mut by_file = BTreeMap::<usize, Vec<usize>>::new();
    for (id, def) in index.definitions.iter().enumerate() {
        if degrees.dependents[id] != 0
            || def.test
            || !is_unused_candidate_kind(&def.kind)
            || route_handlers.contains(&id)
        {
            continue;
        }
        if referenced_qualified.contains(&(def.qualified.as_str(), def.kind.as_str())) {
            continue;
        }
        if index.c_cpp_impl_of(id).is_some_and(|impl_id| {
            index
                .incoming(impl_id)
                .any(|edge| edge.from != Some(id) && edge.from != Some(impl_id))
        }) {
            continue;
        }
        let fid = files.def_file[id];
        let meta = &files.files[fid];
        if meta.is_test || meta.is_support || is_excluded_unused_file(meta.path, meta.indexed_lang)
        {
            continue;
        }
        let lang = meta.indexed_lang.unwrap_or("text");
        let short = short_symbol_name(def);
        if is_entry_point_name(meta.path, lang, &def.kind, short)
            || is_polyglot_lifecycle_or_protocol(lang, &def.kind, short)
        {
            continue;
        }
        if is_type_like_unused_kind(&def.kind) && used_owners.contains(def.qualified.as_str()) {
            continue;
        }
        if def.kind == "method"
            && matches!(
                lang,
                "JavaScript" | "TypeScript" | "TSX" | "Vue" | "Svelte" | "Astro"
            )
            && def
                .qualified
                .rsplit_once("::")
                .is_some_and(|(parent, _)| function_qualified.contains(parent))
        {
            continue;
        }
        if def.kind == "method"
            && interface_spans[fid].iter().any(|&(iface_id, start, end)| {
                iface_id != id && def.location.start >= start && def.location.end <= end
            })
        {
            continue;
        }
        if line_in_ranges(def.location.start, &test_module_ranges[fid]) {
            continue;
        }
        by_file.entry(fid).or_default().push(id);
    }

    // Known Cargo crate directories (for scoping `pub(crate)`/`pub(super)` checks).
    let cargo_dirs: Vec<&str> = index
        .files
        .keys()
        .filter_map(|path| {
            if path == "Cargo.toml" {
                Some("")
            } else {
                path.strip_suffix("Cargo.toml")
                    .filter(|prefix| prefix.ends_with('/'))
            }
        })
        .collect();

    // 5. Refine candidates against source files via `SourceCache` + lexical
    //    confirmation (handles unresolved method receivers, macro/format/json!
    //    invocations, turbofish generics, and object-literal references).
    let mut cache = SourceCache::default();
    let mut rust_facts_cache = HashMap::<String, RustFileFacts>::new();
    let mut private = Vec::<UnusedItem>::new();
    let mut exported = Vec::<UnusedItem>::new();
    let mut rust_cross_file = Vec::<(usize, UnusedVisibility)>::new();
    let mut polyglot_cross_file = Vec::<(usize, &'static str, UnusedVisibility)>::new();

    for (fid, ids) in by_file {
        let meta = &files.files[fid];
        let lang = meta.indexed_lang.unwrap_or("text");
        if lang == "Rust" {
            if let Some(src) = workspace.and_then(|ws| cache.get_or_try_read(ws, meta.path)) {
                let rust_facts = scan_rust_file(&src.text);
                for id in ids {
                    let def = &index.definitions[id];
                    let short = short_symbol_name(def);
                    if line_in_ranges(def.location.start, &rust_facts.cfg_test_ranges) {
                        continue;
                    }
                    if def.kind == "method"
                        && (index.is_external_trait_impl(id)
                            || line_in_ranges(def.location.start, &rust_facts.trait_impl_ranges))
                    {
                        continue;
                    }
                    let info = inspect_rust_item_header(src, def);
                    if info.excluded {
                        continue;
                    }
                    if rust_facts_reference(
                        &rust_facts,
                        short,
                        &def.kind,
                        Some((def.location.start, def.location.end)),
                    ) {
                        continue;
                    }
                    rust_cross_file.push((id, info.visibility));
                }
                rust_facts_cache.insert(meta.path.to_owned(), rust_facts);
            } else {
                for id in ids {
                    let def = &index.definitions[id];
                    let short = short_symbol_name(def);
                    if def.kind == "method"
                        && (index.is_external_trait_impl(id) || is_common_rust_trait_method(short))
                    {
                        continue;
                    }
                    private.push(UnusedItem {
                        def_id: id,
                        name: name(def).to_owned(),
                        qualified: def.qualified.clone(),
                        kind: def.kind.clone(),
                        file: def.location.file.clone(),
                        line: def.location.start,
                        end_line: def.location.end,
                        visibility: UnusedVisibility::Private,
                    });
                }
            }
        } else if let Some(src) = workspace.and_then(|ws| cache.get_or_try_read(ws, meta.path)) {
            for id in ids {
                let def = &index.definitions[id];
                let short = short_symbol_name(def);
                let (excluded, visibility) = inspect_polyglot_header(src, def, lang, short);
                if excluded {
                    continue;
                }
                if polyglot_source_references(
                    &src.text,
                    lang,
                    short,
                    &def.kind,
                    Some((def.location.start, def.location.end)),
                ) {
                    continue;
                }
                if visibility != UnusedVisibility::Private || lang == "Python" {
                    polyglot_cross_file.push((id, lang, visibility));
                } else {
                    private.push(UnusedItem {
                        def_id: id,
                        name: name(def).to_owned(),
                        qualified: def.qualified.clone(),
                        kind: def.kind.clone(),
                        file: def.location.file.clone(),
                        line: def.location.start,
                        end_line: def.location.end,
                        visibility,
                    });
                }
            }
        } else {
            for id in ids {
                let def = &index.definitions[id];
                let short = short_symbol_name(def);
                let visibility = classify_polyglot_visibility(lang, def, "", short);
                let item = UnusedItem {
                    def_id: id,
                    name: name(def).to_owned(),
                    qualified: def.qualified.clone(),
                    kind: def.kind.clone(),
                    file: def.location.file.clone(),
                    line: def.location.start,
                    end_line: def.location.end,
                    visibility,
                };
                if visibility.is_exported() {
                    exported.push(item);
                } else {
                    private.push(item);
                }
            }
        }
    }

    // 6. Cross-file lexical confirmation (bounded via trigram fingerprints and
    //    scoped strictly by visibility: child submodules for private Rust,
    //    owning crate for `pub(crate)`/`pub(super)`, workspace for `pub`).
    for (id, visibility) in rust_cross_file {
        let def = &index.definitions[id];
        let short = short_symbol_name(def);
        let needle = if def.kind == "macro" {
            Cow::Owned(format!("{short}!"))
        } else {
            Cow::Borrowed(short)
        };
        let query_fp = Fingerprint::new(&needle);
        let crate_dir = rust_crate_prefix(&def.location.file, &cargo_dirs);
        let mut referenced_elsewhere = false;

        for (other_file, &fp) in &index.fingerprints {
            if other_file == &def.location.file
                || !other_file.ends_with(".rs")
                || !fp.includes(query_fp)
            {
                continue;
            }
            let in_scope = match visibility {
                UnusedVisibility::Private => {
                    is_rust_child_submodule(&def.location.file, other_file)
                }
                UnusedVisibility::Internal => {
                    crate_dir.is_empty() || other_file.starts_with(crate_dir)
                }
                UnusedVisibility::Exported => true,
            };
            if !in_scope {
                continue;
            }
            if !rust_facts_cache.contains_key(other_file)
                && let Some(src) = workspace.and_then(|ws| cache.get_or_try_read(ws, other_file))
            {
                rust_facts_cache.insert(other_file.clone(), scan_rust_file(&src.text));
            }
            if let Some(other_facts) = rust_facts_cache.get(other_file)
                && rust_facts_reference(other_facts, short, &def.kind, None)
            {
                referenced_elsewhere = true;
                break;
            }
        }

        if referenced_elsewhere {
            continue;
        }
        let item = UnusedItem {
            def_id: id,
            name: name(def).to_owned(),
            qualified: def.qualified.clone(),
            kind: def.kind.clone(),
            file: def.location.file.clone(),
            line: def.location.start,
            end_line: def.location.end,
            visibility,
        };
        if visibility.is_exported() {
            exported.push(item);
        } else {
            private.push(item);
        }
    }

    for (id, lang, visibility) in polyglot_cross_file {
        let def = &index.definitions[id];
        let short = short_symbol_name(def);
        let query_fp = Fingerprint::new(short);
        let def_grammar_family = index.grammar(&def.location.file).map(Grammar::family);
        let mut referenced_elsewhere = false;

        for (other_file, &fp) in &index.fingerprints {
            if other_file == &def.location.file || !fp.includes(query_fp) {
                continue;
            }
            let other_family = index.grammar(other_file).map(Grammar::family);
            if def_grammar_family.is_some() && other_family != def_grammar_family {
                continue;
            }
            if let Some(src) = workspace.and_then(|ws| cache.get_or_try_read(ws, other_file))
                && polyglot_source_references(&src.text, lang, short, &def.kind, None)
            {
                referenced_elsewhere = true;
                break;
            }
        }

        if referenced_elsewhere {
            continue;
        }
        let item = UnusedItem {
            def_id: id,
            name: name(def).to_owned(),
            qualified: def.qualified.clone(),
            kind: def.kind.clone(),
            file: def.location.file.clone(),
            line: def.location.start,
            end_line: def.location.end,
            visibility,
        };
        if visibility.is_exported() {
            exported.push(item);
        } else {
            private.push(item);
        }
    }

    sort_unused_tier(&mut private);
    sort_unused_tier(&mut exported);

    let total_files = private
        .iter()
        .chain(exported.iter())
        .map(|item| item.file.as_str())
        .collect::<BTreeSet<_>>()
        .len();

    UnusedReport {
        private,
        exported,
        total_files,
    }
}

fn sort_unused_tier(items: &mut [UnusedItem]) {
    let mut counts = HashMap::<String, usize>::new();
    for item in items.iter() {
        *counts.entry(item.file.clone()).or_default() += 1;
    }
    items.sort_by(|a, b| {
        let ca = counts[&a.file];
        let cb = counts[&b.file];
        (
            Reverse(ca),
            a.file.as_str(),
            a.line,
            a.end_line,
            a.name.as_str(),
        )
            .cmp(&(
                Reverse(cb),
                b.file.as_str(),
                b.line,
                b.end_line,
                b.name.as_str(),
            ))
    });
}

fn render_unused_lines(
    report: &UnusedReport,
    shown_private: usize,
    shown_exported: usize,
    invocation: &str,
    sink: &mut dyn FnMut(&str),
) {
    if report.total() == 0 {
        sink("Unused symbols: none");
        return;
    }
    let p = report.private.len();
    let e = report.exported.len();
    sink(&format!(
        "Unused symbols: {} unreferenced ({p} private/internal, {e} exported) across {}",
        report.total(),
        plural(report.total_files, "file"),
    ));
    sink(&format!("Note: {UNUSED_CAVEAT}"));

    let emit_tier =
        |title: &str, items: &[UnusedItem], shown: usize, sink: &mut dyn FnMut(&str)| {
            let mut file_totals = HashMap::<&str, usize>::new();
            for item in items {
                *file_totals.entry(item.file.as_str()).or_default() += 1;
            }
            sink(title);
            let mut current_file = "";
            for item in &items[..shown] {
                if item.file != current_file {
                    current_file = item.file.as_str();
                    sink(&format!(
                        "  {} ({})",
                        display_path(current_file),
                        file_totals[current_file]
                    ));
                }
                let span = if item.line == item.end_line {
                    format!(":L{}", item.line)
                } else {
                    format!(":L{}-{}", item.line, item.end_line)
                };
                sink(&format!(
                    "    {} [{}] {span}",
                    clip_name(&item.name, NAME_BYTES),
                    item.kind,
                ));
            }
            if shown < items.len() {
                sink(&more(items.len() - shown));
            }
        };

    let mut hidden = Vec::<String>::new();
    if p > 0 {
        if shown_private > 0 {
            emit_tier(
                &format!("Private / internal · {p}"),
                &report.private,
                shown_private,
                sink,
            );
        } else {
            hidden.push(format!("Private / internal ({p})"));
        }
    }
    if e > 0 {
        if shown_exported > 0 {
            emit_tier(
                &format!("Exported · {e} (may be external API)"),
                &report.exported,
                shown_exported,
                sink,
            );
        } else {
            hidden.push(format!("Exported ({e})"));
        }
    }
    if !hidden.is_empty() {
        sink(&format!(
            "Not shown: {} (raise --budget)",
            hidden.join(", ")
        ));
    }
    sink(&format!(
        "Next: {invocation} query SYMBOL or expand FILE L10-20"
    ));
}

fn measure_unused(
    report: &UnusedReport,
    shown_private: usize,
    shown_exported: usize,
    invocation: &str,
) -> usize {
    let mut size = 0usize;
    render_unused_lines(
        report,
        shown_private,
        shown_exported,
        invocation,
        &mut |line| {
            size += line.len() + 1;
        },
    );
    size
}

/// Fits `Private / internal` completely first, then `Exported`, within `budget`
/// (reserving `RESERVE` bytes so `Report::new(budget)` never clips mid-output).
fn fit_unused(report: &UnusedReport, invocation: &str, budget: usize) -> (usize, usize) {
    if report.total() == 0 {
        return (0, 0);
    }
    let effective = budget.saturating_sub(RESERVE);
    let fit_one = |max: usize, measure: &dyn Fn(usize) -> usize| -> usize {
        if max == 0 {
            return 0;
        }
        if measure(max) <= effective {
            return max;
        }
        let mut lo = 0usize;
        let mut hi = max - 1;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if measure(mid) <= effective {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    };

    let shown_private = fit_one(report.private.len(), &|p| {
        measure_unused(report, p, 0, invocation)
    });
    let shown_exported = if shown_private == report.private.len() {
        fit_one(report.exported.len(), &|e| {
            measure_unused(report, shown_private, e, invocation)
        })
    } else {
        0
    };
    (shown_private, shown_exported)
}

fn format_unused_text(
    report: &UnusedReport,
    invocation: &str,
    budget: usize,
) -> (String, usize, usize) {
    let (shown_private, shown_exported) = fit_unused(report, invocation, budget);
    let mut out = Report::new(budget);
    render_unused_lines(
        report,
        shown_private,
        shown_exported,
        invocation,
        &mut |line| out.line(line),
    );
    (out.into_string(), shown_private, shown_exported)
}

fn format_unused_json(
    report: &UnusedReport,
    invocation: &str,
    budget: usize,
) -> (Value, usize, usize) {
    let (shown_private, shown_exported) = fit_unused(report, invocation, budget);
    let omitted_private = report.private.len() - shown_private;
    let omitted_exported = report.exported.len() - shown_exported;
    let mut omitted = Map::new();
    if omitted_private > 0 {
        omitted.insert("private".into(), json!(omitted_private));
    }
    if omitted_exported > 0 {
        omitted.insert("exported".into(), json!(omitted_exported));
    }
    let capped = !omitted.is_empty();
    let payload = json!({
        "total": report.total(),
        "private_count": report.private.len(),
        "exported_count": report.exported.len(),
        "files": report.total_files,
        "private": report.private[..shown_private].iter().map(UnusedItem::to_json).collect::<Vec<_>>(),
        "exported": report.exported[..shown_exported].iter().map(UnusedItem::to_json).collect::<Vec<_>>(),
        "caveat": UNUSED_CAVEAT,
        "omitted": omitted,
        "capped": capped,
    });
    (payload, shown_private, shown_exported)
}

/// `map --unused`, within `budget`.
fn unused(workspace: &Workspace, index: &Index, budget: usize, json: bool) -> Result<()> {
    let report = build_unused(workspace, index);
    let invocation = workspace.invocation().files;
    let (shown_bytes, shown_private, shown_exported) = if json {
        let (payload, sp, se) = format_unused_json(&report, &invocation, budget);
        let mut out = serde_json::to_string(&payload)?;
        out.push('\n');
        std::io::stdout().lock().write_all(out.as_bytes())?;
        (out.len() as u64, sp, se)
    } else {
        let (text, sp, se) = format_unused_text(&report, &invocation, budget);
        let bytes = text.len() as u64;
        std::io::stdout().lock().write_all(text.as_bytes())?;
        (bytes, sp, se)
    };
    let files: BTreeSet<&str> = report.private[..shown_private]
        .iter()
        .chain(&report.exported[..shown_exported])
        .map(|item| item.file.as_str())
        .collect();
    justless_state::history::record_graph_files(workspace, "map", shown_bytes, files);
    Ok(())
}

// ---------------------------------------------------------------------------
// Offline interactive HTML graph explorer (`justless map --html`)

/// What `map --html --changed` draws: the symbols the Git changes touch, and
/// what the changes are compared with.
struct ChangedView {
    against: String,
    files: usize,
    seeds: Vec<usize>,
    /// Why nothing is highlighted, when nothing is.
    note: Option<String>,
}

/// The current Git changes as `review` and `affected --changes` find them.
fn changed_view(workspace: &Workspace, index: &Index, matches: &ArgMatches) -> Result<ChangedView> {
    let since = Since::resolve(
        workspace,
        matches.is_present("staged"),
        matches.value_of("base"),
    )?;
    let changes = crate::context::changes(workspace, index, &since)?;
    let (seeds, _) = crate::impact::changed_in(workspace, index, &changes);
    let files = changes
        .iter()
        .map(|(file, _)| file.as_str())
        .collect::<BTreeSet<_>>()
        .len();
    let note = if changes.is_empty() {
        Some(since.nothing_changed(workspace))
    } else if seeds.is_empty() {
        Some(format!(
            "{} changed, outside any indexed symbol.",
            plural(files, "file")
        ))
    } else {
        None
    };
    Ok(ChangedView {
        against: crate::review::scope_label(&since),
        files,
        seeds,
        note,
    })
}

/// Node roles of `map --html --changed`, by their number in `build_html`.
const ROLES: [&str; 4] = ["", "changed", "impacted", "context"];

const HTML_MAX_NODES: usize = 250;
const HTML_MAX_EDGES: usize = 1200;
const HTML_MAX_BRIDGES: usize = 40;
const HTML_MAX_ROUTES: usize = 48;
const HTML_MAX_CYCLES: usize = 32;
const HTML_MAX_SCHEMA_NODES: usize = 48;
const HTML_MAX_UNUSED: usize = 100;
const HTML_MAX_COMMUNITIES: usize = 48;
const HTML_FOCUS_NEIGHBORS: usize = 60;

/// Classifies API contract and data schema languages for `map --html`
/// multi-layer visual badges and layer filters (`OpenAPI -> Backend -> SQL`, etc.).
fn html_schema_layer(lang: &str) -> Option<&'static str> {
    match lang {
        "OpenAPI" | "AsyncAPI" | "Protobuf" | "GraphQL" => Some("api"),
        "Prisma" | "SQL" => Some("schema"),
        _ => None,
    }
}

/// Architectural flow order for API / Schema layer pills (API contracts first,
/// then data schemas).
fn html_schema_layer_order(lang: &str) -> u8 {
    match lang {
        "OpenAPI" => 0,
        "AsyncAPI" => 1,
        "GraphQL" => 2,
        "Protobuf" => 3,
        "Prisma" => 4,
        "SQL" => 5,
        _ => 6,
    }
}

struct HtmlOutput {
    html: String,
    nodes: usize,
    edges: usize,
    communities: usize,
    referenced_files: Vec<String>,
    /// Changed, impacted and context nodes, with `--changed`.
    roles: Option<[usize; 3]>,
}

/// Escapes text for safe insertion into HTML element content (such as `<title>`).
fn escape_html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\u{2028}' => out.push_str("&#x2028;"),
            '\u{2029}' => out.push_str("&#x2029;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escapes serialized JSON for safe embedding inside a `<script>` element.
/// Every `<`, `>`, `&`, U+2028, and U+2029 becomes a standard JSON `\uXXXX`
/// escape so untrusted symbol or file names can never break out of `</script>`.
fn escape_script_json(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

/// Renders a self-contained, zero-CDN, XSS-safe interactive HTML graph explorer.
#[cfg(test)]
pub fn render_html(index: &Index, title: &str, invocation: &str, focus: Option<usize>) -> String {
    build_html(index, title, invocation, focus, None).html
}

#[cfg(test)]
fn build_html(
    index: &Index,
    title: &str,
    invocation: &str,
    focus: Option<usize>,
    changed: Option<&ChangedView>,
) -> HtmlOutput {
    build_html_with_workspace(None, index, title, invocation, focus, changed)
}

fn build_html_with_workspace(
    workspace: Option<&Workspace>,
    index: &Index,
    title: &str,
    invocation: &str,
    focus: Option<usize>,
    changed: Option<&ChangedView>,
) -> HtmlOutput {
    let graph = Graph::new(index, MAX_RANKED * 40);
    let unused_report = build_unused_with_graph(workspace, index, &graph.files, &graph.degrees);
    let unused_vis_by_def: HashMap<usize, UnusedVisibility> = unused_report
        .private
        .iter()
        .chain(&unused_report.exported)
        .map(|item| (item.def_id, item.visibility))
        .collect();
    let all_bridges = find_bridges(&graph);
    let routes_by_def = route_templates_by_def(index);
    let total_route_entries: usize = routes_by_def.values().map(Vec::len).sum();
    let mut route_clients = HashSet::<usize>::new();
    let mut route_pairs = Vec::<(usize, usize)>::new();
    for edge in &index.edges {
        if edge.kind == Kind::Route
            && let Some(from_id) = edge.from
            && from_id != edge.to
        {
            let to_is_spec = index.definitions[edge.to].kind == "endpoint";
            if !(to_is_spec && routes_by_def.contains_key(&from_id)) {
                route_clients.insert(from_id);
            }
            route_pairs.push((from_id, edge.to));
        }
    }
    route_pairs.sort_unstable();
    route_pairs.dedup();

    let imports = Imports::from_index(workspace, index, &graph.files);
    let cycle_components = imports.components();
    let (cycle_chains, cycle_more, _cycle_stopped) = imports.cycles(&cycle_components);
    let cycle_files_count: usize = cycle_components.iter().map(Vec::len).sum();
    let mut file_scc = vec![None::<usize>; graph.files.files.len()];
    let mut cycle_file_edges = HashSet::<(usize, usize)>::new();
    for (scc_id, component) in cycle_components.iter().enumerate() {
        for &fid in component {
            file_scc[fid] = Some(scc_id);
        }
        for &from_fid in component {
            if imports.itself[from_fid].is_some() {
                cycle_file_edges.insert((from_fid, from_fid));
            }
            for &(to_fid, _) in imports.of(from_fid) {
                let to_fid = to_fid as usize;
                if file_scc[to_fid] == Some(scc_id) {
                    cycle_file_edges.insert((from_fid, to_fid));
                }
            }
        }
    }
    let def_count = index.definitions.len();

    // Select up to HTML_MAX_NODES symbols: focused neighborhood (if `--explain`),
    // top cross-community bridge endpoints, HTTP route endpoints/callers,
    // import-cycle representatives, leaders from each community, and the
    // highest-PageRank remaining hubs.
    let mut selected_mask = vec![false; def_count];
    let mut selected = Vec::<usize>::with_capacity(HTML_MAX_NODES.min(def_count));
    fn try_add(
        graph: &Graph<'_>,
        selected_mask: &mut [bool],
        selected: &mut Vec<usize>,
        id: usize,
        allow_file: bool,
    ) -> bool {
        if id >= selected_mask.len() || selected_mask[id] || selected.len() >= HTML_MAX_NODES {
            return false;
        }
        if !allow_file && graph.definition(id).kind == "file" {
            return false;
        }
        selected_mask[id] = true;
        selected.push(id);
        true
    }

    // With `--changed`, each node's role, numbered as in `ROLES`, plus
    // changed non-test callable symbols with 0 reachable tests (coverage gaps).
    let mut role = Vec::<u8>::new();
    let mut coverage_gap_defs = HashSet::<usize>::new();
    let mut capped = false;
    if let Some(view) = changed {
        // The changed symbols, then their direct callers as `affected` walks
        // them and the tests `review` lists, then what the changed symbols use.
        let seeds: HashSet<usize> = view.seeds.iter().copied().collect();
        let walk = crate::impact::walk(index, &view.seeds, 1);
        let mut callers: Vec<(bool, usize)> = walk
            .levels
            .first()
            .into_iter()
            .flatten()
            .filter_map(|reach| match reach.dependent {
                crate::impact::Dependent::Symbol(id) => Some((reach.possible, id)),
                crate::impact::Dependent::Scope(_) => None,
            })
            .collect();
        callers.sort_by_key(|&(possible, id)| (possible, graph.rank(id)));
        let mut nearest = BTreeMap::<usize, (usize, bool)>::new();
        for &id in &view.seeds {
            let (sym_tests, is_gap) = crate::review::changed_symbol_coverage(index, id);
            if is_gap {
                coverage_gap_defs.insert(id);
            }
            for (test, hops, possible) in sym_tests {
                let entry = nearest.entry(test).or_insert((hops, possible));
                *entry = (*entry).min((hops, possible));
            }
        }
        let mut changed_ids = view.seeds.clone();
        changed_ids.sort_by_key(|&id| (!coverage_gap_defs.contains(&id), graph.rank(id)));
        let mut tests: Vec<(usize, bool, usize)> = nearest
            .into_iter()
            .map(|(test, (hops, possible))| (hops, possible, test))
            .collect();
        tests.sort_by_key(|&(hops, possible, test)| (hops, possible, graph.rank(test)));
        let mut uses: Vec<(bool, usize)> = view
            .seeds
            .iter()
            .flat_map(|&id| index.outgoing(id))
            .filter(|edge| !seeds.contains(&edge.to))
            .map(|edge| (edge.inferred, edge.to))
            .collect();
        uses.sort_by_key(|&(inferred, id)| (inferred, graph.rank(id)));
        let impacted: HashSet<usize> = callers
            .iter()
            .map(|&(_, id)| id)
            .chain(tests.iter().map(|&(_, _, id)| id))
            .collect();
        let offers = focus
            .filter(|&id| id < def_count)
            .map(|id| (id, true, false))
            .into_iter()
            .chain(changed_ids.into_iter().map(|id| (id, true, false)))
            .chain(callers.into_iter().map(|(_, id)| (id, false, false)))
            .chain(tests.into_iter().map(|(_, _, id)| (id, false, false)))
            .chain(uses.into_iter().map(|(_, id)| (id, false, true)));
        let mut context = 0;
        for (id, allow_file, in_context) in offers {
            if in_context && context == HTML_FOCUS_NEIGHBORS {
                break;
            }
            let added = try_add(&graph, &mut selected_mask, &mut selected, id, allow_file);
            // A changed symbol, caller or test left out for want of room.
            capped |= !in_context && !selected_mask[id] && selected.len() >= HTML_MAX_NODES;
            context += usize::from(added && in_context);
        }
        role = vec![0; def_count];
        for &id in &selected {
            role[id] = if seeds.contains(&id) {
                1
            } else if impacted.contains(&id) {
                2
            } else {
                3
            };
        }
    } else {
        if let Some(fid) = focus
            && fid < def_count
        {
            try_add(&graph, &mut selected_mask, &mut selected, fid, true);
            let mut incoming: Vec<(bool, usize)> = index
                .incoming(fid)
                .filter_map(|e| e.from.filter(|&u| u != fid).map(|u| (e.inferred, u)))
                .collect();
            incoming.sort_by_key(|&(inf, id)| (inf, graph.rank(id)));
            incoming.dedup_by_key(|item| item.1);
            for (_, id) in incoming.into_iter().take(HTML_FOCUS_NEIGHBORS) {
                try_add(&graph, &mut selected_mask, &mut selected, id, false);
            }
            let mut outgoing: Vec<(bool, usize)> = index
                .outgoing(fid)
                .filter(|e| e.to != fid)
                .map(|e| (e.inferred, e.to))
                .collect();
            outgoing.sort_by_key(|&(inf, id)| (inf, graph.rank(id)));
            outgoing.dedup_by_key(|item| item.1);
            for (_, id) in outgoing.into_iter().take(HTML_FOCUS_NEIGHBORS) {
                try_add(&graph, &mut selected_mask, &mut selected, id, false);
            }
        }

        for bridge in all_bridges.iter().take(HTML_MAX_BRIDGES) {
            let need = usize::from(!selected_mask[bridge.from_id])
                + usize::from(!selected_mask[bridge.to_id]);
            if selected.len() + need <= HTML_MAX_NODES {
                try_add(
                    &graph,
                    &mut selected_mask,
                    &mut selected,
                    bridge.from_id,
                    false,
                );
                try_add(
                    &graph,
                    &mut selected_mask,
                    &mut selected,
                    bridge.to_id,
                    false,
                );
            }
        }

        // Surface cross-layer HTTP route handlers and their client callers.
        for &(caller_id, handler_id) in route_pairs.iter().take(HTML_MAX_ROUTES) {
            let need =
                usize::from(!selected_mask[caller_id]) + usize::from(!selected_mask[handler_id]);
            if selected.len() + need <= HTML_MAX_NODES {
                try_add(&graph, &mut selected_mask, &mut selected, caller_id, false);
                try_add(&graph, &mut selected_mask, &mut selected, handler_id, false);
            }
        }
        for &handler_id in routes_by_def.keys().take(HTML_MAX_ROUTES) {
            if selected.len() >= HTML_MAX_NODES {
                break;
            }
            try_add(&graph, &mut selected_mask, &mut selected, handler_id, false);
        }

        // Ensure files participating in circular imports have a representative symbol.
        if !cycle_components.is_empty() && selected.len() < HTML_MAX_NODES {
            let mut defs_by_file = HashMap::<usize, Vec<usize>>::new();
            for (def_id, def) in index.definitions.iter().enumerate() {
                if def.kind != "file" {
                    let fid = graph.files.def_file[def_id];
                    if file_scc[fid].is_some() {
                        defs_by_file.entry(fid).or_default().push(def_id);
                    }
                }
            }
            let mut cycle_file_order = Vec::new();
            let mut seen_cycle_file = HashSet::new();
            for chain in cycle_chains.iter().take(HTML_MAX_CYCLES) {
                for &fid in chain {
                    if seen_cycle_file.insert(fid) {
                        cycle_file_order.push(fid);
                    }
                }
            }
            for fid in cycle_file_order.into_iter().take(HTML_MAX_CYCLES) {
                if selected.len() >= HTML_MAX_NODES {
                    break;
                }
                if let Some(ids) = defs_by_file.get(&fid)
                    && let Some(rep) = graph.leader(ids)
                {
                    try_add(&graph, &mut selected_mask, &mut selected, rep, false);
                }
            }
        }

        // Surface API / Schema layer symbols (OpenAPI, GraphQL, Protobuf, Prisma, SQL)
        // and their direct data/schema callers so multi-layer architectures stand out.
        if selected.len() < HTML_MAX_NODES {
            let mut schema_candidates: Vec<(bool, u8, usize)> = (0..def_count)
                .filter_map(|id| {
                    if selected_mask[id] || graph.definition(id).kind == "file" {
                        return None;
                    }
                    let lang = graph.def_meta(id).indexed_lang?;
                    html_schema_layer(lang)?;
                    let connected =
                        graph.degrees.dependents[id] > 0 || graph.degrees.dependencies[id] > 0;
                    Some((!connected, html_schema_layer_order(lang), id))
                })
                .collect();
            schema_candidates
                .sort_unstable_by_key(|&(unconn, order, id)| (unconn, order, graph.rank(id), id));
            for (_, _, id) in schema_candidates.into_iter().take(HTML_MAX_SCHEMA_NODES) {
                if selected.len() >= HTML_MAX_NODES {
                    break;
                }
                try_add(&graph, &mut selected_mask, &mut selected, id, false);
            }
        }

        for community in graph.communities.groups.iter().take(HTML_MAX_COMMUNITIES) {
            if selected.len() >= HTML_MAX_NODES {
                break;
            }
            let mut best: [Option<usize>; 2] = [None, None];
            for &id in &community.members {
                let key = (!central(graph.definition(id)), graph.rank(id));
                if best[0].is_none_or(|b| key < (!central(graph.definition(b)), graph.rank(b))) {
                    best[1] = best[0];
                    best[0] = Some(id);
                } else if best[1]
                    .is_none_or(|b| key < (!central(graph.definition(b)), graph.rank(b)))
                {
                    best[1] = Some(id);
                }
            }
            for id in best.into_iter().flatten() {
                try_add(&graph, &mut selected_mask, &mut selected, id, false);
            }
        }

        if selected.len() < HTML_MAX_NODES {
            let remaining_slots = HTML_MAX_NODES - selected.len();
            let mut rest: Vec<usize> = (0..def_count)
                .filter(|&id| !selected_mask[id] && graph.definition(id).kind != "file")
                .collect();
            let rank_key = |id: usize| {
                (
                    graph.def_meta(id).is_support,
                    !central(graph.definition(id)),
                    graph.rank(id),
                )
            };
            if rest.len() > remaining_slots {
                rest.select_nth_unstable_by_key(remaining_slots, |&id| rank_key(id));
                rest.truncate(remaining_slots);
            }
            rest.sort_unstable_by_key(|&id| rank_key(id));
            for id in rest {
                try_add(&graph, &mut selected_mask, &mut selected, id, false);
            }
        }
    }

    selected.sort_unstable_by_key(|&id| {
        (
            focus != Some(id),
            role.get(id).copied().unwrap_or(0),
            graph.def_meta(id).is_support,
            !central(graph.definition(id)),
            graph.rank(id),
        )
    });

    let mut def_to_node = vec![usize::MAX; def_count];
    let mut file_rep = vec![None::<usize>; graph.files.files.len()];
    for (idx, &def_id) in selected.iter().enumerate() {
        def_to_node[def_id] = idx;
        let fid = graph.files.def_file[def_id];
        if file_rep[fid].is_none() {
            file_rep[fid] = Some(idx);
        }
    }
    let focus_idx = focus
        .filter(|&id| id < def_count && def_to_node[id] != usize::MAX)
        .map(|id| def_to_node[id]);

    // Areas summary (aligned with `area_section` ordering).
    let num_areas = graph.area_map.names.len();
    let mut area_files = vec![0usize; num_areas];
    let mut area_symbols = vec![0usize; num_areas];
    for (fid, meta) in graph.files.files.iter().enumerate() {
        if meta.in_index_files {
            area_files[graph.area_map.file_area[fid]] += 1;
        }
    }
    for (id, def) in index.definitions.iter().enumerate() {
        if def.kind != "file" {
            area_symbols[graph.def_area_id(id)] += 1;
        }
    }
    let mut ordered_areas: Vec<usize> = (0..num_areas).filter(|&a| area_files[a] > 0).collect();
    ordered_areas.sort_by_key(|&a| {
        let tier = if area_symbols[a] == 0 {
            2u8
        } else if graph.area_map.is_support[a] {
            1u8
        } else {
            0u8
        };
        (
            tier,
            Reverse(area_symbols[a]),
            Reverse(area_files[a]),
            graph.area_map.names[a].as_str(),
        )
    });
    let mut area_to_idx = vec![0usize; num_areas];
    let mut areas_json = Vec::with_capacity(ordered_areas.len());
    for (idx, &aid) in ordered_areas.iter().enumerate() {
        area_to_idx[aid] = idx;
        areas_json.push(json!({
            "id": idx,
            "name": graph.area_map.names[aid],
            "files": area_files[aid],
            "symbols": area_symbols[aid],
            "support": graph.area_map.is_support[aid],
        }));
    }

    // Communities represented in the graph.
    let mut comm_shown = vec![0usize; graph.communities.groups.len()];
    for &def_id in &selected {
        if let Some(cid) = graph.communities.of[def_id] {
            comm_shown[cid] += 1;
        }
    }
    let mut comm_to_idx = vec![None::<usize>; graph.communities.groups.len()];
    let mut communities_json = Vec::new();
    for (cid, comm) in graph.communities.groups.iter().enumerate() {
        if comm_shown[cid] == 0 {
            continue;
        }
        let idx = communities_json.len();
        comm_to_idx[cid] = Some(idx);
        communities_json.push(json!({
            "id": idx,
            "name": comm.name,
            "symbols": comm.members.len(),
            "shown": comm_shown[cid],
            "files": comm.files.len(),
            "support": comm.support_only,
        }));
    }

    // Top ranked architectural bridges whose endpoints are both in the canvas.
    let mut top_bridge_pairs = HashMap::<(usize, usize), f64>::new();
    let mut bridges_json = Vec::new();
    for bridge in all_bridges.iter().take(HTML_MAX_BRIDGES) {
        let from_n = def_to_node[bridge.from_id];
        let to_n = def_to_node[bridge.to_id];
        if from_n == usize::MAX || to_n == usize::MAX {
            continue;
        }
        top_bridge_pairs.insert((bridge.from_id, bridge.to_id), bridge.score);
        bridges_json.push(json!({
            "from": from_n,
            "to": to_n,
            "from_comm": comm_to_idx[bridge.from_comm],
            "to_comm": comm_to_idx[bridge.to_comm],
            "from_lang": bridge.from_lang,
            "to_lang": bridge.to_lang,
            "kind": relationship(bridge.edge.kind),
            "possible": bridge.edge.inferred,
            "pair_links": bridge.pair_links,
            "score": (bridge.score * 1000.0).round() / 1000.0,
        }));
    }

    // Coalesce edges between included nodes.
    struct EdgeAcc {
        kind: Kind,
        possible: bool,
        bridge: bool,
        top_bridge: bool,
        route: bool,
        cycle: bool,
        count: usize,
        priority: (bool, u8),
    }
    let mut edge_map = HashMap::<(usize, usize), EdgeAcc>::new();
    let mut covered_cycle_file_pairs = HashSet::<(usize, usize)>::new();
    for edge in &index.edges {
        let Some(from_id) = edge.from else {
            continue;
        };
        if from_id == edge.to {
            continue;
        }
        let s = def_to_node[from_id];
        let t = def_to_node[edge.to];
        if s == usize::MAX || t == usize::MAX {
            continue;
        }
        let cross_comm = matches!(
            (graph.communities.of[from_id], graph.communities.of[edge.to]),
            (Some(c1), Some(c2)) if c1 != c2
        );
        let top_bridge = top_bridge_pairs.contains_key(&(from_id, edge.to));
        let is_route = edge.kind == Kind::Route;
        let from_fid = graph.files.def_file[from_id];
        let to_fid = graph.files.def_file[edge.to];
        let is_cycle = from_fid != to_fid && cycle_file_edges.contains(&(from_fid, to_fid));
        if is_cycle {
            covered_cycle_file_pairs.insert((from_fid, to_fid));
        }
        let prio = (edge.inferred, kind_rank(edge.kind));
        edge_map
            .entry((s, t))
            .and_modify(|acc| {
                acc.count += 1;
                acc.bridge |= cross_comm;
                acc.top_bridge |= top_bridge;
                acc.route |= is_route;
                acc.cycle |= is_cycle;
                if prio < acc.priority {
                    acc.kind = edge.kind;
                    acc.possible = edge.inferred;
                    acc.priority = prio;
                }
            })
            .or_insert(EdgeAcc {
                kind: edge.kind,
                possible: edge.inferred,
                bridge: cross_comm,
                top_bridge,
                route: is_route,
                cycle: is_cycle,
                count: 1,
                priority: prio,
            });
    }

    // Project file-level import cycle edges onto representative symbols when a
    // file imports another at file scope without an explicit symbol-to-symbol call.
    if !cycle_chains.is_empty() {
        for chain in cycle_chains.iter().take(HTML_MAX_CYCLES) {
            for at in 0..chain.len() {
                let from_fid = chain[at];
                let to_fid = chain[(at + 1) % chain.len()];
                if from_fid == to_fid || covered_cycle_file_pairs.contains(&(from_fid, to_fid)) {
                    continue;
                }
                if let (Some(s), Some(t)) = (file_rep[from_fid], file_rep[to_fid])
                    && s != t
                {
                    covered_cycle_file_pairs.insert((from_fid, to_fid));
                    let from_def = selected[s];
                    let to_def = selected[t];
                    let cross_comm = matches!(
                        (graph.communities.of[from_def], graph.communities.of[to_def]),
                        (Some(c1), Some(c2)) if c1 != c2
                    );
                    edge_map
                        .entry((s, t))
                        .and_modify(|acc| {
                            acc.cycle = true;
                        })
                        .or_insert(EdgeAcc {
                            kind: Kind::Import,
                            possible: false,
                            bridge: cross_comm,
                            top_bridge: false,
                            route: false,
                            cycle: true,
                            count: 1,
                            priority: (false, kind_rank(Kind::Import)),
                        });
                }
            }
        }
    }

    let mut edge_list: Vec<((usize, usize), EdgeAcc)> = edge_map.into_iter().collect();
    if edge_list.len() > HTML_MAX_EDGES {
        edge_list.sort_unstable_by_key(|&((s, t), ref acc)| {
            let touches_focus = focus_idx.is_some_and(|f| f == s || f == t);
            let combined_pr = graph.centrality.rank_key[selected[s]]
                .saturating_add(graph.centrality.rank_key[selected[t]]);
            (
                !touches_focus,
                !acc.route,
                !acc.cycle,
                !acc.top_bridge,
                !acc.bridge,
                acc.possible,
                Reverse(acc.count),
                Reverse(combined_pr),
                s,
                t,
            )
        });
        edge_list.truncate(HTML_MAX_EDGES);
    }
    edge_list.sort_unstable_by_key(|&((s, t), _)| (s, t));

    let mut route_edge_count = 0usize;
    let edges_json: Vec<Value> = edge_list
        .iter()
        .map(|&((s, t), ref acc)| {
            if acc.route {
                route_edge_count += 1;
            }
            let mut edge_obj = json!({
                "from": s,
                "to": t,
                "kind": relationship(acc.kind),
                "possible": acc.possible,
                "bridge": acc.bridge,
                "top_bridge": acc.top_bridge,
                "route": acc.route,
                "cycle": acc.cycle,
                "count": acc.count,
            });
            if acc.route
                && let Some(paths) = routes_by_def.get(&selected[t])
                && !paths.is_empty()
            {
                edge_obj["route_path"] = json!(paths.join(", "));
            }
            edge_obj
        })
        .collect();

    // Cross-layer HTTP route catalog for the inspector and overview list.
    let mut callers_by_handler = BTreeMap::<usize, Vec<usize>>::new();
    for &(caller_id, handler_id) in &route_pairs {
        let caller_n = def_to_node[caller_id];
        let handler_n = def_to_node[handler_id];
        if caller_n != usize::MAX && handler_n != usize::MAX {
            callers_by_handler
                .entry(handler_id)
                .or_default()
                .push(caller_n);
        }
    }
    let mut routes_json = Vec::new();
    'routes: for (&handler_id, paths) in &routes_by_def {
        let handler_n = def_to_node[handler_id];
        if handler_n == usize::MAX {
            continue;
        }
        let handler_lang = graph.def_meta(handler_id).indexed_lang.unwrap_or("text");
        let mut callers = callers_by_handler
            .get(&handler_id)
            .cloned()
            .unwrap_or_default();
        callers.sort_unstable();
        callers.dedup();
        let caller_langs: Vec<&str> = callers
            .iter()
            .map(|&cn| graph.def_meta(selected[cn]).indexed_lang.unwrap_or("text"))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for &path in paths {
            if routes_json.len() >= HTML_MAX_ROUTES {
                break 'routes;
            }
            routes_json.push(json!({
                "path": path,
                "handler": handler_n,
                "handler_lang": handler_lang,
                "callers": callers,
                "caller_langs": caller_langs,
            }));
        }
    }

    // Shortest file-level import cycles for the Cycles panel & inspector.
    let cycles_json: Vec<Value> = cycle_chains
        .iter()
        .take(HTML_MAX_CYCLES)
        .map(|cycle| {
            let files_list: Vec<&str> = cycle
                .iter()
                .map(|&fid| graph.files.files[fid].path)
                .collect();
            let links: Vec<Value> = (0..cycle.len())
                .map(|at| {
                    let from = cycle[at];
                    let to = cycle[(at + 1) % cycle.len()];
                    json!({
                        "from": graph.files.files[from].path,
                        "to": graph.files.files[to].path,
                        "line": imports.import(from, to).unwrap_or(0),
                    })
                })
                .collect();
            json!({
                "length": cycle.len(),
                "files": files_list,
                "edges": links,
            })
        })
        .collect();

    let nodes_json: Vec<Value> = selected
        .iter()
        .enumerate()
        .map(|(idx, &def_id)| {
            let def = graph.definition(def_id);
            let meta = graph.def_meta(def_id);
            let fid = graph.files.def_file[def_id];
            let comm = graph.communities.of[def_id].and_then(|cid| comm_to_idx[cid]);
            let pr = (graph.centrality.score[def_id] * 1000.0).round() / 1000.0;
            let lang = meta.indexed_lang.unwrap_or("text");
            let mut node = json!({
                "id": idx,
                "name": name(def),
                "qualified": def.qualified,
                "kind": kind(def),
                "file": def.location.file,
                "start": def.location.start,
                "end": def.location.end,
                "lang": lang,
                "area": area_to_idx[graph.def_area_id(def_id)],
                "comm": comm,
                "pr": pr,
                "in_deg": graph.degrees.dependents[def_id],
                "out_deg": graph.degrees.dependencies[def_id],
                "caller_files": graph.centrality.caller_files[def_id],
                "caller_areas": graph.centrality.caller_areas[def_id],
                "support": meta.is_support,
            });
            if let Some(layer) = html_schema_layer(lang) {
                node["layer"] = json!(layer);
            }
            if let Some(&number) = role.get(def_id) {
                node["role"] = json!(ROLES[usize::from(number)]);
            }
            if coverage_gap_defs.contains(&def_id) {
                node["coverage_gap"] = json!(true);
            }
            if let Some(&vis) = unused_vis_by_def.get(&def_id) {
                node["unused"] = json!(vis.as_str());
            }
            let is_handler = routes_by_def.contains_key(&def_id);
            let is_client = route_clients.contains(&def_id);
            if let Some(paths) = routes_by_def.get(&def_id) {
                node["routes"] = json!(paths);
            }
            match (is_handler, is_client) {
                (true, true) => node["route_role"] = json!("handler+client"),
                (true, false) => node["route_role"] = json!("handler"),
                (false, true) => node["route_role"] = json!("client"),
                (false, false) => {}
            }
            if let Some(scc_id) = file_scc[fid] {
                node["cycle_scc"] = json!(scc_id);
            }
            node
        })
        .collect();

    // Repository summary metrics & language breakdown.
    // Conservative unreferenced symbols for the Unused inspector panel,
    // prioritizing private/internal items before exported API items.
    let unused_json: Vec<Value> = unused_report
        .private
        .iter()
        .chain(unused_report.exported.iter())
        .take(HTML_MAX_UNUSED)
        .map(|item| {
            let mut entry = json!({
                "name": item.name,
                "kind": item.kind,
                "file": item.file,
                "line": item.line,
                "end_line": item.end_line,
                "visibility": item.visibility.as_str(),
            });
            let node_idx = def_to_node[item.def_id];
            if node_idx != usize::MAX {
                entry["node"] = json!(node_idx);
            } else if let Some(rep_idx) = file_rep[graph.files.def_file[item.def_id]] {
                entry["file_node"] = json!(rep_idx);
            }
            entry
        })
        .collect();

    let total_symbols = index
        .definitions
        .iter()
        .filter(|d| d.kind != "file")
        .count();
    let possible_links = index.edges.iter().filter(|e| e.inferred).count();
    let mut lang_counts = BTreeMap::<&str, usize>::new();
    for meta in &graph.files.files {
        if meta.in_index_files
            && let Some(lang) = meta.indexed_lang
        {
            *lang_counts.entry(lang).or_default() += 1;
        }
    }
    let mut shown_lang_nodes = BTreeMap::<&str, usize>::new();
    for &def_id in &selected {
        if let Some(lang) = graph.def_meta(def_id).indexed_lang {
            *shown_lang_nodes.entry(lang).or_default() += 1;
        }
    }
    let mut schema_layers: Vec<Value> = [
        "OpenAPI", "AsyncAPI", "GraphQL", "Protobuf", "Prisma", "SQL",
    ]
    .into_iter()
    .filter_map(|lang| {
        let files = lang_counts.get(lang).copied().unwrap_or(0);
        let shown = shown_lang_nodes.get(lang).copied().unwrap_or(0);
        if files == 0 && shown == 0 {
            return None;
        }
        Some(json!({
            "lang": lang,
            "layer": html_schema_layer(lang)?,
            "files": files,
            "nodes": shown,
        }))
    })
    .collect();
    schema_layers.sort_by_key(|v| html_schema_layer_order(v["lang"].as_str().unwrap_or("")));
    let mut languages: Vec<(&str, usize)> = lang_counts.into_iter().collect();
    languages.sort_by_key(|&(lang, count)| (Reverse(count), lang));

    let focus_symbol = focus_idx.map(|idx| name(graph.definition(selected[idx])));
    let roles = changed.map(|_| {
        let mut counts = [0usize; 3];
        for &id in &selected {
            counts[usize::from(role[id]) - 1] += 1;
        }
        counts
    });
    let mut payload = json!({
        "summary": {
            "title": title,
            "files": index.files.len(),
            "symbols": total_symbols,
            "links": index.edges.len(),
            "possible_links": possible_links,
            "shown_nodes": nodes_json.len(),
            "shown_edges": edges_json.len(),
            "communities": graph.communities.groups.len(),
            "isolated_symbols": graph.communities.isolated_symbols,
            "bridges": all_bridges.len(),
            "routes": total_route_entries,
            "route_edges": route_edge_count,
            "cycles": cycle_chains.len() + cycle_more,
            "cycle_sccs": cycle_components.len(),
            "cycle_files": cycle_files_count,
            "unused": unused_report.total(),
            "unused_private_count": unused_report.private.len(),
            "unused_exported_count": unused_report.exported.len(),
            "unused_files": unused_report.total_files,
            "unused_caveat": UNUSED_CAVEAT,
            "languages": languages,
            "schema_layers": schema_layers,
            "invocation": invocation,
            "focus_symbol": focus_symbol,
        },
        "focus": focus_idx,
        "areas": areas_json,
        "communities": communities_json,
        "bridges": bridges_json,
        "routes": routes_json,
        "cycles": cycles_json,
        "unused": unused_json,
        "nodes": nodes_json,
        "edges": edges_json,
    });
    if let (Some(view), Some([shown_changed, impacted, context])) = (changed, roles) {
        payload["summary"]["changes"] = json!({
            "against": view.against,
            "files": view.files,
            "symbols": view.seeds.len(),
            "changed": shown_changed,
            "impacted": impacted,
            "context": context,
            "coverage_gaps": coverage_gap_defs.len(),
            "capped": capped,
            "note": view.note,
        });
    }

    let raw_json = serde_json::to_string(&payload).expect("map HTML payload serializes");
    let safe_json = escape_script_json(&raw_json);
    let page_title = match (changed, focus_symbol) {
        (Some(view), _) => format!(
            "Justless Map · changes against {} · {}",
            escape_html_text(&view.against),
            escape_html_text(title)
        ),
        (None, Some(sym)) => format!(
            "Justless Map · {} · {}",
            escape_html_text(sym),
            escape_html_text(title)
        ),
        (None, None) => format!("Justless Map · {}", escape_html_text(title)),
    };
    // A constant addition, made before the single pass that places the title
    // and data, so nothing from the repository is ever read as page code.
    let template = match changed {
        Some(_) => Cow::Owned(HTML_TEMPLATE.replacen(
            HTML_CHANGED_ANCHOR,
            &format!("{HTML_CHANGED_SCRIPT}{HTML_CHANGED_ANCHOR}"),
            1,
        )),
        None => Cow::Borrowed(HTML_TEMPLATE),
    };
    let (before_title, rest) = template
        .split_once("__JUSTLESS_TITLE__")
        .expect("HTML template contains title placeholder");
    let (between, after_json) = rest
        .split_once("__JUSTLESS_JSON__")
        .expect("HTML template contains JSON placeholder");
    let mut html = String::with_capacity(
        before_title.len() + page_title.len() + between.len() + safe_json.len() + after_json.len(),
    );
    html.push_str(before_title);
    html.push_str(&page_title);
    html.push_str(between);
    html.push_str(&safe_json);
    html.push_str(after_json);

    let referenced_files: Vec<String> = selected
        .iter()
        .map(|&id| index.definitions[id].location.file.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect();

    HtmlOutput {
        html,
        nodes: selected.len(),
        edges: edge_list.len(),
        communities: communities_json.len(),
        referenced_files,
        roles,
    }
}

const HTML_TEMPLATE: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline';">
<title>__JUSTLESS_TITLE__</title>
<style>
:root{color-scheme:dark;--bg:#0b0f17;--panel:#111827;--panel2:#182133;--border:#243044;--text:#e5edf7;--muted:#8a99b2;--accent:#5b8def;--bridge:#f59e0b;--route:#10b981;--cycle:#f43f5e;--unused:#c084fc;--gap:#ec4899;--api:#22d3ee;--schema:#84cc16;--in:#2dd4bf;--out:#818cf8;--iso:#7b8798;--pill:#162033}
:root[data-theme="light"]{color-scheme:light;--bg:#f6f8fb;--panel:#ffffff;--panel2:#eef2f7;--border:#d4dce8;--text:#0f172a;--muted:#526077;--accent:#2563eb;--bridge:#d97706;--route:#059669;--cycle:#e11d48;--unused:#9333ea;--gap:#db2777;--api:#0891b2;--schema:#65a30d;--in:#0d9488;--out:#4f46e5;--iso:#64748b;--pill:#edf2fa}
*{box-sizing:border-box}
html,body{margin:0;height:100%;overflow:hidden;background:var(--bg);color:var(--text);font:13px/1.4 ui-sans-serif,system-ui,-apple-system,Segoe UI,Roboto,sans-serif}
.app{display:flex;flex-direction:column;height:100%}
header{display:flex;align-items:center;gap:8px;padding:8px 12px;background:var(--panel);border-bottom:1px solid var(--border);flex-wrap:wrap}
.brand{font-weight:700;letter-spacing:-.01em;white-space:nowrap}
.stats{color:var(--muted);font-size:12px;white-space:nowrap}
.spacer{flex:1}
.search-wrap{display:flex;align-items:center;gap:6px;min-width:190px;max-width:320px;flex:1}
input[type="search"]{width:100%;padding:5px 9px;border-radius:6px;border:1px solid var(--border);background:var(--panel2);color:var(--text);font:inherit;outline:none}
input[type="search"]:focus{border-color:var(--accent)}
.btn{padding:5px 9px;border-radius:6px;border:1px solid var(--border);background:var(--panel2);color:var(--text);font:12px/1.2 inherit;cursor:pointer;white-space:nowrap}
.btn:hover{border-color:var(--accent)}
.btn.active{background:var(--accent);border-color:var(--accent);color:#fff}
.btn.bridge.active{background:var(--bridge);border-color:var(--bridge);color:#111}
.btn.route.active{background:var(--route);border-color:var(--route);color:#06120e}
.btn.cycle.has-cycles{border-color:var(--cycle);color:var(--cycle);font-weight:600}
.btn.cycle.active{background:var(--cycle);border-color:var(--cycle);color:#fff}
.btn.unused.active{background:var(--unused);border-color:var(--unused);color:#fff}
.btn.muted-btn{opacity:.58}
.btn.xs{padding:2px 6px;font-size:11px}
.bar{display:flex;align-items:center;gap:6px;padding:6px 12px;background:var(--panel);border-bottom:1px solid var(--border);overflow-x:auto;scrollbar-width:thin}
.bar-sep{width:1px;height:16px;background:var(--border);flex:none;margin:0 2px}
.pill{display:inline-flex;align-items:center;gap:6px;padding:3px 9px;border-radius:999px;border:1px solid var(--border);background:var(--pill);color:var(--text);font-size:12px;cursor:pointer;white-space:nowrap}
.pill.active{border-color:var(--accent);box-shadow:inset 0 0 0 1px var(--accent)}
.pill.layer-api{border-color:color-mix(in srgb,var(--api) 60%,var(--border))}
.pill.layer-schema{border-color:color-mix(in srgb,var(--schema) 60%,var(--border))}
.pill.layer-api.active{border-color:var(--api);box-shadow:inset 0 0 0 1px var(--api)}
.pill.layer-schema.active{border-color:var(--schema);box-shadow:inset 0 0 0 1px var(--schema)}
.dot{width:8px;height:8px;border-radius:50%;flex:none}
.main{display:flex;flex:1;min-height:0}
.stage{position:relative;flex:1;min-width:0}
canvas{display:block;width:100%;height:100%;cursor:grab}
canvas.dragging{cursor:grabbing}
canvas.hover{cursor:pointer}
.overlay-badge{position:absolute;top:10px;left:10px;display:inline-flex;align-items:center;gap:6px;padding:5px 10px;border-radius:999px;border:1px solid var(--cycle);background:color-mix(in srgb,var(--panel) 92%,transparent);color:var(--cycle);font:600 12px/1.2 inherit;cursor:pointer;box-shadow:0 4px 14px rgba(0,0,0,.25);z-index:2}
.overlay-badge:hover,.overlay-badge.active{background:var(--cycle);color:#fff}
.overlay-badge[hidden]{display:none}
.tip{position:absolute;pointer-events:none;padding:4px 8px;border-radius:6px;background:var(--panel);border:1px solid var(--border);font-size:12px;box-shadow:0 6px 18px rgba(0,0,0,.28);display:none;max-width:360px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.hint{position:absolute;left:10px;bottom:8px;font-size:11px;color:var(--muted);background:color-mix(in srgb,var(--panel) 84%,transparent);padding:3px 8px;border-radius:6px;border:1px solid var(--border);pointer-events:none}
aside{width:340px;max-width:42vw;background:var(--panel);border-left:1px solid var(--border);overflow-y:auto;padding:12px;display:flex;flex-direction:column;gap:12px}
.section-title{font-size:11px;font-weight:700;text-transform:uppercase;letter-spacing:.06em;color:var(--muted);margin:0 0 6px}
.kv-grid{display:grid;grid-template-columns:1fr 1fr;gap:6px}
.card{padding:7px 9px;border-radius:7px;background:var(--panel2);border:1px solid var(--border)}
.card .label{font-size:11px;color:var(--muted)}
.card .val{font-size:14px;font-weight:600;margin-top:1px}
.sym-head{display:flex;align-items:flex-start;justify-content:space-between;gap:8px}
.sym-name{font-size:15px;font-weight:700;word-break:break-word}
.mono{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:11.5px;color:var(--muted);word-break:break-all}
.badges{display:flex;flex-wrap:wrap;gap:5px;margin-top:6px}
.badge{padding:2px 7px;border-radius:999px;background:var(--panel2);border:1px solid var(--border);color:var(--text);font-size:11px}
.badge-btn{cursor:pointer;font:11px/1.3 inherit}
.badge-btn:hover{border-color:var(--accent)}
.badge-btn.active{background:var(--accent);border-color:var(--accent);color:#fff}
.badge.route{border-color:var(--route);color:var(--route)}
.badge.cycle{border-color:var(--cycle);color:var(--cycle)}
.badge.unused-priv{border-color:var(--unused);color:var(--unused);font-weight:600}
.badge.unused-exp{border-color:var(--muted);color:var(--muted)}
.badge.gap{border-color:var(--gap);color:var(--gap);font-weight:600}
.badge.layer-api{border-color:var(--api);color:var(--api);font-weight:600}
.badge.layer-schema{border-color:var(--schema);color:var(--schema);font-weight:600}
.badge-btn.layer-api.active{background:var(--api);border-color:var(--api);color:#061217}
.badge-btn.layer-schema.active{background:var(--schema);border-color:var(--schema);color:#0c1406}
.cmd-row{display:flex;align-items:center;gap:6px;padding:5px 7px;border-radius:6px;background:var(--panel2);border:1px solid var(--border);margin-bottom:5px}
.cmd-row code{flex:1;font:11.5px/1.35 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;overflow-x:auto;white-space:nowrap}
.list{display:flex;flex-direction:column;gap:4px}
.item{display:flex;align-items:center;justify-content:space-between;gap:8px;width:100%;text-align:left;padding:6px 8px;border-radius:6px;border:1px solid var(--border);background:var(--panel2);color:var(--text);font:inherit;cursor:pointer}
.item:hover{border-color:var(--accent)}
.item .sub{font-size:11px;color:var(--muted);white-space:nowrap}
.item .title{overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0}
.tag-b{color:var(--bridge);font-weight:600}
.tag-r{color:var(--route);font-weight:600}
.tag-c{color:var(--cycle);font-weight:600}
.tag-u{color:var(--unused);font-weight:600}
.tag-g{color:var(--gap);font-weight:600}
.pill-row{display:flex;flex-wrap:wrap;gap:5px}
.unused-card{padding:7px 8px;border-radius:7px;background:var(--panel2);border:1px solid var(--border);display:flex;flex-direction:column;gap:5px}
.unused-card.active{border-color:var(--unused)}
.unused-head{display:flex;align-items:center;justify-content:space-between;gap:6px;width:100%;padding:0;border:0;background:none;color:var(--text);font:inherit;text-align:left;cursor:pointer}
.unused-head:hover .title{color:var(--accent)}
.unused-head .title{font-weight:600;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0}
.unused-actions{display:flex;flex-wrap:wrap;align-items:center;gap:4px}
@media(max-width:860px){.main{flex-direction:column}aside{width:100%;max-width:none;height:38vh;border-left:0;border-top:1px solid var(--border)}}
</style>
</head>
<body>
<div class="app">
  <header>
    <span class="brand" id="brand"></span>
    <span class="stats" id="stats"></span>
    <span class="spacer"></span>
    <div class="search-wrap">
      <input id="search" type="search" placeholder="Search symbol, route, file (/)..." aria-label="Search symbols and routes">
      <span class="stats" id="matchCount"></span>
    </div>
    <button class="btn bridge" id="bridgeBtn" type="button" aria-pressed="false"></button>
    <button class="btn route" id="routeBtn" type="button" aria-pressed="false"></button>
    <button class="btn cycle" id="cycleBtn" type="button" aria-pressed="false"></button>
    <button class="btn unused" id="unusedBtn" type="button" aria-pressed="false"></button>
    <button class="btn" id="resetBtn" type="button">Reset</button>
    <button class="btn" id="themeBtn" type="button"></button>
  </header>
  <div class="bar" id="commBar"></div>
  <div class="main">
    <div class="stage" id="stage">
      <canvas id="cv"></canvas>
      <button class="overlay-badge" id="cycleOverlay" type="button" aria-pressed="false" hidden></button>
      <div class="tip" id="tip"></div>
      <div class="hint">Drag to pan · Scroll to zoom · Drag nodes · / Search · R Reset · Esc Clear</div>
    </div>
    <aside id="sidebar"></aside>
  </div>
</div>
<script id="justless-graph" type="application/json">__JUSTLESS_JSON__</script>
<script>
(() => {
  const DATA = JSON.parse(document.getElementById('justless-graph').textContent);
  const PALETTE = ['#5b8def','#38bdf8','#34d399','#a78bfa','#f472b6','#fbbf24','#fb7185','#2dd4bf','#818cf8','#a3e635','#f97316','#e879f9'];
  const nodes = DATA.nodes, edges = DATA.edges, comms = DATA.communities, bridges = DATA.bridges, routes = DATA.routes || [], cycles = DATA.cycles || [], unused = DATA.unused || [], sum = DATA.summary;
  const schemaLayers = sum.schema_layers || [];
  const layerOfLang = l => (l === 'OpenAPI' || l === 'GraphQL' || l === 'Protobuf') ? 'api' : (l === 'Prisma' || l === 'SQL') ? 'schema' : null;
  const outEdges = nodes.map(() => []), inEdges = nodes.map(() => []), nbrs = nodes.map(() => new Set());
  const bridgeNodes = new Set(), routeNodes = new Set(), cycleNodes = new Set(), unusedNodes = new Set(), schemaLayerNodes = new Set();
  const unusedTotal = sum.unused || unused.length, unusedPrivateCount = sum.unused_private_count || 0, unusedExportedCount = sum.unused_exported_count || 0;
  let bridgeEdgeCount = 0, routeEdgeCount = 0, cycleEdgeCount = 0;
  for (const n of nodes) {
    if (n.route_role) routeNodes.add(n.id);
    if (n.cycle_scc !== undefined) cycleNodes.add(n.id);
    if (n.unused) unusedNodes.add(n.id);
    if (n.layer) schemaLayerNodes.add(n.id);
  }
  for (const u of unused) {
    if (u.node !== undefined && u.node !== null) unusedNodes.add(u.node);
    else if (u.file_node !== undefined && u.file_node !== null) unusedNodes.add(u.file_node);
  }
  for (const e of edges) {
    outEdges[e.from].push(e); inEdges[e.to].push(e);
    nbrs[e.from].add(e.to); nbrs[e.to].add(e.from);
    if (e.bridge) { bridgeNodes.add(e.from); bridgeNodes.add(e.to); bridgeEdgeCount++; }
    if (e.route) { routeNodes.add(e.from); routeNodes.add(e.to); routeEdgeCount++; }
    if (e.cycle) { cycleNodes.add(e.from); cycleNodes.add(e.to); cycleEdgeCount++; }
  }
  const el = (tag, cls, text) => { const n = document.createElement(tag); if (cls) n.className = cls; if (text !== undefined) n.textContent = text; return n; };
  const shQuote = s => /^[A-Za-z0-9_./:@+-]+$/.test(s) ? s : "'" + s.replace(/'/g, "'\\''") + "'";
  const colorOf = c => c === null || c === undefined ? getCss('--iso') : PALETTE[c % PALETTE.length];
  const getCss = k => getComputedStyle(document.documentElement).getPropertyValue(k).trim();

  const cv = document.getElementById('cv'), ctx = cv.getContext('2d');
  const stage = document.getElementById('stage'), tip = document.getElementById('tip'), cycleOverlay = document.getElementById('cycleOverlay');
  const sidebar = document.getElementById('sidebar'), commBar = document.getElementById('commBar');
  const searchEl = document.getElementById('search'), matchCount = document.getElementById('matchCount');
  const bridgeBtn = document.getElementById('bridgeBtn'), routeBtn = document.getElementById('routeBtn'), cycleBtn = document.getElementById('cycleBtn'), unusedBtn = document.getElementById('unusedBtn');
  const resetBtn = document.getElementById('resetBtn'), themeBtn = document.getElementById('themeBtn');

  document.getElementById('brand').textContent = 'Justless · ' + sum.title;
  const capNote = sum.symbols > sum.shown_nodes ? ' (top ' + sum.shown_nodes + ' shown)' : '';
  const extraStats = (sum.routes ? ' · ' + sum.routes + (sum.routes === 1 ? ' route' : ' routes') : '') + (sum.cycles ? ' · ' + sum.cycles + (sum.cycles === 1 ? ' cycle' : ' cycles') : '') + (unusedTotal ? ' · ' + unusedTotal + ' unused' : '');
  document.getElementById('stats').textContent = sum.files + ' files · ' + sum.symbols + ' symbols' + capNote + ' · ' + sum.links + ' links · ' + sum.communities + ' communities' + extraStats;
  bridgeBtn.textContent = 'Bridges (' + bridgeEdgeCount + ')';
  routeBtn.textContent = 'Routes (' + (sum.routes || routeEdgeCount) + ')';
  const totalCycles = sum.cycles || cycleEdgeCount;
  cycleBtn.textContent = 'Cycles (' + totalCycles + ')';
  if (totalCycles > 0) {
    cycleBtn.classList.add('has-cycles');
    cycleOverlay.hidden = false;
    const cDot = el('span', 'dot'); cDot.style.background = 'currentColor';
    const fNote = sum.cycle_files ? ' · ' + sum.cycle_files + (sum.cycle_files === 1 ? ' file' : ' files') : '';
    cycleOverlay.replaceChildren(cDot, document.createTextNode('Import Cycles: ' + totalCycles + fNote));
    cycleOverlay.title = 'Click to filter and highlight circular import edges';
  } else {
    cycleBtn.classList.add('muted-btn');
    cycleBtn.title = 'No circular imports detected';
  }
  unusedBtn.textContent = 'Unused (' + unusedTotal + ')';
  if (!unusedTotal) { unusedBtn.classList.add('muted-btn'); unusedBtn.title = 'No unreferenced symbols detected'; }

  const state = { selected: DATA.focus, hovered: null, comm: null, layer: null, bridgesOnly: false, routesOnly: false, cyclesOnly: false, unusedOnly: false, unusedTier: 'all', unusedFocusFile: null, query: '', matches: new Set(), theme: 'dark' };
  const cam = { x: 0, y: 0, k: 1 };
  let W = 800, H = 600, dpr = 1;

  // Compute radii and community-clustered initial coordinates.
  const commAnchors = [];
  const C = comms.length, R = C <= 1 ? 0 : Math.max(185, Math.sqrt(Math.max(nodes.length, 1)) * 30);
  for (let i = 0; i < C; i++) {
    const a = (i / C) * Math.PI * 2 - Math.PI / 2;
    commAnchors.push({ x: Math.cos(a) * R, y: Math.sin(a) * R });
  }
  const commIdxCount = comms.map(() => 0);
  let isoIdx = 0;
  for (const n of nodes) {
    n.r = 5.5 + Math.min(15, Math.log1p(n.pr * 6 + (n.in_deg + n.out_deg) * 0.35) * 3.4);
    n.vx = 0; n.vy = 0;
    if (n.comm !== null && n.comm !== undefined && commAnchors[n.comm]) {
      const k = commIdxCount[n.comm]++, a = k * 2.39996323, rad = k === 0 ? 0 : 22 + Math.sqrt(k) * 26;
      n.ax = commAnchors[n.comm].x; n.ay = commAnchors[n.comm].y;
      n.x = n.ax + Math.cos(a) * rad; n.y = n.ay + Math.sin(a) * rad;
    } else {
      const k = isoIdx++, a = k * 2.39996323, rad = R + 125 + (k % 3) * 28;
      n.ax = Math.cos(a) * rad; n.ay = Math.sin(a) * rad;
      n.x = n.ax; n.y = n.ay;
    }
  }

  let alpha = 1, ticks = 0, raf = 0, pinned = null;
  function simTick() {
    const N = nodes.length;
    if (N === 0) return false;
    for (let i = 0; i < N; i++) {
      const a = nodes[i];
      for (let j = i + 1; j < N; j++) {
        const b = nodes[j];
        const dx = b.x - a.x, dy = b.y - a.y, d2 = dx * dx + dy * dy + 420;
        const f = (1900 * alpha) / d2, d = Math.sqrt(d2);
        const fx = (dx / d) * f, fy = (dy / d) * f;
        a.vx -= fx; a.vy -= fy; b.vx += fx; b.vy += fy;
      }
    }
    for (const e of edges) {
      const a = nodes[e.from], b = nodes[e.to];
      const dx = b.x - a.x, dy = b.y - a.y, d = Math.sqrt(dx * dx + dy * dy) || 1;
      const target = e.bridge ? 205 : 72, str = (e.bridge ? 0.015 : 0.055) * alpha;
      const f = (d - target) * str, fx = (dx / d) * f, fy = (dy / d) * f;
      a.vx += fx; a.vy += fy; b.vx -= fx; b.vy -= fy;
    }
    for (const n of nodes) {
      if (n.id === pinned) { n.vx = 0; n.vy = 0; continue; }
      const g = (n.comm === null ? 0.016 : 0.048) * alpha;
      n.vx = (n.vx + (n.ax - n.x) * g) * 0.78;
      n.vy = (n.vy + (n.ay - n.y) * g) * 0.78;
      n.x += Math.max(-24, Math.min(24, n.vx));
      n.y += Math.max(-24, Math.min(24, n.vy));
    }
    alpha *= 0.965; ticks++;
    return alpha >= 0.015 && ticks < 140;
  }
  for (let i = 0; i < 60 && simTick(); i++) {}

  function resize() {
    const r = stage.getBoundingClientRect();
    W = Math.max(1, r.width); H = Math.max(1, r.height);
    dpr = window.devicePixelRatio || 1;
    cv.width = Math.round(W * dpr); cv.height = Math.round(H * dpr);
    draw();
  }
  function fitView(subset) {
    const list = subset && subset.length ? subset : nodes;
    if (!list.length) { cam.x = W / 2; cam.y = H / 2; cam.k = 1; draw(); return; }
    let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
    for (const n of list) { x0 = Math.min(x0, n.x - n.r); y0 = Math.min(y0, n.y - n.r); x1 = Math.max(x1, n.x + n.r); y1 = Math.max(y1, n.y + n.r); }
    const pad = 64, bw = Math.max(80, x1 - x0), bh = Math.max(80, y1 - y0);
    cam.k = Math.max(0.2, Math.min(2.2, Math.min((W - pad * 2) / bw, (H - pad * 2) / bh)));
    cam.x = W / 2 - ((x0 + x1) / 2) * cam.k;
    cam.y = H / 2 - ((y0 + y1) / 2) * cam.k;
    draw();
  }
  function centerOn(id) {
    const n = nodes[id]; if (!n) return;
    cam.k = Math.max(cam.k, 1.05);
    cam.x = W / 2 - n.x * cam.k; cam.y = H / 2 - n.y * cam.k;
    draw();
  }
  function matchesLayer(n) {
    if (state.layer === null) return true;
    return state.layer === '__schema__' ? !!n.layer : n.lang === state.layer;
  }
  function nodeDimmed(n) {
    if (state.comm !== null) {
      const inComm = state.comm === -1 ? n.comm === null : n.comm === state.comm;
      if (!inComm) return true;
    }
    if (state.layer !== null && !matchesLayer(n)) return true;
    if (state.bridgesOnly && !bridgeNodes.has(n.id)) return true;
    if (state.routesOnly && !routeNodes.has(n.id)) return true;
    if (state.cyclesOnly && !cycleNodes.has(n.id)) return true;
    if (state.unusedOnly) {
      if (state.unusedFocusFile) { if (n.file !== state.unusedFocusFile) return true; }
      else if (!unusedNodes.has(n.id)) return true;
    }
    if (state.query && !state.matches.has(n.id)) return true;
    const focus = state.hovered !== null ? state.hovered : state.selected;
    if (focus !== null && n.id !== focus && !nbrs[focus].has(n.id)) return true;
    return false;
  }

  function draw() {
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.fillStyle = getCss('--bg');
    ctx.fillRect(0, 0, W, H);
    if (!nodes.length) {
      ctx.fillStyle = getCss('--muted'); ctx.font = '14px system-ui,sans-serif'; ctx.textAlign = 'center';
      ctx.fillText('No indexed symbols in this repository.', W / 2, H / 2);
      return;
    }
    const textCol = getCss('--text'), mutedCol = getCss('--muted'), bgCol = getCss('--bg');
    const bridgeCol = getCss('--bridge'), routeCol = getCss('--route'), cycleCol = getCss('--cycle'), unusedCol = getCss('--unused');
    const apiCol = getCss('--api'), schemaCol = getCss('--schema');
    const inCol = getCss('--in'), outCol = getCss('--out'), accCol = getCss('--accent');
    const focus = state.hovered !== null ? state.hovered : state.selected;

    ctx.save();
    ctx.translate(cam.x, cam.y);
    ctx.scale(cam.k, cam.k);

    // Subtle community halos and cluster names.
    for (let c = 0; c < comms.length; c++) {
      if (state.comm !== null && state.comm !== c) continue;
      let sx = 0, sy = 0, cnt = 0;
      for (const n of nodes) if (n.comm === c) { sx += n.x; sy += n.y; cnt++; }
      if (!cnt) continue;
      const cx = sx / cnt, cy = sy / cnt;
      let maxD = 36;
      for (const n of nodes) if (n.comm === c) maxD = Math.max(maxD, Math.hypot(n.x - cx, n.y - cy) + n.r + 18);
      ctx.beginPath(); ctx.arc(cx, cy, maxD, 0, Math.PI * 2);
      ctx.fillStyle = colorOf(c) + '12'; ctx.fill();
      ctx.strokeStyle = colorOf(c) + '30'; ctx.lineWidth = 1 / cam.k; ctx.stroke();
      ctx.fillStyle = mutedCol; ctx.font = (11 / Math.sqrt(Math.max(0.5, cam.k))) + 'px system-ui,sans-serif';
      ctx.textAlign = 'center'; ctx.fillText(comms[c].name, cx, cy - maxD - 6 / cam.k);
    }

    // Directed curved edges.
    for (const e of edges) {
      const a = nodes[e.from], b = nodes[e.to];
      const touchesFocus = focus !== null && (e.from === focus || e.to === focus);
      const touchesLayer = state.layer !== null && (matchesLayer(a) || matchesLayer(b));
      const isBridge = e.bridge, isRoute = e.route, isCycle = e.cycle, isSql = e.kind === 'SQL relation';
      const dimmed = state.bridgesOnly ? !isBridge : state.routesOnly ? !isRoute : state.cyclesOnly ? !isCycle : state.unusedOnly ? !touchesFocus : state.layer !== null ? (!touchesLayer && !touchesFocus) : (nodeDimmed(a) && nodeDimmed(b) && !touchesFocus);
      const activeMode = (state.routesOnly && isRoute) || (state.cyclesOnly && isCycle) || (state.bridgesOnly && isBridge) || touchesLayer;
      ctx.save();
      ctx.globalAlpha = touchesFocus || activeMode ? 0.94 : dimmed ? 0.06 : isRoute ? 0.78 : isCycle ? 0.84 : isSql ? 0.72 : isBridge ? 0.62 : 0.28;
      ctx.strokeStyle = (state.cyclesOnly && isCycle) ? cycleCol : (state.routesOnly && isRoute) ? routeCol : touchesFocus ? (isRoute ? routeCol : isCycle ? cycleCol : isSql ? schemaCol : (e.to === focus ? inCol : outCol)) : isRoute ? routeCol : isCycle ? cycleCol : isSql ? schemaCol : isBridge ? bridgeCol : mutedCol;
      ctx.lineWidth = (touchesFocus || activeMode ? 2.2 : (isRoute || isCycle || isSql || (isBridge && e.top_bridge)) ? 1.85 : 1.1) / Math.sqrt(Math.max(0.4, cam.k));
      if (e.possible && !isCycle) ctx.setLineDash([4 / cam.k, 3 / cam.k]);
      const dx = b.x - a.x, dy = b.y - a.y, dist = Math.hypot(dx, dy) || 1;
      const bend = Math.min(24, dist * 0.12);
      const mx = (a.x + b.x) / 2 - (dy / dist) * bend, my = (a.y + b.y) / 2 + (dx / dist) * bend;
      ctx.beginPath(); ctx.moveTo(a.x, a.y); ctx.quadraticCurveTo(mx, my, b.x, b.y); ctx.stroke();
      if (touchesFocus || activeMode || isRoute || isCycle || isSql || cam.k > 0.9) {
        const ang = Math.atan2(b.y - my, b.x - mx), tipX = b.x - Math.cos(ang) * (b.r + 3), tipY = b.y - Math.sin(ang) * (b.r + 3), sz = 5.5 / Math.sqrt(Math.max(0.5, cam.k));
        ctx.setLineDash([]); ctx.fillStyle = ctx.strokeStyle; ctx.beginPath();
        ctx.moveTo(tipX, tipY); ctx.lineTo(tipX - Math.cos(ang - 0.45) * sz, tipY - Math.sin(ang - 0.45) * sz);
        ctx.lineTo(tipX - Math.cos(ang + 0.45) * sz, tipY - Math.sin(ang + 0.45) * sz); ctx.closePath(); ctx.fill();
      }
      if (isRoute && e.route_path && !dimmed && (state.routesOnly || touchesFocus || cam.k > 1.05)) {
        const lx = 0.25 * a.x + 0.5 * mx + 0.25 * b.x, ly = 0.25 * a.y + 0.5 * my + 0.25 * b.y;
        ctx.setLineDash([]);
        ctx.font = '600 ' + (10 / Math.sqrt(Math.max(0.55, cam.k))) + 'px ui-monospace,SFMono-Regular,Menlo,monospace';
        ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
        const rchars = [...e.route_path];
        const rlabel = rchars.length > 30 ? rchars.slice(0, 29).join('') + '…' : e.route_path;
        ctx.lineWidth = 3 / cam.k; ctx.strokeStyle = bgCol; ctx.strokeText(rlabel, lx, ly);
        ctx.fillStyle = routeCol; ctx.fillText(rlabel, lx, ly);
      }
      ctx.restore();
    }

    // Nodes.
    for (const n of nodes) {
      const dim = nodeDimmed(n), sel = n.id === state.selected, hov = n.id === state.hovered, matched = state.matches.has(n.id);
      ctx.save();
      ctx.globalAlpha = dim ? 0.16 : 1;
      ctx.beginPath(); ctx.arc(n.x, n.y, n.r, 0, Math.PI * 2);
      ctx.fillStyle = colorOf(n.comm); ctx.fill();
      ctx.lineWidth = (sel || hov || matched ? 2.4 : 1.1) / cam.k;
      ctx.strokeStyle = sel || matched ? accCol : hov ? textCol : bgCol;
      ctx.stroke();
      if (n.layer && !dim) {
        const lr = n.r + 3.4 / cam.k;
        ctx.strokeStyle = n.layer === 'api' ? apiCol : schemaCol;
        ctx.lineWidth = (state.layer !== null ? 2.2 : 1.5) / cam.k;
        ctx.beginPath();
        if (n.layer === 'api') {
          ctx.moveTo(n.x, n.y - lr); ctx.lineTo(n.x + lr, n.y); ctx.lineTo(n.x, n.y + lr); ctx.lineTo(n.x - lr, n.y); ctx.closePath();
        } else {
          ctx.rect(n.x - lr, n.y - lr, lr * 2, lr * 2);
        }
        ctx.stroke();
      }
      if (n.route_role && n.route_role.includes('handler') && !dim) {
        ctx.beginPath(); ctx.arc(n.x, n.y, n.r + 2.5 / cam.k, 0, Math.PI * 2);
        ctx.strokeStyle = routeCol; ctx.lineWidth = (state.routesOnly ? 2.2 : 1.4) / cam.k; ctx.stroke();
      }
      if (n.cycle_scc !== undefined && !dim) {
        ctx.beginPath(); ctx.arc(n.x, n.y, n.r + 3.2 / cam.k, 0, Math.PI * 2);
        ctx.strokeStyle = cycleCol; ctx.lineWidth = (state.cyclesOnly ? 2.6 : (sel || hov ? 1.8 : 1.35)) / cam.k; ctx.stroke();
      }
      const isUnusedHit = !!n.unused || (state.unusedOnly && (unusedNodes.has(n.id) || (state.unusedFocusFile && n.file === state.unusedFocusFile)));
      if (isUnusedHit && !dim && (state.unusedOnly || sel || hov)) {
        ctx.beginPath(); ctx.arc(n.x, n.y, n.r + 3.2 / cam.k, 0, Math.PI * 2);
        ctx.strokeStyle = unusedCol; ctx.lineWidth = (state.unusedOnly ? 2.4 : 1.5) / cam.k; ctx.stroke();
      }
      if (sel) {
        ctx.beginPath(); ctx.arc(n.x, n.y, n.r + 5 / cam.k, 0, Math.PI * 2);
        ctx.strokeStyle = accCol; ctx.lineWidth = 1.6 / cam.k; ctx.stroke();
      }
      const showLabel = sel || hov || matched || (focus !== null && nbrs[focus].has(n.id)) || (!dim && (n.id < 16 || cam.k > 1.15 || state.layer !== null || (state.routesOnly && routeNodes.has(n.id)) || (state.cyclesOnly && cycleNodes.has(n.id)) || (state.unusedOnly && isUnusedHit)));
      if (showLabel) {
        ctx.font = (sel || hov ? '600 ' : '') + (11.5 / Math.sqrt(Math.max(0.55, cam.k))) + 'px system-ui,sans-serif';
        ctx.textAlign = 'center'; ctx.textBaseline = 'top';
        const chars = [...n.name];
        const label = chars.length > 28 ? chars.slice(0, 27).join('') + '…' : n.name;
        ctx.lineWidth = 3 / cam.k; ctx.strokeStyle = bgCol; ctx.strokeText(label, n.x, n.y + n.r + 3 / cam.k);
        ctx.fillStyle = textCol; ctx.fillText(label, n.x, n.y + n.r + 3 / cam.k);
      }
      ctx.restore();
    }
    ctx.restore();
  }

  function toggleLayer(val) {
    state.layer = state.layer === val ? null : val;
    renderCommBar();
    renderSidebar();
    if (state.layer === null) fitView(nodes);
    else {
      const sub = nodes.filter(matchesLayer);
      fitView(sub.length ? sub : nodes);
    }
  }

  function renderCommBar() {
    commBar.replaceChildren();
    const mk = (label, color, val) => {
      const b = el('button', 'pill' + (state.comm === val ? ' active' : '')); b.type = 'button';
      if (color) { const d = el('span', 'dot'); d.style.background = color; b.appendChild(d); }
      b.appendChild(document.createTextNode(label));
      b.onclick = () => {
        state.comm = state.comm === val ? null : val;
        renderCommBar();
        if (state.comm === null) fitView(nodes);
        else fitView(nodes.filter(n => state.comm === -1 ? n.comm === null : n.comm === state.comm));
      };
      commBar.appendChild(b);
    };
    mk('All (' + nodes.length + ')', null, null);
    for (const c of comms) mk(c.name + ' (' + c.shown + ')', PALETTE[c.id % PALETTE.length], c.id);
    const isoCnt = nodes.filter(n => n.comm === null).length;
    if (isoCnt) mk('Isolated (' + isoCnt + ')', getCss('--iso'), -1);
    if (schemaLayers.length) {
      commBar.appendChild(el('span', 'bar-sep'));
      const allBtn = el('button', 'pill layer-api' + (state.layer === '__schema__' ? ' active' : ''));
      allBtn.type = 'button';
      allBtn.setAttribute('aria-pressed', String(state.layer === '__schema__'));
      allBtn.title = 'Filter all API contract and data schema layers';
      allBtn.textContent = 'API / Schema (' + schemaLayerNodes.size + ')';
      allBtn.onclick = () => toggleLayer('__schema__');
      commBar.appendChild(allBtn);
      for (const sl of schemaLayers) {
        const cls = sl.layer === 'api' ? 'layer-api' : 'layer-schema';
        const b = el('button', 'pill ' + cls + (state.layer === sl.lang ? ' active' : ''));
        b.type = 'button';
        b.setAttribute('aria-pressed', String(state.layer === sl.lang));
        b.title = (sl.layer === 'api' ? 'API layer: ' : 'Schema layer: ') + sl.lang + ' (' + sl.files + (sl.files === 1 ? ' file)' : ' files)');
        const d = el('span', 'dot');
        d.style.background = sl.layer === 'api' ? getCss('--api') : getCss('--schema');
        b.append(d, document.createTextNode(sl.lang + ' (' + (sl.nodes || sl.files) + ')'));
        b.onclick = () => toggleLayer(sl.lang);
        commBar.appendChild(b);
      }
    }
  }

  function copyText(text, btn) {
    const done = () => { const prev = btn.textContent; btn.textContent = 'Copied'; setTimeout(() => { btn.textContent = prev; }, 1100); };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(done).catch(() => fallbackCopy(text, done));
    } else fallbackCopy(text, done);
  }
  function fallbackCopy(text, done) {
    const ta = document.createElement('textarea'); ta.value = text; ta.style.position = 'fixed'; ta.style.opacity = '0';
    document.body.appendChild(ta); ta.select(); try { document.execCommand('copy'); } catch (_) {} document.body.removeChild(ta); done();
  }
  function formatCycleChain(c) {
    if (!c.edges || !c.edges.length) return (c.files || []).join(' → ');
    return c.edges.map(e => e.from + (e.line ? ':' + e.line : '')).join(' → ') + ' → ' + c.edges[0].from;
  }
  function setMode(mode) {
    state.bridgesOnly = mode === 'bridges' && !state.bridgesOnly;
    state.routesOnly = mode === 'routes' && !state.routesOnly;
    state.cyclesOnly = mode === 'cycles' && !state.cyclesOnly;
    state.unusedOnly = mode === 'unused' && !state.unusedOnly;
    state.unusedFocusFile = null;
    if (state.unusedOnly) state.selected = null;
    bridgeBtn.classList.toggle('active', state.bridgesOnly);
    routeBtn.classList.toggle('active', state.routesOnly);
    cycleBtn.classList.toggle('active', state.cyclesOnly);
    cycleOverlay.classList.toggle('active', state.cyclesOnly);
    unusedBtn.classList.toggle('active', state.unusedOnly);
    bridgeBtn.setAttribute('aria-pressed', String(state.bridgesOnly));
    routeBtn.setAttribute('aria-pressed', String(state.routesOnly));
    cycleBtn.setAttribute('aria-pressed', String(state.cyclesOnly));
    cycleOverlay.setAttribute('aria-pressed', String(state.cyclesOnly));
    unusedBtn.setAttribute('aria-pressed', String(state.unusedOnly));
    renderSidebar();
    if (state.routesOnly && routeNodes.size) fitView(nodes.filter(n => routeNodes.has(n.id)));
    else if (state.cyclesOnly && cycleNodes.size) fitView(nodes.filter(n => cycleNodes.has(n.id)));
    else if (state.bridgesOnly && bridgeNodes.size) fitView(nodes.filter(n => bridgeNodes.has(n.id)));
    else if (state.unusedOnly && unusedNodes.size) fitView(nodes.filter(n => unusedNodes.has(n.id)));
    else draw();
  }

  function renderUnusedPanel() {
    const inv = sum.invocation || 'justless';
    const back = el('button', 'btn', '← Overview'); back.type = 'button';
    back.onclick = () => setMode('unused');
    const head = el('div', 'sym-head');
    head.append(el('div', 'sym-name', 'Unused Symbols (' + unusedTotal + ')'), back);
    sidebar.appendChild(head);
    if (!unusedTotal) {
      const empty = el('div', 'card');
      empty.append(el('div', 'val', 'No unreferenced symbols detected'), el('div', 'label', 'Conservative static-graph scan found no unreferenced code symbols.'));
      sidebar.appendChild(empty);
      return;
    }
    const grid = el('div', 'kv-grid');
    const card = (k, v) => { const c = el('div', 'card'); c.append(el('div', 'label', k), el('div', 'val', String(v))); return c; };
    grid.append(card('Private / internal', unusedPrivateCount), card('Exported', unusedExportedCount));
    sidebar.appendChild(grid);
    const tierRow = el('div', 'pill-row');
    const mkTier = (label, val) => {
      const b = el('button', 'pill' + (state.unusedTier === val ? ' active' : ''), label); b.type = 'button';
      b.setAttribute('aria-pressed', String(state.unusedTier === val));
      b.onclick = () => { state.unusedTier = val; renderSidebar(); };
      tierRow.appendChild(b);
    };
    mkTier('All (' + unused.length + ')', 'all');
    mkTier('Private/internal (' + unused.filter(u => u.visibility !== 'exported').length + ')', 'private');
    mkTier('Exported (' + unused.filter(u => u.visibility === 'exported').length + ')', 'exported');
    sidebar.appendChild(tierRow);
    sidebar.appendChild(el('div', 'stats', sum.unused_caveat || 'Static graph only — verify before deleting.'));
    if (unusedTotal > unused.length) {
      const note = el('div', 'stats', 'Showing top ' + unused.length + ' of ' + unusedTotal + ' (private/internal first).');
      const cmd = inv + ' map --unused';
      const row = el('div', 'cmd-row');
      const cp = el('button', 'btn xs', 'Copy'); cp.type = 'button'; cp.onclick = () => copyText(cmd, cp);
      row.append(el('code', '', cmd), cp);
      sidebar.append(note, row);
    }
    const q = state.query;
    const filtered = unused.filter(u => {
      if (state.unusedTier === 'private' && u.visibility === 'exported') return false;
      if (state.unusedTier === 'exported' && u.visibility !== 'exported') return false;
      if (q && !(u.name.toLowerCase().includes(q) || u.file.toLowerCase().includes(q) || u.kind.toLowerCase().includes(q) || u.visibility.toLowerCase().includes(q))) return false;
      return true;
    });
    if (!filtered.length) {
      sidebar.appendChild(el('div', 'stats', 'No unused symbols match the current filter.'));
      return;
    }
    const box = el('div', 'list');
    for (const u of filtered) {
      const hasNode = u.node !== undefined && u.node !== null && !!nodes[u.node];
      const hasFile = !hasNode && u.file_node !== undefined && u.file_node !== null && !!nodes[u.file_node];
      const isActive = state.unusedFocusFile === u.file && hasFile;
      const item = el('div', 'unused-card' + (isActive ? ' active' : ''));
      const focusItem = () => {
        if (hasNode) { state.selected = u.node; renderSidebar(); centerOn(u.node); }
        else if (hasFile) {
          state.unusedFocusFile = state.unusedFocusFile === u.file ? null : u.file;
          renderSidebar();
          const fn = nodes.filter(x => x.file === u.file);
          if (state.unusedFocusFile && fn.length) fitView(fn);
          else draw();
        }
      };
      const hdr = el('button', 'unused-head'); hdr.type = 'button';
      const visCls = u.visibility === 'exported' ? 'badge unused-exp' : 'badge unused-priv';
      hdr.append(el('span', 'title', u.name), el('span', visCls, u.visibility));
      hdr.onclick = focusItem;
      const span = u.file + ':' + u.line + (u.end_line > u.line ? '-' + u.end_line : '') + ' · ' + u.kind;
      const acts = el('div', 'unused-actions');
      if (hasNode) {
        const fb = el('button', 'btn xs', 'Focus node'); fb.type = 'button'; fb.onclick = focusItem;
        acts.appendChild(fb);
      } else if (hasFile) {
        const fb = el('button', 'btn xs', isActive ? 'Clear file' : 'Focus file'); fb.type = 'button'; fb.onclick = focusItem;
        acts.appendChild(fb);
      }
      const qCmd = inv + ' query -- ' + shQuote(u.name);
      const eCmd = inv + ' expand -- ' + shQuote(u.file) + ' L' + u.line + '-' + u.end_line;
      const qb = el('button', 'btn xs', 'Copy query'); qb.type = 'button'; qb.title = qCmd; qb.onclick = () => copyText(qCmd, qb);
      const eb = el('button', 'btn xs', 'Copy expand'); eb.type = 'button'; eb.title = eCmd; eb.onclick = () => copyText(eCmd, eb);
      acts.append(qb, eb);
      item.append(hdr, el('div', 'mono', span), acts);
      box.appendChild(item);
    }
    sidebar.appendChild(box);
  }

  function renderSidebar() {
    sidebar.replaceChildren();
    if (state.selected !== null && nodes[state.selected]) {
      const n = nodes[state.selected];
      const back = el('button', 'btn', state.unusedOnly ? '← Unused' : '← Overview'); back.type = 'button';
      back.onclick = () => { state.selected = null; renderSidebar(); draw(); };
      const head = el('div', 'sym-head');
      head.append(el('div', 'sym-name', n.name), back);
      sidebar.appendChild(head);
      sidebar.appendChild(el('div', 'mono', n.qualified));
      sidebar.appendChild(el('div', 'mono', n.file + ':' + n.start + (n.end > n.start ? '-' + n.end : '')));

      const badges = el('div', 'badges');
      badges.append(el('span', 'badge', n.kind));
      if (n.layer === 'api') badges.append(el('span', 'badge layer-api', 'API · ' + n.lang));
      else if (n.layer === 'schema') badges.append(el('span', 'badge layer-schema', 'Schema · ' + n.lang));
      else badges.append(el('span', 'badge', n.lang));
      if (n.route_role) badges.append(el('span', 'badge route', 'HTTP ' + n.route_role));
      if (n.cycle_scc !== undefined) badges.append(el('span', 'badge cycle', 'import cycle'));
      if (n.unused) badges.append(el('span', 'badge ' + (n.unused === 'exported' ? 'unused-exp' : 'unused-priv'), 'unused · ' + n.unused));
      if (n.comm !== null && comms[n.comm]) {
        const cb = el('button', 'pill', ''); cb.type = 'button';
        const d = el('span', 'dot'); d.style.background = PALETTE[n.comm % PALETTE.length];
        cb.append(d, document.createTextNode(comms[n.comm].name));
        cb.onclick = () => { state.comm = n.comm; renderCommBar(); fitView(nodes.filter(x => x.comm === n.comm)); };
        badges.appendChild(cb);
      }
      sidebar.appendChild(badges);

      const grid = el('div', 'kv-grid');
      const card = (k, v) => { const c = el('div', 'card'); c.append(el('div', 'label', k), el('div', 'val', String(v))); return c; };
      grid.append(card('PageRank', n.pr.toFixed(3)), card('Degree (in / out)', n.in_deg + ' / ' + n.out_deg), card('Caller files', n.caller_files), card('Caller areas', n.caller_areas));
      sidebar.appendChild(grid);

      const outRouteEdges = outEdges[n.id].filter(e => e.route);
      if ((n.routes && n.routes.length) || outRouteEdges.length) {
        const rSec = el('div');
        rSec.appendChild(el('div', 'section-title', 'HTTP Routes'));
        const rList = el('div', 'list');
        if (n.routes && n.routes.length) {
          const callers = inEdges[n.id].filter(e => e.route).map(e => nodes[e.from]);
          const callerSummary = callers.length ? callers.map(c => c.lang).filter((v, i, a) => a.indexOf(v) === i).join('/') + ' → ' + n.lang : 'handler · ' + n.lang;
          for (const path of n.routes) {
            const item = el('div', 'item');
            item.append(el('span', 'title mono', path), el('span', 'sub tag-r', callerSummary));
            rList.appendChild(item);
          }
        }
        for (const e of outRouteEdges) {
          const target = nodes[e.to];
          const b = el('button', 'item'); b.type = 'button';
          b.append(el('span', 'title mono', e.route_path || target.name), el('span', 'sub tag-r', n.lang + ' → ' + target.lang));
          b.onclick = () => { state.selected = target.id; renderSidebar(); centerOn(target.id); };
          rList.appendChild(b);
        }
        rSec.appendChild(rList);
        sidebar.appendChild(rSec);
      }

      if (n.cycle_scc !== undefined) {
        const myCycles = cycles.filter(c => (c.files || []).includes(n.file));
        const cSec = el('div');
        cSec.appendChild(el('div', 'section-title', 'Import Cycles (' + myCycles.length + ')'));
        const cList = el('div', 'list');
        for (const c of myCycles.slice(0, 6)) {
          const b = el('button', 'item'); b.type = 'button';
          b.append(el('span', 'title mono', formatCycleChain(c)), el('span', 'sub tag-c', c.length + ' files'));
          b.onclick = () => {
            if (!state.cyclesOnly) setMode('cycles');
            const set = new Set(c.files || []);
            fitView(nodes.filter(x => set.has(x.file)));
          };
          cList.appendChild(b);
        }
        if (!myCycles.length) cSec.appendChild(el('div', 'stats', 'Member of circular import SCC'));
        else cSec.appendChild(cList);
        sidebar.appendChild(cSec);
      }

      const cmdSec = el('div');
      cmdSec.appendChild(el('div', 'section-title', 'Justless commands'));
      const inv = sum.invocation || 'justless';
      const cmds = [
        inv + ' query -- ' + shQuote(n.name),
        inv + ' map --explain=' + shQuote(n.name),
        inv + ' expand -- ' + shQuote(n.file) + ' L' + n.start + '-' + n.end,
      ];
      if (n.routes && n.routes.length) cmds.push(inv + ' lookup --graph -- ' + shQuote(n.routes[0]));
      if (n.cycle_scc !== undefined) cmds.push(inv + ' map --cycles');
      if (n.unused) cmds.push(inv + ' map --unused');
      for (const cmd of cmds) {
        const row = el('div', 'cmd-row');
        const code = el('code', '', cmd);
        const btn = el('button', 'btn', 'Copy'); btn.type = 'button'; btn.onclick = () => copyText(cmd, btn);
        row.append(code, btn); cmdSec.appendChild(row);
      }
      sidebar.appendChild(cmdSec);

      const addRelList = (title, list, isIn, total) => {
        const sec = el('div');
        const extra = total > list.length ? ' (+' + (total - list.length) + ' outside view)' : '';
        sec.appendChild(el('div', 'section-title', title + ' (' + list.length + ')' + extra));
        if (!list.length) { sec.appendChild(el('div', 'stats', 'None in view')); }
        else {
          const box = el('div', 'list');
          const sorted = [...list].sort((a, b) => (b.route - a.route) || (b.cycle - a.cycle) || (b.bridge - a.bridge) || (nodes[isIn ? b.from : b.to].pr - nodes[isIn ? a.from : a.to].pr));
          for (const e of sorted) {
            const other = nodes[isIn ? e.from : e.to];
            const b = el('button', 'item'); b.type = 'button';
            const subCls = e.route ? 'sub tag-r' : e.cycle ? 'sub tag-c' : e.bridge ? 'sub tag-b' : 'sub';
            const subText = e.route ? (e.route_path ? 'HTTP ' + e.route_path : 'HTTP route') : e.cycle ? (e.kind + ' · cycle') : (e.kind + (e.bridge ? ' · bridge' : ''));
            b.append(el('span', 'title', other.name), el('span', subCls, subText));
            b.onclick = () => { state.selected = other.id; renderSidebar(); centerOn(other.id); };
            box.appendChild(b);
          }
          sec.appendChild(box);
        }
        sidebar.appendChild(sec);
      };
      addRelList('Incoming callers', inEdges[n.id], true, n.in_deg);
      addRelList('Outgoing callees', outEdges[n.id], false, n.out_deg);
      return;
    }
    if (state.unusedOnly) { renderUnusedPanel(); return; }

    const grid = el('div', 'kv-grid');
    const card = (k, v) => { const c = el('div', 'card'); c.append(el('div', 'label', k), el('div', 'val', String(v))); return c; };
    grid.append(card('Files', sum.files), card('Symbols', sum.symbols), card('Links', sum.links), card('Bridges', sum.bridges));
    if (sum.routes || sum.cycles) {
      grid.append(card('HTTP Routes', sum.routes || 0), card('Import Cycles', sum.cycles || 0));
    }
    if (unusedTotal) {
      grid.append(card('Unused (priv / exp)', unusedPrivateCount + ' / ' + unusedExportedCount));
    }
    sidebar.appendChild(grid);

    if (sum.languages && sum.languages.length) {
      const sec = el('div'); sec.appendChild(el('div', 'section-title', schemaLayers.length ? 'Languages & Layers' : 'Languages'));
      const row = el('div', 'badges');
      for (const [lang, cnt] of sum.languages.slice(0, 12)) {
        const layer = layerOfLang(lang);
        const cls = 'badge badge-btn' + (layer === 'api' ? ' layer-api' : layer === 'schema' ? ' layer-schema' : '') + (state.layer === lang ? ' active' : '');
        const tag = layer === 'api' ? lang + ' · API · ' + cnt : layer === 'schema' ? lang + ' · Schema · ' + cnt : lang + ' · ' + cnt;
        const b = el('button', cls, tag); b.type = 'button';
        b.setAttribute('aria-pressed', String(state.layer === lang));
        b.onclick = () => toggleLayer(lang);
        row.appendChild(b);
      }
      sec.appendChild(row); sidebar.appendChild(sec);
    }

    if (routes.length) {
      const sec = el('div'); sec.appendChild(el('div', 'section-title', 'HTTP Routes (' + routes.length + ')'));
      const box = el('div', 'list');
      for (const r of routes.slice(0, 16)) {
        const h = nodes[r.handler];
        if (!h) continue;
        const b = el('button', 'item'); b.type = 'button';
        const langs = r.caller_langs && r.caller_langs.length ? r.caller_langs.join('/') + ' → ' + r.handler_lang : r.handler_lang;
        b.append(el('span', 'title mono', r.path + ' · ' + h.name), el('span', 'sub tag-r', langs));
        b.onclick = () => { state.selected = h.id; renderSidebar(); centerOn(h.id); };
        box.appendChild(b);
      }
      sec.appendChild(box); sidebar.appendChild(sec);
    }

    if (cycles.length) {
      const sec = el('div'); sec.appendChild(el('div', 'section-title', 'Import Cycles (' + cycles.length + ')'));
      const box = el('div', 'list');
      for (const c of cycles.slice(0, 12)) {
        const b = el('button', 'item'); b.type = 'button';
        b.append(el('span', 'title mono', formatCycleChain(c)), el('span', 'sub tag-c', c.length + (c.length === 1 ? ' file' : ' files')));
        b.onclick = () => {
          if (!state.cyclesOnly) setMode('cycles');
          const set = new Set(c.files || []);
          fitView(nodes.filter(x => set.has(x.file)));
        };
        box.appendChild(b);
      }
      sec.appendChild(box); sidebar.appendChild(sec);
    }

    if (unused.length) {
      const sec = el('div'); sec.appendChild(el('div', 'section-title', 'Unused Symbols (' + unusedTotal + ')'));
      const box = el('div', 'list');
      for (const u of unused.slice(0, 8)) {
        const b = el('button', 'item'); b.type = 'button';
        const subCls = u.visibility === 'exported' ? 'sub' : 'sub tag-u';
        b.append(el('span', 'title', u.name), el('span', subCls, u.visibility + ' · ' + u.file + ':' + u.line));
        b.onclick = () => {
          if (u.node !== undefined && u.node !== null && nodes[u.node]) {
            state.selected = u.node; renderSidebar(); centerOn(u.node);
          } else setMode('unused');
        };
        box.appendChild(b);
      }
      const moreBtn = el('button', 'btn', 'Inspect all ' + unusedTotal + ' unused →'); moreBtn.type = 'button';
      moreBtn.onclick = () => setMode('unused');
      box.appendChild(moreBtn);
      sec.appendChild(box); sidebar.appendChild(sec);
    }

    if (nodes.length) {
      const sec = el('div'); sec.appendChild(el('div', 'section-title', 'Top Hubs'));
      const box = el('div', 'list');
      for (const n of nodes.slice(0, 12)) {
        const b = el('button', 'item'); b.type = 'button';
        b.append(el('span', 'title', n.name), el('span', 'sub', 'in ' + n.in_deg + ' · out ' + n.out_deg));
        b.onclick = () => { state.selected = n.id; renderSidebar(); centerOn(n.id); };
        box.appendChild(b);
      }
      sec.appendChild(box); sidebar.appendChild(sec);
    }

    if (bridges.length) {
      const sec = el('div'); sec.appendChild(el('div', 'section-title', 'Cross-community Bridges'));
      const box = el('div', 'list');
      for (const br of bridges.slice(0, 12)) {
        const a = nodes[br.from], bNode = nodes[br.to];
        if (!a || !bNode) continue;
        const btn = el('button', 'item'); btn.type = 'button';
        btn.append(el('span', 'title', a.name + ' → ' + bNode.name), el('span', 'sub tag-b', br.kind));
        btn.onclick = () => { state.selected = a.id; renderSidebar(); centerOn(a.id); };
        box.appendChild(btn);
      }
      sec.appendChild(box); sidebar.appendChild(sec);
    }
  }

  function screenToWorld(sx, sy) { return { x: (sx - cam.x) / cam.k, y: (sy - cam.y) / cam.k }; }
  function hitTest(sx, sy) {
    const p = screenToWorld(sx, sy);
    for (let i = nodes.length - 1; i >= 0; i--) {
      const n = nodes[i], hit = Math.max(n.r + 4, 10 / cam.k);
      if (Math.hypot(n.x - p.x, n.y - p.y) <= hit) return n;
    }
    return null;
  }

  let dragMode = null, dragNode = null, dragStart = null, moved = false;
  cv.addEventListener('pointerdown', e => {
    const r = cv.getBoundingClientRect(), sx = e.clientX - r.left, sy = e.clientY - r.top;
    const hit = hitTest(sx, sy);
    dragStart = { x: e.clientX, y: e.clientY, cx: cam.x, cy: cam.y }; moved = false;
    if (hit) { dragMode = 'node'; dragNode = hit; pinned = hit.id; }
    else { dragMode = 'pan'; cv.classList.add('dragging'); }
    cv.setPointerCapture(e.pointerId);
  });
  cv.addEventListener('pointermove', e => {
    const r = cv.getBoundingClientRect(), sx = e.clientX - r.left, sy = e.clientY - r.top;
    if (dragMode) {
      if (Math.hypot(e.clientX - dragStart.x, e.clientY - dragStart.y) > 4) moved = true;
      if (dragMode === 'pan') { cam.x = dragStart.cx + (e.clientX - dragStart.x); cam.y = dragStart.cy + (e.clientY - dragStart.y); draw(); }
      else if (dragMode === 'node' && dragNode) { const p = screenToWorld(sx, sy); dragNode.x = p.x; dragNode.y = p.y; draw(); }
      return;
    }
    const hit = hitTest(sx, sy);
    const next = hit ? hit.id : null;
    cv.classList.toggle('hover', !!hit);
    if (hit) {
      tip.style.display = 'block';
      tip.style.left = Math.min(W - 220, sx + 14) + 'px';
      tip.style.top = Math.max(8, sy - 28) + 'px';
      const extra = (hit.layer ? ' · ' + (hit.layer === 'api' ? 'API' : 'Schema') + ' (' + hit.lang + ')' : '') + (hit.routes && hit.routes.length ? ' · ' + hit.routes[0] : '') + (hit.cycle_scc !== undefined ? ' · cycle' : '') + (hit.unused ? ' · unused (' + hit.unused + ')' : '') + (hit.coverage_gap ? ' · 0 tests' : '');
      tip.textContent = hit.name + ' [' + hit.kind + '] · ' + hit.file + ':' + hit.start + extra;
    } else tip.style.display = 'none';
    if (next !== state.hovered) { state.hovered = next; draw(); }
  });
  cv.addEventListener('pointerup', e => {
    if (dragMode && !moved) {
      state.selected = dragMode === 'node' && dragNode ? dragNode.id : null;
      renderSidebar(); draw();
    }
    dragMode = null; dragNode = null; pinned = null; cv.classList.remove('dragging');
    try { cv.releasePointerCapture(e.pointerId); } catch (_) {}
  });
  cv.addEventListener('dblclick', e => {
    const r = cv.getBoundingClientRect(), hit = hitTest(e.clientX - r.left, e.clientY - r.top);
    if (hit) { state.selected = hit.id; renderSidebar(); centerOn(hit.id); }
  });
  cv.addEventListener('wheel', e => {
    e.preventDefault();
    const r = cv.getBoundingClientRect(), sx = e.clientX - r.left, sy = e.clientY - r.top;
    const factor = e.deltaY < 0 ? 1.14 : 1 / 1.14;
    const nk = Math.max(0.15, Math.min(6, cam.k * factor));
    cam.x = sx - ((sx - cam.x) / cam.k) * nk;
    cam.y = sy - ((sy - cam.y) / cam.k) * nk;
    cam.k = nk; draw();
  }, { passive: false });

  searchEl.addEventListener('input', () => {
    const q = searchEl.value.trim().toLowerCase();
    state.query = q; state.matches.clear();
    if (q) {
      for (const n of nodes) {
        const routeMatch = (n.routes && n.routes.some(p => p.toLowerCase().includes(q))) || outEdges[n.id].some(e => e.route_path && e.route_path.toLowerCase().includes(q));
        const layerMatch = n.layer && n.layer.includes(q);
        if (routeMatch || layerMatch || n.name.toLowerCase().includes(q) || n.qualified.toLowerCase().includes(q) || n.file.toLowerCase().includes(q) || n.kind.toLowerCase().includes(q) || n.lang.toLowerCase().includes(q)) {
          state.matches.add(n.id);
        }
      }
      matchCount.textContent = state.matches.size + ' match' + (state.matches.size === 1 ? '' : 'es');
    } else matchCount.textContent = '';
    if (state.unusedOnly && state.selected === null) renderSidebar();
    draw();
  });
  searchEl.addEventListener('keydown', e => {
    if (e.key === 'Enter' && state.matches.size) {
      const first = [...state.matches][0];
      state.selected = first; renderSidebar(); centerOn(first);
    }
  });
  bridgeBtn.onclick = () => setMode('bridges');
  routeBtn.onclick = () => setMode('routes');
  cycleBtn.onclick = () => setMode('cycles');
  cycleOverlay.onclick = () => setMode('cycles');
  unusedBtn.onclick = () => setMode('unused');
  resetBtn.onclick = () => { state.comm = null; state.layer = null; state.bridgesOnly = false; state.routesOnly = false; state.cyclesOnly = false; state.unusedOnly = false; state.unusedTier = 'all'; state.unusedFocusFile = null; state.query = ''; state.matches.clear(); searchEl.value = ''; matchCount.textContent = ''; for (const b of [bridgeBtn, routeBtn, cycleBtn, cycleOverlay, unusedBtn]) { b.classList.remove('active'); b.setAttribute('aria-pressed', 'false'); } renderCommBar(); renderSidebar(); fitView(nodes); };
  const setTheme = t => { state.theme = t; document.documentElement.dataset.theme = t; themeBtn.textContent = t === 'dark' ? 'Light' : 'Dark'; renderCommBar(); draw(); };
  themeBtn.onclick = () => setTheme(state.theme === 'dark' ? 'light' : 'dark');

  window.addEventListener('keydown', e => {
    if (e.metaKey || e.ctrlKey || e.altKey) return;
    const active = document.activeElement;
    const typing = active === searchEl || (active && (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA' || active.tagName === 'SELECT' || active.isContentEditable));
    if (e.key === '/' && !typing) { e.preventDefault(); searchEl.focus(); searchEl.select(); }
    else if (e.key === 'Escape') {
      let cleared = false;
      if (searchEl.value) { searchEl.value = ''; searchEl.dispatchEvent(new Event('input')); cleared = true; }
      if (state.unusedFocusFile) { state.unusedFocusFile = null; renderSidebar(); draw(); cleared = true; }
      if (state.selected !== null) { state.selected = null; renderSidebar(); draw(); cleared = true; }
      if (!cleared && (state.bridgesOnly || state.routesOnly || state.cyclesOnly || state.unusedOnly || state.comm !== null || state.layer !== null || state.role || state.gapsOnly)) resetBtn.click();
      searchEl.blur();
    } else if ((e.key === 'r' || e.key === 'R') && !typing) resetBtn.click();
  });
  window.addEventListener('resize', resize);

  const initTheme = window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark';
  setTheme(initTheme);
  resize();
  fitView(nodes);
  renderSidebar();
  if (state.selected !== null && nodes[state.selected]) centerOn(state.selected);
  (function settle() { if (simTick()) { draw(); raf = requestAnimationFrame(settle); } else { draw(); cancelAnimationFrame(raf); } })();
})();
</script>
</body>
</html>
"##;

/// The line of the page script before which `--changed` adds [`HTML_CHANGED_SCRIPT`].
const HTML_CHANGED_ANCHOR: &str = "  const initTheme = window.matchMedia";

/// What `--changed` adds to the page script: node roles in the legend, which
/// filter the graph like communities, a ring in each role's color, the role of
/// the selected node and a list of the changed symbols. It wraps the functions
/// the page already calls by name, so every redraw and reset goes through it.
const HTML_CHANGED_SCRIPT: &str = r##"  const ROLE_PILLS = [['changed', 'Changed', '#ef4444'], ['impacted', 'Impacted', '#f59e0b'], ['context', 'Context', '#94a3b8']];
  const roleColor = Object.fromEntries(ROLE_PILLS.map(r => [r[0], r[2]]));
  const changes = sum.changes;
  const gapNodes = nodes.filter(n => n.coverage_gap);
  const gapCount = changes.coverage_gaps || gapNodes.length;
  state.role = null;
  state.gapsOnly = false;
  const overviewBar = renderCommBar, overviewDimmed = nodeDimmed, overviewDraw = draw, overviewSidebar = renderSidebar, overviewReset = resetBtn.onclick;
  renderCommBar = () => {
    overviewBar();
    const pills = [el('span', 'stats', 'Changes against ' + changes.against + ' · ' + changes.files + (changes.files === 1 ? ' file' : ' files'))];
    for (const [role, label, color] of ROLE_PILLS) {
      const b = el('button', 'pill' + (state.role === role ? ' active' : '')); b.type = 'button';
      b.setAttribute('aria-pressed', String(state.role === role));
      const d = el('span', 'dot'); d.style.background = color;
      b.append(d, document.createTextNode(label + ' (' + nodes.filter(n => n.role === role).length + ')'));
      b.onclick = () => {
        state.gapsOnly = false;
        state.role = state.role === role ? null : role;
        renderCommBar();
        fitView(state.role === null ? nodes : nodes.filter(n => n.role === state.role));
      };
      pills.push(b);
    }
    if (gapCount > 0) {
      const gb = el('button', 'pill' + (state.gapsOnly ? ' active' : '')); gb.type = 'button';
      gb.setAttribute('aria-pressed', String(state.gapsOnly));
      const gd = el('span', 'dot'); gd.style.background = getCss('--gap');
      gb.append(gd, document.createTextNode('Coverage gaps (' + gapCount + ')'));
      gb.onclick = () => {
        state.role = null;
        state.gapsOnly = !state.gapsOnly;
        renderCommBar();
        fitView(state.gapsOnly && gapNodes.length ? gapNodes : nodes);
      };
      pills.push(gb);
    }
    commBar.prepend(...pills);
  };
  nodeDimmed = n => (state.gapsOnly && !n.coverage_gap) || (state.role !== null && n.role !== state.role) || overviewDimmed(n);
  draw = () => {
    if (!nodes.length) {
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.fillStyle = getCss('--bg'); ctx.fillRect(0, 0, W, H);
      ctx.fillStyle = getCss('--muted'); ctx.font = '14px system-ui,sans-serif'; ctx.textAlign = 'center';
      ctx.fillText(changes.note || 'No changed symbols to show.', W / 2, H / 2);
      return;
    }
    overviewDraw();
    const gapCol = getCss('--gap');
    ctx.save(); ctx.translate(cam.x, cam.y); ctx.scale(cam.k, cam.k);
    for (const n of nodes) {
      ctx.globalAlpha = nodeDimmed(n) ? 0.16 : 1;
      ctx.beginPath(); ctx.arc(n.x, n.y, n.r + 3.5 / cam.k, 0, Math.PI * 2);
      ctx.strokeStyle = roleColor[n.role] || getCss('--iso');
      ctx.lineWidth = (n.role === 'changed' ? 2.8 : 1.6) / cam.k; ctx.stroke();
      if (n.coverage_gap) {
        ctx.save();
        ctx.setLineDash([4 / cam.k, 3 / cam.k]);
        ctx.beginPath(); ctx.arc(n.x, n.y, n.r + 6.8 / cam.k, 0, Math.PI * 2);
        ctx.strokeStyle = gapCol;
        ctx.lineWidth = (state.gapsOnly ? 2.6 : 1.9) / cam.k; ctx.stroke();
        ctx.restore();
      }
    }
    ctx.restore();
  };
  renderSidebar = () => {
    overviewSidebar();
    const n = state.selected !== null ? nodes[state.selected] : null;
    if (n) {
      const badges = sidebar.querySelector('.badges');
      if (badges) {
        if (n.coverage_gap) badges.prepend(el('span', 'badge gap', 'coverage gap · 0 tests'));
        badges.prepend(el('span', 'badge', n.role));
      }
      return;
    }
    if (state.unusedOnly) return;
    const sec = el('div');
    sec.appendChild(el('div', 'section-title', 'Changed symbols'));
    const changed = nodes.filter(m => m.role === 'changed');
    if (!changed.length) sec.appendChild(el('div', 'stats', changes.note || 'None in view'));
    const box = el('div', 'list');
    for (const m of changed.slice(0, 24)) {
      const b = el('button', 'item'); b.type = 'button';
      const subCls = m.coverage_gap ? 'sub tag-g' : 'sub';
      const subText = m.coverage_gap ? '0 tests · ' + m.file + ':' + m.start : m.file + ':' + m.start;
      b.append(el('span', 'title', m.name), el('span', subCls, subText));
      b.onclick = () => { state.selected = m.id; renderSidebar(); centerOn(m.id); };
      box.appendChild(b);
    }
    sec.appendChild(box);
    sidebar.prepend(sec);
    if (gapCount > 0) {
      const gSec = el('div');
      gSec.appendChild(el('div', 'section-title', 'Coverage gaps (' + gapCount + ')'));
      if (!gapNodes.length) {
        gSec.appendChild(el('div', 'stats', 'Outside top ' + nodes.length + ' shown nodes.'));
      } else {
        const gBox = el('div', 'list');
        for (const m of gapNodes.slice(0, 24)) {
          const b = el('button', 'item'); b.type = 'button';
          b.append(el('span', 'title', m.name), el('span', 'sub tag-g', '0 tests · ' + m.file + ':' + m.start));
          b.onclick = () => { state.selected = m.id; renderSidebar(); centerOn(m.id); };
          gBox.appendChild(b);
        }
        if (gapCount > Math.min(24, gapNodes.length)) {
          gBox.appendChild(el('div', 'stats', 'Showing ' + Math.min(24, gapNodes.length) + ' of ' + gapCount + ' coverage gaps'));
        }
        gSec.appendChild(gBox);
      }
      sidebar.prepend(gSec);
    }
  };
  resetBtn.onclick = () => { state.role = null; state.gapsOnly = false; overviewReset(); };
"##;

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn write_repo(files: &[(&str, &str)]) -> (TempDir, Index) {
        let dir = TempDir::new().unwrap();
        for (rel, content) in files {
            let path = dir.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, content).unwrap();
        }
        let ws = Workspace::discover(Some(dir.path())).unwrap();
        let index = Index::open(&ws).unwrap();
        (dir, index)
    }

    fn render_map(index: &Index, budget: usize) -> String {
        let (header, sections, order, _) = build(index, budget);
        let footer = ["Next: justless expand FILE NAME, query NAME or affected NAME".to_owned()];
        let shown = fit(&header, &sections, &footer, order, Fill::RoundRobin, budget);
        let mut report = Report::new(budget);
        render(&header, &sections, &footer, &shown, &mut |line| {
            report.line(line)
        });
        report.into_string()
    }

    fn render_explain(index: &Index, symbol: &str, budget: usize) -> String {
        let id = index.select(symbol).unwrap();
        let (header, sections, _, module_info) = build_explain(index, id, budget);
        let def = &index.definitions[id];
        let footer = [match module_info.as_ref() {
            Some(info) => format!(
                "Next: justless read {} --outline, query {} or affected {}",
                shell_path(&info.root_file),
                name(def),
                name(def),
            ),
            None => format!(
                "Next: justless expand {} L{}-{}, query {} or affected {}",
                shell_path(&def.location.file),
                def.location.start,
                def.location.end,
                name(def),
                name(def),
            ),
        }];
        let shown = fit(
            &header,
            &sections,
            &footer,
            &EXPLAIN_ORDER,
            Fill::RoundRobin,
            budget,
        );
        let mut report = Report::new(budget);
        render(&header, &sections, &footer, &shown, &mut |line| {
            report.line(line)
        });
        report.into_string()
    }

    fn hub_names(index: &Index, budget: usize) -> Vec<String> {
        let (_, sections, _, _) = build(index, budget);
        let hubs = sections.iter().find(|s| s.key == "hubs").unwrap();
        hubs.values
            .iter()
            .map(|v| v["name"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn weighted_centrality_ranks_cross_area_hub_above_single_file_utility() {
        // One noisy report file calls `fmt_cents` from 50 leaf functions, while
        // `domain::Order` is used across 3 distinct production areas (api, billing,
        // storage), and `orchestrate` has high outgoing degree (in 1, out 12).
        let mut report_src = String::from("from util.fmt import fmt_cents\n");
        for i in 0..50 {
            report_src.push_str(&format!(
                "def render_col_{i:02}(n):\n    return fmt_cents(n)\n"
            ));
        }
        let mut god_src = String::from("from domain.order import Order\n");
        for i in 0..12 {
            god_src.push_str(&format!("def step_{i:02}():\n    return {i}\n"));
        }
        god_src.push_str("def orchestrate():\n    Order()\n");
        for i in 0..12 {
            god_src.push_str(&format!("    step_{i:02}()\n"));
        }

        let (_dir, index) = write_repo(&[
            ("util/fmt.py", "def fmt_cents(n):\n    return str(n)\n"),
            ("reports/render.py", &report_src),
            ("domain/order.py", "class Order:\n    pass\n"),
            (
                "api/orders.py",
                "from domain.order import Order\ndef create_order():\n    return Order()\n",
            ),
            (
                "billing/charge.py",
                "from domain.order import Order\nfrom api.orders import create_order\ndef bill_order():\n    create_order()\n    return Order()\n",
            ),
            (
                "storage/repo.py",
                "from domain.order import Order\nfrom billing.charge import bill_order\ndef save_order():\n    bill_order()\n    return Order()\n",
            ),
            ("worker/job.py", &god_src),
            (
                "cli/main.py",
                "from worker.job import orchestrate\nfrom storage.repo import save_order\ndef main():\n    orchestrate()\n    save_order()\n",
            ),
        ]);

        let names = hub_names(&index, 2400);
        let pos_order = names
            .iter()
            .position(|n| n == "Order")
            .expect("Order must appear in hubs");
        let pos_util = names
            .iter()
            .position(|n| n == "fmt_cents")
            .expect("fmt_cents must appear in hubs");
        let pos_god = names
            .iter()
            .position(|n| n == "orchestrate")
            .expect("orchestrate must appear in hubs");
        assert!(
            pos_order < pos_util,
            "cross-area hub Order (#{pos_order}) should outrank 50-caller single-file utility fmt_cents (#{pos_util}): {names:?}"
        );
        assert!(
            pos_order < pos_god,
            "cross-area hub Order (#{pos_order}) should outrank high-out-degree orchestrate (#{pos_god}): {names:?}"
        );
    }

    #[test]
    fn weighted_centrality_propagates_authority_through_hubs() {
        // `core_target` and `leaf_target` both have exactly 2 callers in the same
        // area (`svc/`), each from 2 distinct files. `core_target`'s callers are
        // themselves important hubs referenced across 3 other areas; `leaf_target`'s
        // callers are unreferenced leaves.
        let (_dir, index) = write_repo(&[
            (
                "svc/targets.py",
                "def core_target():\n    return 1\ndef leaf_target():\n    return 2\n",
            ),
            (
                "svc/hub_a.py",
                "from svc.targets import core_target\ndef hub_a():\n    return core_target()\n",
            ),
            (
                "svc/hub_b.py",
                "from svc.targets import core_target\ndef hub_b():\n    return core_target()\n",
            ),
            (
                "svc/leaf_a.py",
                "from svc.targets import leaf_target\ndef leaf_a():\n    return leaf_target()\n",
            ),
            (
                "svc/leaf_b.py",
                "from svc.targets import leaf_target\ndef leaf_b():\n    return leaf_target()\n",
            ),
            (
                "api/routes.py",
                "from svc.hub_a import hub_a\nfrom svc.hub_b import hub_b\ndef route():\n    return hub_a() + hub_b()\n",
            ),
            (
                "jobs/sync.py",
                "from svc.hub_a import hub_a\nfrom svc.hub_b import hub_b\ndef sync():\n    return hub_a() + hub_b()\n",
            ),
            (
                "cli/cmd.py",
                "from svc.hub_a import hub_a\nfrom svc.hub_b import hub_b\ndef main():\n    return hub_a() + hub_b()\n",
            ),
        ]);

        let names = hub_names(&index, 2400);
        let pos_core = names
            .iter()
            .position(|n| n == "core_target")
            .expect("core_target must appear in hubs");
        let pos_leaf = names
            .iter()
            .position(|n| n == "leaf_target")
            .expect("leaf_target must appear in hubs");
        assert!(
            pos_core < pos_leaf,
            "hub-referenced core_target (#{pos_core}) must outrank leaf-referenced leaf_target (#{pos_leaf}): {names:?}"
        );
    }

    #[test]
    fn same_pair_cross_area_links_collapse_preserving_languages_and_counts() {
        // Two different languages in `frontend/` (TypeScript + JavaScript) both call
        // the Python route in `backend/`. They must collapse into ONE `frontend/ → backend/`
        // row while preserving all language tags, exact counts, and `possible` markers.
        let (_dir, index) = write_repo(&[
            (
                "frontend/orders.ts",
                "export async function fetchOrders() {\n  return fetch(\"/api/orders\");\n}\n",
            ),
            (
                "frontend/admin.js",
                "export async function adminOrders() {\n  return fetch(\"/api/orders\");\n}\n",
            ),
            (
                "backend/orders.py",
                "from fastapi import APIRouter\nrouter = APIRouter()\n@router.get(\"/api/orders\")\ndef list_orders():\n    return database.execute(\"SELECT id FROM purchase_orders\")\n",
            ),
            (
                "db/schema.sql",
                "CREATE TABLE purchase_orders (\n  id INTEGER PRIMARY KEY\n);\n",
            ),
        ]);

        let (_, sections, _, _) = build(&index, 2400);
        let links = sections
            .iter()
            .find(|s| s.key == "cross_area_links")
            .unwrap();
        let fe_to_be: Vec<&String> = links
            .lines
            .iter()
            .filter(|line| line.starts_with("  frontend/ → backend/"))
            .collect();
        assert_eq!(
            fe_to_be.len(),
            1,
            "expected deduplicated frontend/ → backend/ row, got:\n{}",
            links.lines.join("\n")
        );
        let row = fe_to_be[0];
        assert!(row.contains("JavaScript"), "{row}");
        assert!(row.contains("TypeScript"), "{row}");
        assert!(row.contains("→ Python"), "{row}");
        assert!(row.contains("possible HTTP route 2"), "{row}");
        // Single-pair backend/ → db/ preserves the exact canonical format.
        let be_to_db = links
            .lines
            .iter()
            .find(|line| line.starts_with("  backend/ → db/"))
            .expect("missing backend/ → db/");
        assert!(
            be_to_db.contains("Python → SQL · possible SQL relation 1"),
            "{be_to_db}"
        );
    }

    #[test]
    fn tight_and_generous_budgets_pack_high_signal_and_deduplicate_prefixes() {
        // Multi-area workspace with nested paths, single-file communities, entrypoints,
        // and many symbols to exercise tight truncation (`… +N more`), nested path
        // prefix deduplication, and generous budget utilization.
        let mut billing_core = String::new();
        for i in 0..10 {
            billing_core.push_str(&format!(
                "def calc_tier_{i:02}(x):\n    return calc_base(x) + {i}\n"
            ));
        }
        billing_core.push_str("def calc_base(x):\n    return x * 2\n");

        let mut billing_tests = String::from("from services.billing.core.rates import calc_base\n");
        for i in 0..6 {
            billing_tests.push_str(&format!(
                "def test_rate_{i:02}():\n    assert calc_base({i}) == {}\n",
                i * 2
            ));
        }

        let (_dir, index) = write_repo(&[
            ("services/billing/core/rates.py", &billing_core),
            (
                "services/billing/core/invoice.py",
                "from services.billing.core.rates import calc_base\ndef build_invoice(n):\n    return calc_base(n)\n",
            ),
            ("services/billing/tests/test_rates.py", &billing_tests),
            (
                "services/orders/api/handler.py",
                "from services.billing.core.invoice import build_invoice\nfrom services.orders.db.store import store_order\ndef handle_order(n):\n    return store_order(build_invoice(n))\ndef handle_refund(n):\n    return store_order(build_invoice(-n))\n",
            ),
            (
                "services/orders/db/store.py",
                "def store_order(total):\n    return total\n",
            ),
            (
                "services/audit/log.py",
                "def format_event(kind):\n    return kind\ndef emit_event(kind):\n    return format_event(kind)\ndef emit_warn(kind):\n    return format_event(kind)\ndef emit_err(kind):\n    return format_event(kind)\ndef emit_debug(kind):\n    return format_event(kind)\n",
            ),
            (
                "services/tiny/leaf.py",
                "def orphan_a():\n    return 1\ndef orphan_b():\n    return orphan_a()\n",
            ),
            (
                "cli/app.py",
                "from services.orders.api.handler import handle_order\ndef main():\n    return handle_order(42)\n",
            ),
        ]);

        // Tight budget (1200 B): must stay strictly within budget, be deterministic,
        // surface areas/hubs/entrypoints/links/tests, and report exact `… +N more`.
        let tight = render_map(&index, 1200);
        assert_eq!(tight, render_map(&index, 1200), "map must be deterministic");
        assert!(tight.len() <= 1200, "{} bytes\n{tight}", tight.len());
        assert!(tight.contains("Areas · "), "{tight}");
        assert!(tight.contains("Hubs · "), "{tight}");
        assert!(tight.contains("Entry points · "), "{tight}");
        assert!(tight.contains("Cross-area links · "), "{tight}");
        assert!(tight.contains("Tests · "), "{tight}");
        assert!(
            tight.contains("  … +"),
            "expected `… +N more` marker:\n{tight}"
        );
        // Nested test directory deduplicates its repeated directory prefix cleanly
        // without stray `./`.
        assert!(
            tight.contains(" test_rates.py:") && !tight.contains("./test_rates.py:"),
            "expected clean nested test dir prefix deduplication without `./`:\n{tight}"
        );

        // Generous budget (3600 B): utilizes extra room to surface secondary hubs and
        // cross-file uncalled entry points (`handle_refund` with out = 2).
        let wide = render_map(&index, 3600);
        assert!(wide.len() <= 3600, "{} bytes\n{wide}", wide.len());
        assert!(
            wide.len() > tight.len(),
            "generous budget should surface more signal ({} vs {} bytes)",
            wide.len(),
            tight.len()
        );
        assert!(
            wide.contains("handle_refund") && wide.contains("uncalled · out 2"),
            "generous budget should surface cross-file uncalled entry point:\n{wide}"
        );
        // Nested areas, single-file community, and same-file multi-file community
        // leader all deduplicate repeated paths cleanly without `./`.
        assert!(
            wide.contains("services/billing/core/ · 2 files · 12 symbols · Python · hub calc_base rates.py:21-22"),
            "nested area should deduplicate repeated directory prefix without `./`:\n{wide}"
        );
        assert!(
            wide.contains("services/audit/log.py · 5 symbols · format_event :1-2"),
            "single-file community (>= 5 symbols) should deduplicate repeated file path:\n{wide}"
        );
        assert!(
            !wide.contains("services/tiny/leaf.py · 2 symbols"),
            "tiny 2-symbol isolated file should not inflate communities:\n{wide}"
        );
        assert!(
            wide.contains("isolated"),
            "isolated symbols should be reported in community summary:\n{wide}"
        );
        assert!(
            wide.contains("calc_base services/billing/core/rates.py:21-22, calc_tier_00 :1-2"),
            "multi-file community should deduplicate same-file second leader:\n{wide}"
        );

        // Smoke-check format_language_pairs directly for multi-target grouping.
        let mut pairs = BTreeMap::new();
        pairs.insert(("Astro", "TypeScript"), 3);
        pairs.insert(("Svelte", "TypeScript"), 3);
        pairs.insert(("Vue", "TypeScript"), 3);
        pairs.insert(("Python", "SQL"), 1);
        assert_eq!(
            format_language_pairs(&pairs),
            " · Astro/Svelte/Vue → TypeScript, Python → SQL"
        );
    }

    #[test]
    fn nested_test_and_area_paths_omit_stray_dot_slash() {
        let (_dir, index) = write_repo(&[
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub fn alpha() -> usize { 1 }\n"),
            (
                "tests/testsuite/lookup.rs",
                "#[test]\nfn logs_add_ranked_run_output() {\n    assert_eq!(1, 1);\n}\n",
            ),
            (
                "tests/testsuite/plain_test.py",
                "# comment-only test file with no symbols\n",
            ),
            ("docs/guides/intro.md", "# Intro\n"),
        ]);

        let rendered = render_map(&index, 4096);
        assert!(
            !rendered.contains("./"),
            "map output must never contain stray `./` paths:\n{rendered}"
        );
        assert!(
            rendered.contains(
                "tests/testsuite/ · 2 files · 1 test · e.g. tests::testsuite::lookup::logs_add_ranked_run_output [test] lookup.rs:1-4"
            ),
            "expected clean relative path inside nested test directory:\n{rendered}"
        );
    }

    #[test]
    fn communities_consolidate_satellites_and_surface_cross_community_bridges() {
        // Two multi-file architectural communities in different directories &
        // languages (`frontend/` TypeScript and `backend/` Python) connected by
        // a cross-language HTTP bridge, plus a single-file 5-symbol `storage/`
        // community bridged via SQL/Python, and several tiny isolated 2-symbol
        // islands that must NOT inflate the community count.
        let (_dir, index) = write_repo(&[
            (
                "frontend/format.ts",
                "export function formatOrder(v: string): string {\n  return v.trim();\n}\n",
            ),
            (
                "frontend/orders.ts",
                "import { formatOrder } from './format.js';\nexport async function fetchOrders() {\n  const r = await fetch('/api/orders');\n  return formatOrder(await r.text());\n}\n",
            ),
            (
                "backend/orders.py",
                "from fastapi import APIRouter\nfrom backend.repo import query_orders\nrouter = APIRouter()\n@router.get('/api/orders')\ndef list_orders():\n    return query_orders()\n",
            ),
            (
                "backend/repo.py",
                "from backend.helpers import normalize_rows\ndef query_orders():\n    return normalize_rows(database.execute('SELECT id FROM purchase_orders'))\n",
            ),
            (
                "backend/helpers.py",
                "def normalize_rows(rows):\n    return rows\n",
            ),
            (
                "db/schema.sql",
                "CREATE TABLE purchase_orders (id INTEGER PRIMARY KEY);\nCREATE TABLE audit_logs (id INTEGER PRIMARY KEY);\nCREATE TABLE invoices (id INTEGER PRIMARY KEY);\nCREATE TABLE customers (id INTEGER PRIMARY KEY);\nCREATE TABLE line_items (id INTEGER PRIMARY KEY);\n",
            ),
            (
                "misc/island_a.py",
                "def lone_a1():\n    return lone_a2()\ndef lone_a2():\n    return 1\n",
            ),
            (
                "misc/island_b.py",
                "def lone_b1():\n    return lone_b2()\ndef lone_b2():\n    return 2\n",
            ),
        ]);

        let (_, sections, _, summary) = build(&index, 4096);
        let comms = sections.iter().find(|s| s.key == "communities").unwrap();
        assert_eq!(
            comms.values.len(),
            3,
            "expected 3 genuine architectural communities (frontend, backend, db), got:\n{}",
            comms.lines.join("\n")
        );
        assert!(
            summary["isolated_symbols"].as_u64().unwrap() >= 4,
            "tiny 2-symbol islands must be counted as isolated_symbols: {summary:?}"
        );
        let bridges = sections
            .iter()
            .find(|s| s.key == "bridges")
            .expect("expected Bridges section for cross-community edges");
        let joined = bridges.lines.join("\n");
        assert!(
            joined.contains("fetchOrders frontend/orders.ts:3 → list_orders backend/orders.py:4-6")
                && joined.contains("TypeScript → Python")
                && joined.contains("possible HTTP route"),
            "expected TS → Python HTTP bridge:\n{joined}"
        );
        assert!(
            joined.contains("query_orders backend/repo.py:3 → purchase_orders db/schema.sql:1")
                && joined.contains("Python → SQL")
                && joined.contains("possible SQL relation"),
            "expected Python → SQL bridge:\n{joined}"
        );
    }

    #[test]
    fn explain_emits_role_centrality_community_bridges_and_blast_radius() {
        let (_dir, index) = write_repo(&[
            (
                "frontend/format.ts",
                "export function formatOrder(v: string): string {\n  return v.trim();\n}\n",
            ),
            (
                "frontend/orders.ts",
                "import { formatOrder } from './format.js';\nexport async function fetchOrders() {\n  const r = await fetch('/api/orders');\n  return formatOrder(await r.text());\n}\n",
            ),
            (
                "backend/orders.py",
                "from fastapi import APIRouter\nfrom backend.repo import query_orders\nrouter = APIRouter()\n@router.get('/api/orders')\ndef list_orders():\n    return query_orders()\n",
            ),
            (
                "backend/repo.py",
                "from backend.helpers import normalize_rows\ndef query_orders():\n    return normalize_rows(database.execute('SELECT id FROM purchase_orders'))\n",
            ),
            (
                "backend/helpers.py",
                "def normalize_rows(rows):\n    return rows\n",
            ),
            (
                "backend/tests/test_orders.py",
                "from backend.orders import list_orders\ndef test_list_orders():\n    return list_orders()\n",
            ),
            (
                "db/schema.sql",
                "CREATE TABLE purchase_orders (id INTEGER PRIMARY KEY);\n",
            ),
        ]);

        // Entry point (`list_orders` HTTP route) with TS->Python bridge, dep, and reachable test.
        let explained = render_explain(&index, "list_orders", 2400);
        assert_eq!(
            explained,
            render_explain(&index, "list_orders", 2400),
            "explain must be deterministic"
        );
        assert!(explained.len() <= 2400, "{explained}");
        assert!(explained.contains("role: entry point"), "{explained}");
        assert!(explained.contains("Centrality · rank #"), "{explained}");
        assert!(explained.contains("blast: "), "{explained}");
        assert!(explained.contains("Community · "), "{explained}");
        assert!(
            explained.contains("Cross-community bridges · "),
            "{explained}"
        );
        assert!(
            explained.contains("fetchOrders") && explained.contains("possible HTTP route"),
            "{explained}"
        );
        assert!(explained.contains("Dependencies · "), "{explained}");
        assert!(explained.contains("query_orders"), "{explained}");
        assert!(
            explained.contains("Reachable tests (≤16 hops) · 1"),
            "{explained}"
        );
        assert!(explained.contains("test_list_orders"), "{explained}");

        // Transitive 2-hop blast radius on `query_orders` reaches `test_list_orders`.
        let q_id = index.select("query_orders").unwrap();
        let (_, _, q_summary, _) = build_explain(&index, q_id, 2400);
        assert_eq!(q_summary["role"], "bridge", "{q_summary:?}");
        assert_eq!(
            q_summary["blast_radius"]["reachable_tests"], 1,
            "{q_summary:?}"
        );
        assert!(
            q_summary["blast_radius"]["hop_3"].as_u64().unwrap() >= 2,
            "{q_summary:?}"
        );

        // Leaf & test roles.
        let leaf_id = index.select("normalize_rows").unwrap();
        let (_, _, leaf_summary, _) = build_explain(&index, leaf_id, 2400);
        assert_eq!(leaf_summary["role"], "leaf", "{leaf_summary:?}");

        let test_id = index.select("test_list_orders").unwrap();
        let (_, _, test_summary, _) = build_explain(&index, test_id, 2400);
        assert_eq!(test_summary["role"], "test", "{test_summary:?}");

        // Tight budget stays strictly within ceiling.
        let tight = render_explain(&index, "list_orders", 420);
        assert!(tight.len() <= 420, "{} bytes\n{tight}", tight.len());
    }

    fn extract_embedded_json(html: &str) -> Value {
        let marker = r#"<script id="justless-graph" type="application/json">"#;
        let start = html.find(marker).expect("graph script tag") + marker.len();
        let end = html[start..].find("</script>").expect("closing script tag") + start;
        serde_json::from_str(&html[start..end]).expect("valid embedded JSON")
    }

    #[test]
    fn map_html_is_offline_self_contained_and_contains_nodes_communities_and_bridges() {
        let (_dir, index) = write_repo(&[
            (
                "frontend/format.ts",
                "export function formatOrder(v: string): string {\n  return v.trim();\n}\n",
            ),
            (
                "frontend/orders.ts",
                "import { formatOrder } from './format.js';\nexport async function fetchOrders() {\n  const r = await fetch('/api/orders');\n  return formatOrder(await r.text());\n}\n",
            ),
            (
                "backend/orders.py",
                "from fastapi import APIRouter\nfrom backend.repo import query_orders\nrouter = APIRouter()\n@router.get('/api/orders')\ndef list_orders():\n    return query_orders()\n",
            ),
            (
                "backend/repo.py",
                "from backend.helpers import normalize_rows\ndef query_orders():\n    return normalize_rows(database.execute('SELECT id FROM purchase_orders'))\n",
            ),
            (
                "backend/helpers.py",
                "def normalize_rows(rows):\n    return rows\n",
            ),
            (
                "db/schema.sql",
                "CREATE TABLE purchase_orders (id INTEGER PRIMARY KEY);\n",
            ),
        ]);

        let html = render_html(&index, "mixed-demo", "justless", None);
        assert!(html.starts_with("<!DOCTYPE html>"), "missing doctype");
        assert!(html.contains("<canvas id=\"cv\"></canvas>"));
        assert!(!html.contains("http://"), "must not contain http:// URLs");
        assert!(!html.contains("https://"), "must not contain https:// URLs");
        assert!(
            !html.contains("<script src"),
            "must not load external scripts"
        );
        assert!(
            !html.contains("<link "),
            "must not load external stylesheets"
        );
        assert!(!html.contains("innerHTML"), "must not use innerHTML");

        let payload = extract_embedded_json(&html);
        let node_names: Vec<&str> = payload["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["name"].as_str().unwrap())
            .collect();
        assert!(node_names.contains(&"fetchOrders"), "{node_names:?}");
        assert!(node_names.contains(&"list_orders"), "{node_names:?}");
        assert!(node_names.contains(&"query_orders"), "{node_names:?}");
        assert!(
            !payload["communities"].as_array().unwrap().is_empty(),
            "expected communities: {payload}"
        );
        assert!(
            !payload["bridges"].as_array().unwrap().is_empty(),
            "expected cross-community bridges: {payload}"
        );
        assert!(
            !payload["areas"].as_array().unwrap().is_empty(),
            "expected areas: {payload}"
        );
        assert_eq!(payload["summary"]["title"], "mixed-demo");
    }

    #[test]
    fn map_html_escapes_xss_payloads_in_symbol_and_file_names() {
        let (_dir, mut index) = write_repo(&[(
            "src/app.py",
            "def safe_helper():\n    return 1\n\ndef entry():\n    return safe_helper()\n",
        )]);
        let xss = "</script><img src=x onerror=alert(1)>";
        let weird = format!("{xss}<!-- & \u{2028}\u{2029} -->");
        let old_file = index.definitions[0].location.file.clone();
        if let Some(content) = index.files.remove(&old_file) {
            index.files.insert(format!("evil/{xss}.py"), content);
        }
        for def in &mut index.definitions {
            def.location.file = format!("evil/{xss}.py");
            if def.kind != "file" {
                def.qualified = format!("evil/{xss}.py::{weird}");
            } else {
                def.qualified = format!("evil/{xss}.py");
            }
        }
        for edge in &mut index.edges {
            edge.location.file = format!("evil/{xss}.py");
        }

        let html = render_html(&index, &weird, "justless", None);
        assert!(
            !html.contains(xss),
            "unescaped XSS payload appeared in HTML"
        );
        assert!(
            !html.contains("<img src=x"),
            "unescaped <img> tag appeared in HTML"
        );
        assert!(
            !html.contains('\u{2028}') && !html.contains('\u{2029}'),
            "raw line/paragraph separators must be escaped"
        );
        assert_eq!(
            html.matches("</script>").count(),
            2,
            "must have exactly 2 closing script tags (data + app)"
        );

        let payload = extract_embedded_json(&html);
        assert_eq!(payload["summary"]["title"], weird);
        assert!(
            payload["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["name"].as_str().unwrap() == weird),
            "escaped JSON must round-trip original symbol string losslessly"
        );

        // P1-1: literal `__JUSTLESS_JSON__` in title must never expand into JSON.
        let placeholder_html = render_html(&index, "__JUSTLESS_JSON__", "justless", None);
        assert!(
            placeholder_html.contains("<title>Justless Map · __JUSTLESS_JSON__</title>"),
            "title placeholder must stay literal and never interpolate JSON"
        );
        // P1-4 & P2-1: option-terminating commands and code-point slicing.
        assert!(placeholder_html.contains("inv + ' query -- ' + shQuote(n.name)"));
        assert!(placeholder_html.contains("inv + ' map --explain=' + shQuote(n.name)"));
        assert!(
            placeholder_html
                .contains("inv + ' expand -- ' + shQuote(n.file) + ' L' + n.start + '-' + n.end")
        );
        assert!(placeholder_html.contains("const chars = [...n.name];"));
    }

    #[test]
    fn map_html_cli_supports_explain_and_out_and_rejects_json_conflict() {
        // `--html` conflicts with `--json`.
        let conflict = command().try_get_matches_from(["map", "--html", "--json"]);
        assert!(conflict.is_err(), "--html and --json must conflict");

        // `--out` requires `--html`.
        let orphan_out = command().try_get_matches_from(["map", "--out", "graph.html"]);
        assert!(orphan_out.is_err(), "--out without --html must fail");

        // `--html --explain SYMBOL --out PATH` parses and executes end-to-end.
        let (dir, _index) = write_repo(&[
            ("src/core.py", "def compute_total(x):\n    return x + 1\n"),
            (
                "src/api.py",
                "from src.core import compute_total\ndef handle_request():\n    return compute_total(41)\n",
            ),
        ]);
        let out_path = dir.path().join("explorer.html");
        let matches = command()
            .try_get_matches_from([
                "map",
                "--html",
                "--explain",
                "compute_total",
                "--out",
                out_path.to_str().unwrap(),
            ])
            .expect("--html --explain --out must parse cleanly");
        let ws = Workspace::discover(Some(dir.path())).unwrap();
        run(&ws, &matches).expect("map --html --explain --out must succeed");

        let written = fs::read_to_string(&out_path).expect("HTML file written");
        assert!(written.starts_with("<!DOCTYPE html>"));
        let payload = extract_embedded_json(&written);
        let focus = payload["focus"].as_u64().expect("focus node index set") as usize;
        assert_eq!(payload["nodes"][focus]["name"], "compute_total");
        assert_eq!(payload["summary"]["focus_symbol"], "compute_total");
    }

    #[test]
    fn map_and_review_record_graph_telemetry_only_with_state() {
        let core_src = concat!(
            "def compute_total(x):\n",
            "    \"\"\"Compute a padded total for billing.\"\"\"\n",
            "    return x + 1\n",
        );
        let api_src = concat!(
            "from src.core import compute_total\n\n",
            "def handle_request(v):\n",
            "    return compute_total(v)\n",
        );
        let test_src = concat!(
            "from src.api import handle_request\n\n",
            "def test_handle_request():\n",
            "    assert handle_request(41) == 42\n",
        );
        let (dir, _index) = write_repo(&[
            ("src/core.py", core_src),
            ("src/api.py", api_src),
            ("tests/test_api.py", test_src),
        ]);
        let ws = Workspace::discover(Some(dir.path())).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Test"][..],
            &["config", "user.email", "test@example.com"][..],
            &["add", "."][..],
            &["commit", "-qm", "init"][..],
        ] {
            let out = ws.git(args).unwrap();
            assert!(out.status.success(), "{args:?}: {:?}", out.stderr);
        }
        // Mutate `src/core.py` so `review` has real diff + blast radius + reachable test.
        let modified_core = core_src.replace("return x + 1", "return x + 2");
        fs::write(dir.path().join("src/core.py"), &modified_core).unwrap();
        let index = Index::open(&ws).unwrap();

        let map_plain = command().try_get_matches_from(["map"]).unwrap();
        let map_explain = command()
            .try_get_matches_from(["map", "--explain", "compute_total"])
            .unwrap();
        let out_html = dir.path().join("graph.html");
        let map_html = command()
            .try_get_matches_from(["map", "--html", "--out", out_html.to_str().unwrap()])
            .unwrap();
        let map_cycles = command().try_get_matches_from(["map", "--cycles"]).unwrap();
        run(&ws, &map_plain).unwrap();
        run(&ws, &map_explain).unwrap();
        run(&ws, &map_html).unwrap();
        run(&ws, &map_cycles).unwrap();

        let review_plain = crate::review::command()
            .try_get_matches_from(["review"])
            .unwrap();
        let review_json = crate::review::command()
            .try_get_matches_from(["review", "--json"])
            .unwrap();
        crate::review::run(&ws, &review_plain).unwrap();
        crate::review::run(&ws, &review_json).unwrap();

        let usage = justless_state::history::graph_usage(&ws);
        assert_eq!(usage.calls, 6, "{usage:?}");
        assert_eq!(usage.by_command.get("map"), Some(&4), "{usage:?}");
        assert_eq!(usage.by_command.get("review"), Some(&2), "{usage:?}");
        assert!(usage.shown_bytes > 0, "{usage:?}");
        let min_expected_ref = (modified_core.len() + api_src.len()) as u64;
        assert!(
            usage.referenced_file_bytes >= min_expected_ref,
            "expected referenced_file_bytes >= {min_expected_ref}, got {usage:?}"
        );

        // Removing `.justless/` must keep both `map` and `review` silent with zero state created.
        fs::remove_dir_all(&ws.state).unwrap();
        assert!(!ws.state.exists());
        run_with_index(&ws, &index, &map_plain, 4096).unwrap();
        explain(&ws, &index, "compute_total", 4096, false).unwrap();
        cycles(&ws, &index, 4096, true).unwrap();
        let since = crate::context::Since::resolve(&ws, false, None).unwrap();
        crate::review::run_with_index(&ws, &index, &since, 2, 4096, false).unwrap();
        assert!(
            !ws.state.exists(),
            "map and review must stay silent and not create .justless/ when absent"
        );
    }
    fn build_cycles_in(
        dir: &TempDir,
        index: &Index,
    ) -> (Vec<String>, Vec<Section>, Map<String, Value>) {
        build_cycles(&Workspace::discover(Some(dir.path())).unwrap(), index)
    }

    fn render_cycles(dir: &TempDir, index: &Index, budget: usize) -> String {
        let (header, sections, _) = build_cycles_in(dir, index);
        let footer: Vec<String> = sections
            .iter()
            .map(|_| "Next: justless expand FILE LN-N shows the import at FILE:N".to_owned())
            .collect();
        let order = &[0][..sections.len()];
        let shown = fit(&header, &sections, &footer, order, Fill::InOrder, budget);
        let mut report = Report::new(budget);
        render(&header, &sections, &footer, &shown, &mut |line| {
            report.line(line)
        });
        report.into_string()
    }

    #[test]
    fn cycles_are_none_for_a_dag_and_for_imports_within_one_file() {
        let (dir, index) = write_repo(&[
            (
                "pkg/a.py",
                "from pkg.b import fb\n\ndef fa():\n    return fb()\n",
            ),
            ("pkg/b.py", "def fb():\n    return 1\n"),
            (
                "src/lib.rs",
                "pub fn helper() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::helper;\n\n    #[test]\n    fn helps() {\n        assert_eq!(helper(), 1);\n    }\n}\n",
            ),
        ]);
        assert_eq!(render_cycles(&dir, &index, 4096), "Import cycles: none\n");
        let (_, sections, summary) = build_cycles_in(&dir, &index);
        assert!(sections.is_empty());
        assert_eq!(
            Value::Object(summary),
            json!({"scc_count": 0, "affected_files": 0, "cycles": [], "capped": false})
        );
    }

    #[test]
    fn cycles_list_each_files_shortest_chain_shortest_first_then_by_path() {
        let (dir, index) = write_repo(&[
            (
                "lib/x.py",
                "from lib.y import fy\n\ndef fx():\n    return fy()\n",
            ),
            (
                "lib/y.py",
                "from lib.x import fx\n\ndef fy():\n    return 1\n",
            ),
            (
                "pkg/a.py",
                "from pkg.b import fb\n\ndef fa():\n    return fb()\n",
            ),
            (
                "pkg/b.py",
                "from pkg.a import fa\n\ndef fb():\n    return 1\n",
            ),
            // c → e → d → c, listed from its first file in import order.
            (
                "pkg/c.py",
                "from pkg.e import fe\n\ndef fc():\n    return fe()\n",
            ),
            (
                "pkg/d.py",
                "from pkg.c import fc\n\ndef fd():\n    return fc()\n",
            ),
            (
                "pkg/e.py",
                "from pkg.d import fd\n\ndef fe():\n    return fd()\n",
            ),
            // Imports a cycle without being on one.
            (
                "pkg/f.py",
                "from pkg.a import fa\n\ndef ff():\n    return fa()\n",
            ),
            // One component: m1 ⇄ m2 is the shortest chain through m1 and m2, and
            // m1 → m2 → m3 → m4 → m1 through m3 and m4.
            (
                "ring/m1.py",
                "from ring.m2 import g2\n\ndef g1():\n    return 1\n",
            ),
            (
                "ring/m2.py",
                "from ring.m1 import g1\nfrom ring.m3 import g3\n\ndef g2():\n    return 1\n",
            ),
            (
                "ring/m3.py",
                "from ring.m4 import g4\n\ndef g3():\n    return 1\n",
            ),
            (
                "ring/m4.py",
                "from ring.m1 import g1\n\ndef g4():\n    return 1\n",
            ),
            // An explicit self-import.
            (
                "web/self.ts",
                "import { x } from './self';\nexport const y = 1;\nexport const x = 2;\n",
            ),
        ]);
        assert_eq!(
            render_cycles(&dir, &index, 4096),
            concat!(
                "Import cycles: 6 cycles across 5 SCCs (12 files)\n",
                "Cycles · shortest first\n",
                "  web/self.ts:1 → web/self.ts\n",
                "  lib/x.py:1 → lib/y.py:1 → lib/x.py\n",
                "  pkg/a.py:1 → pkg/b.py:1 → pkg/a.py\n",
                "  ring/m1.py:1 → ring/m2.py:1 → ring/m1.py\n",
                "  pkg/c.py:1 → pkg/e.py:1 → pkg/d.py:1 → pkg/c.py\n",
                "  ring/m1.py:1 → ring/m2.py:2 → ring/m3.py:1 → ring/m4.py:1 → ring/m1.py\n",
                "Next: justless expand FILE LN-N shows the import at FILE:N\n",
            )
        );

        let (_, sections, summary) = build_cycles_in(&dir, &index);
        assert_eq!(summary["scc_count"], 5);
        assert_eq!(summary["affected_files"], 12);
        assert_eq!(summary["capped"], false);
        let values = &sections[0].values;
        assert_eq!(
            values[0],
            json!({"length": 1, "files": ["web/self.ts"],
                "edges": [{"from": "web/self.ts", "to": "web/self.ts", "line": 1}]})
        );
        assert_eq!(values[5]["length"], 4);
        assert_eq!(
            values[5]["edges"][1],
            json!({"from": "ring/m2.py", "to": "ring/m3.py", "line": 2})
        );
        let again = build_cycles_in(&dir, &index).1;
        assert_eq!(again[0].lines, sections[0].lines, "deterministic");

        // A tight budget keeps the shortest chains and counts the rest.
        let tight = render_cycles(&dir, &index, 260);
        assert!(tight.starts_with("Import cycles: 6 cycles"), "{tight}");
        assert!(tight.contains("  web/self.ts:1 → web/self.ts\n"), "{tight}");
        assert!(!tight.contains("ring/m3.py"), "{tight}");
        assert!(tight.contains("  … +"), "{tight}");
        assert!(tight.len() <= 260, "{tight}");
    }

    #[test]
    fn changed_html_marks_roles_and_other_pages_stay_without_them() {
        let (_dir, index) = write_repo(&[
            (
                "src/core.py",
                "def compute_total(x):\n    return helper(x) + 1\n\ndef helper(x):\n    return x\n",
            ),
            (
                "src/api.py",
                "from src.core import compute_total\n\ndef handle_request():\n    return compute_total(41)\n",
            ),
            (
                "tests/test_api.py",
                "from src.api import handle_request\n\ndef test_handle_request():\n    assert handle_request() == 42\n",
            ),
            ("src/other.py", "def unrelated():\n    return 0\n"),
        ]);
        let view = ChangedView {
            against: "HEAD".into(),
            files: 1,
            seeds: vec![index.select("compute_total").unwrap()],
            note: None,
        };
        let rendered = build_html(&index, "demo", "justless", None, Some(&view));
        assert_eq!(rendered.roles, Some([1, 2, 1]));
        let html = rendered.html;
        assert_eq!(html.matches("</script>").count(), 2);
        assert_eq!(html.matches("const ROLE_PILLS").count(), 1);
        assert!(html.contains("<title>Justless Map · changes against HEAD · demo</title>"));
        let payload = extract_embedded_json(&html);
        let roles: BTreeMap<&str, &str> = payload["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| (n["name"].as_str().unwrap(), n["role"].as_str().unwrap()))
            .collect();
        assert_eq!(
            roles,
            BTreeMap::from([
                ("compute_total", "changed"),
                ("handle_request", "impacted"),
                ("helper", "context"),
                ("test_handle_request", "impacted"),
            ])
        );
        assert_eq!(payload["nodes"][0]["name"], "compute_total");
        assert!(payload["nodes"][0].get("coverage_gap").is_none());
        assert_eq!(
            payload["summary"]["changes"],
            json!({"against": "HEAD", "files": 1, "symbols": 1, "changed": 1, "impacted": 2,
                "context": 1, "coverage_gaps": 0, "capped": false, "note": null})
        );

        // Without --changed the page has no roles and no role script.
        let plain = render_html(&index, "demo", "justless", None);
        assert!(!plain.contains("ROLE_PILLS"));
        let payload = extract_embedded_json(&plain);
        assert!(payload["summary"].get("changes").is_none());
        assert!(
            payload["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|n| n.get("role").is_none())
        );

        // Nothing changed: an empty page that says so.
        let clean = ChangedView {
            against: "staged".into(),
            files: 0,
            seeds: Vec::new(),
            note: Some("No changed files.".into()),
        };
        let rendered = build_html(&index, "demo", "justless", None, Some(&clean));
        assert_eq!(rendered.roles, Some([0, 0, 0]));
        let payload = extract_embedded_json(&rendered.html);
        assert_eq!(payload["nodes"], json!([]));
        assert_eq!(payload["summary"]["changes"]["note"], "No changed files.");
    }

    #[test]
    fn changed_html_stays_within_the_node_cap() {
        let source: String = (0..300)
            .map(|i| format!("def step_{i:03}():\n    return {i}\n\n"))
            .collect();
        let (_dir, index) = write_repo(&[("src/steps.py", source.as_str())]);
        let seeds: Vec<usize> = (0..index.definitions.len())
            .filter(|&id| index.definitions[id].kind != "file")
            .collect();
        assert_eq!(seeds.len(), 300);
        let view = ChangedView {
            against: "HEAD".into(),
            files: 1,
            seeds,
            note: None,
        };
        let rendered = build_html(&index, "demo", "justless", None, Some(&view));
        assert_eq!(rendered.nodes, HTML_MAX_NODES);
        assert_eq!(rendered.roles, Some([HTML_MAX_NODES, 0, 0]));
        let payload = extract_embedded_json(&rendered.html);
        assert_eq!(payload["summary"]["changes"]["capped"], true);
        assert_eq!(payload["summary"]["changes"]["symbols"], 300);
    }

    #[test]
    fn changed_html_escapes_hostile_refs_files_and_symbols() {
        let (_dir, mut index) = write_repo(&[(
            "src/app.py",
            "def safe_helper():\n    return 1\n\ndef entry():\n    return safe_helper()\n",
        )]);
        let xss = "</script><img src=x onerror=alert(1)>";
        let weird = format!("{xss}<!-- & \u{2028}\u{2029} -->");
        let old_file = index.definitions[0].location.file.clone();
        if let Some(content) = index.files.remove(&old_file) {
            index.files.insert(format!("evil/{xss}.py"), content);
        }
        for def in &mut index.definitions {
            def.location.file = format!("evil/{xss}.py");
            def.qualified = if def.kind == "file" {
                format!("evil/{xss}.py")
            } else {
                format!("evil/{xss}.py::{weird}")
            };
        }
        for edge in &mut index.edges {
            edge.location.file = format!("evil/{xss}.py");
        }
        let view = ChangedView {
            against: format!("base {weird} @ abc1234"),
            files: 1,
            seeds: (0..index.definitions.len()).collect(),
            note: Some(format!("No changed files against {weird}.")),
        };
        let html = build_html(&index, &weird, "justless", None, Some(&view)).html;
        assert!(
            !html.contains(xss),
            "unescaped XSS payload appeared in HTML"
        );
        assert!(!html.contains("<img src=x"), "unescaped <img> tag appeared");
        assert!(
            !html.contains("<!-- &"),
            "unescaped comment opener appeared"
        );
        assert!(!html.contains('\u{2028}') && !html.contains('\u{2029}'));
        assert_eq!(html.matches("</script>").count(), 2);
        let payload = extract_embedded_json(&html);
        assert_eq!(payload["summary"]["changes"]["against"], view.against);
        assert_eq!(payload["summary"]["changes"]["note"], view.note.unwrap());
        assert!(
            payload["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["name"] == weird && n["role"] == "changed")
        );
    }

    #[test]
    fn changed_script_is_constant_offline_code_added_at_one_anchor() {
        assert_eq!(HTML_TEMPLATE.matches(HTML_CHANGED_ANCHOR).count(), 1);
        for forbidden in [
            "__JUSTLESS_TITLE__",
            "__JUSTLESS_JSON__",
            "</script",
            "<!--",
            "http:",
            "https:",
            "innerHTML",
            "fetch(",
            "eval(",
        ] {
            assert!(!HTML_CHANGED_SCRIPT.contains(forbidden), "{forbidden}");
        }
    }

    #[test]
    fn map_cycles_and_changed_flags_combine_only_as_documented() {
        let parses = |args: &[&str]| command().try_get_matches_from(args).is_ok();
        assert!(parses(&["map", "--cycles", "--json", "--budget", "900"]));
        assert!(!parses(&["map", "--cycles", "--html"]));
        assert!(!parses(&["map", "--cycles", "--explain", "f"]));
        assert!(!parses(&["map", "--cycles", "--html", "--changed"]));
        assert!(parses(&["map", "--html", "--changed", "--out", "p.html"]));
        assert!(parses(&["map", "--html", "--changed", "--staged"]));
        assert!(parses(&["map", "--html", "--changed", "--base", "main"]));
        assert!(!parses(&["map", "--changed"]));
        assert!(!parses(&["map", "--html", "--changed", "--json"]));
        assert!(!parses(&["map", "--html", "--staged"]));
        assert!(!parses(&["map", "--html", "--base", "main"]));
        assert!(!parses(&[
            "map",
            "--html",
            "--changed",
            "--staged",
            "--base",
            "main"
        ]));
        assert!(parses(&["map", "--html", "--serve"]));
        assert!(parses(&["map", "--html", "--port", "8080", "--no-open"]));
        assert!(parses(&["map", "--html", "--out", "-"]));
        assert!(!parses(&["map", "--serve"]));
        assert!(!parses(&["map", "--port", "8080"]));
        assert!(!parses(&["map", "--no-open"]));
        assert!(!parses(&["map", "--html", "--serve", "--out", "p.html"]));
        assert!(!parses(&[
            "map", "--html", "--port", "8080", "--out", "p.html"
        ]));
        assert!(!parses(&["map", "--html", "--no-open", "--out", "p.html"]));
    }

    #[test]
    fn map_html_local_server_serves_page_favicon_and_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let body = Arc::new("<!DOCTYPE html><html><body>ok</body></html>".to_owned());
        let server_body = Arc::clone(&body);
        let server = std::thread::spawn(move || {
            serve_html_listener(listener, server_body, Some(5)).expect("serve 5 requests");
        });

        let roundtrip = |req: &str| -> String {
            let mut stream = TcpStream::connect(addr).expect("connect local server");
            stream.write_all(req.as_bytes()).expect("write request");
            let mut resp = String::new();
            stream.read_to_string(&mut resp).expect("read response");
            resp
        };

        let get_root = roundtrip("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(get_root.starts_with("HTTP/1.1 200 OK\r\n"), "{get_root}");
        assert!(get_root.contains("Content-Type: text/html; charset=utf-8\r\n"));
        assert!(get_root.ends_with(body.as_str()), "{get_root}");

        let head_index = roundtrip("HEAD /index.html?v=1 HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(
            head_index.starts_with("HTTP/1.1 200 OK\r\n"),
            "{head_index}"
        );
        assert!(head_index.ends_with("\r\n\r\n"), "{head_index}");

        let favicon = roundtrip("GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(
            favicon.starts_with("HTTP/1.1 204 No Content\r\n"),
            "{favicon}"
        );

        let missing = roundtrip("GET /other HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(
            missing.starts_with("HTTP/1.1 404 Not Found\r\n"),
            "{missing}"
        );

        let method = roundtrip("POST / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(
            method.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{method}"
        );

        server.join().expect("server thread finished");
    }

    #[test]
    fn map_html_surfaces_routes_cycles_shortcuts_and_escapes_adversarial_inputs() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "frontend/orders.ts",
            "\
export async function fetchOrders() {
  return fetch('/api/orders');
}
",
        );
        write(
            "backend/orders.py",
            "\
from fastapi import APIRouter
from backend.repo import query_orders

router = APIRouter()

@router.get('/api/orders')
def list_orders():
    return query_orders()
",
        );
        write(
            "backend/repo.py",
            "def query_orders():\n    return database.execute('SELECT id FROM purchase_orders')\n",
        );
        write(
            "db/schema.sql",
            "CREATE TABLE purchase_orders (id INTEGER PRIMARY KEY);\n",
        );
        write(
            "cycle/a.py",
            "from cycle.b import fb\n\ndef fa():\n    return fb()\n",
        );
        write(
            "cycle/b.py",
            "from cycle.a import fa\n\ndef fb():\n    return 1\n",
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let rendered = build_html_with_workspace(
            Some(&ws),
            &index,
            "route-cycle-demo",
            "justless",
            None,
            None,
        );
        let html = &rendered.html;

        // Offline, zero-CDN, zero-innerHTML, exactly 2 closing script tags.
        assert!(!html.contains("http://") && !html.contains("https://"));
        assert!(!html.contains("<script src") && !html.contains("<link "));
        assert!(!html.contains("innerHTML"));
        assert_eq!(html.matches("</script>").count(), 2);

        // Toolbar toggles, keyboard shortcuts, and inspector one-click copy commands.
        assert!(html.contains(r#"id="routeBtn""#));
        assert!(html.contains(r#"id="cycleBtn""#));
        assert!(html.contains("e.key === '/'"));
        assert!(html.contains("e.key === 'Escape'"));
        assert!(html.contains("e.key === 'r' || e.key === 'R'"));
        assert!(html.contains("inv + ' query -- ' + shQuote(n.name)"));
        assert!(
            html.contains("inv + ' expand -- ' + shQuote(n.file) + ' L' + n.start + '-' + n.end")
        );
        assert!(html.contains("inv + ' lookup --graph -- ' + shQuote(n.routes[0])"));

        let payload = extract_embedded_json(html);
        assert_eq!(payload["summary"]["routes"], 1, "{payload:#}");
        assert!(
            payload["summary"]["route_edges"].as_u64().unwrap() >= 1,
            "{payload:#}"
        );
        assert_eq!(payload["summary"]["cycles"], 1, "{payload:#}");
        assert_eq!(payload["summary"]["cycle_sccs"], 1, "{payload:#}");
        assert_eq!(payload["summary"]["cycle_files"], 2, "{payload:#}");

        let routes = payload["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 1, "{routes:?}");
        assert_eq!(routes[0]["path"], "/api/orders");
        assert_eq!(routes[0]["handler_lang"], "Python");
        assert_eq!(routes[0]["caller_langs"], json!(["TypeScript"]));

        let nodes = payload["nodes"].as_array().unwrap();
        let handler = nodes.iter().find(|n| n["name"] == "list_orders").unwrap();
        assert_eq!(handler["route_role"], "handler");
        assert_eq!(handler["routes"], json!(["/api/orders"]));
        let client = nodes.iter().find(|n| n["name"] == "fetchOrders").unwrap();
        assert_eq!(client["route_role"], "client");
        let cyc_a = nodes.iter().find(|n| n["name"] == "fa").unwrap();
        let cyc_b = nodes.iter().find(|n| n["name"] == "fb").unwrap();
        assert_eq!(cyc_a["cycle_scc"], 0);
        assert_eq!(cyc_b["cycle_scc"], 0);

        let edges = payload["edges"].as_array().unwrap();
        assert!(
            edges
                .iter()
                .any(|e| e["route"] == true && e["route_path"] == "/api/orders"),
            "expected tagged HTTP route edge: {edges:?}"
        );
        let cycle_edges: Vec<&Value> = edges.iter().filter(|e| e["cycle"] == true).collect();
        assert!(
            cycle_edges.len() >= 2,
            "expected both directions of cycle/a.py ⇄ cycle/b.py to be highlighted: {cycle_edges:?}"
        );
        let cycles = payload["cycles"].as_array().unwrap();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0]["files"], json!(["cycle/a.py", "cycle/b.py"]));

        // Adversarial XSS payload in cycle file / symbol / route strings stays airtight.
        let mut hostile_index = index;
        let xss = "</script><img src=x onerror=alert(1)><!--";
        let hostile_file = format!("cycle/{xss}.py");
        if let Some(content) = hostile_index.files.remove("cycle/a.py") {
            hostile_index.files.insert(hostile_file.clone(), content);
        }
        for def in &mut hostile_index.definitions {
            if def.location.file == "cycle/a.py" {
                def.location.file = hostile_file.clone();
                def.qualified = if def.kind == "file" {
                    hostile_file.clone()
                } else {
                    format!("{hostile_file}::{xss}")
                };
            }
        }
        for edge in &mut hostile_index.edges {
            if edge.location.file == "cycle/a.py" {
                edge.location.file = hostile_file.clone();
            }
        }
        let escaped_route =
            escape_script_json(&json!({ "route": format!("/api/{xss}") }).to_string());
        assert!(!escaped_route.contains("</script>") && !escaped_route.contains("<!--"));
        let hostile_html = render_html(&hostile_index, xss, "justless", None);
        assert!(!hostile_html.contains(xss));
        assert!(!hostile_html.contains("<img src=x"));
        assert!(!hostile_html.contains("<!--"));
        assert_eq!(hostile_html.matches("</script>").count(), 2);
        let hostile_payload = extract_embedded_json(&hostile_html);
        assert!(
            hostile_payload["cycles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f == &hostile_file)),
            "hostile cycle file must round-trip losslessly: {hostile_payload:#}"
        );
    }

    #[test]
    fn map_and_explain_surface_cycle_hints_and_http_route_details() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "frontend/orders.ts",
            "export async function fetchOrders() {\n  return fetch('/api/orders');\n}\n",
        );
        write(
            "backend/orders.py",
            "from fastapi import APIRouter\nrouter = APIRouter()\n@router.get('/api/orders')\ndef list_orders():\n    return 1\n",
        );
        write(
            "pkg/a.py",
            "from pkg.b import fb\n\ndef fa():\n    return fb()\n",
        );
        write(
            "pkg/b.py",
            "from pkg.a import fa\n\ndef fb():\n    return 1\n",
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        let rendered = render_map(&index, 2400);
        assert!(rendered.len() <= 2400, "{rendered}");
        assert!(
            rendered.contains("Import cycles · 2 files in 1 SCC (")
                && rendered.contains("map --cycles)"),
            "{rendered}"
        );
        let tight = render_map(&index, 380);
        assert!(tight.len() <= 380, "{tight}");
        assert!(
            !tight.contains("Import cycles ·"),
            "tight map budget omits optional cycle hint: {tight}"
        );

        let (_, _, _, summary) = build(&index, 2400);
        assert_eq!(summary["http_routes"], 1);
        assert_eq!(summary["import_cycle_sccs"], 1);
        assert_eq!(summary["import_cycle_files"], 2);

        // `--explain` surfaces route template on both handler and frontend caller,
        // and notes import-cycle membership on symbols in circular files.
        let explain_handler = render_explain(&index, "list_orders", 2400);
        assert!(
            explain_handler.contains("role: entry point · HTTP route /api/orders"),
            "{explain_handler}"
        );
        assert!(
            explain_handler.contains("possible HTTP route /api/orders"),
            "{explain_handler}"
        );

        let explain_client = render_explain(&index, "fetchOrders", 2400);
        assert!(
            explain_client.contains("list_orders")
                && explain_client.contains("possible HTTP route /api/orders"),
            "{explain_client}"
        );

        let explain_cycle = render_explain(&index, "fa", 2400);
        assert!(
            explain_cycle.contains("import cycle (map --cycles)"),
            "{explain_cycle}"
        );
        let fa_id = index.select("fa").unwrap();
        let (_, _, fa_summary, _) = build_explain(&index, fa_id, 2400);
        assert_eq!(fa_summary["in_import_cycle"], true);
    }

    #[test]
    fn hub_section_excludes_uncalled_symbols_and_tightens_large_graphs_to_multi_file_hubs() {
        // 1. Large multi-file production repo: 7 multi-file production hubs, plus
        // single-caller-file spokes, same-file helpers, uncalled leaf callers (`in 0`),
        // and cross-file test helpers. Only the 7 multi-file production hubs count.
        let mut core_src = String::new();
        for i in 0..7 {
            core_src.push_str(&format!(
                "def hub_{i}(x):\n    return local_helper(x + {i})\n"
            ));
        }
        core_src.push_str("def single_spoke(x):\n    return local_helper(x)\n");
        core_src.push_str("def local_helper(x):\n    return x * 2\n");

        let mut caller_a = String::from(
            "from core.model import hub_0, hub_1, hub_2, hub_3, hub_4, hub_5, hub_6, single_spoke\n",
        );
        caller_a.push_str("def uncalled_a():\n");
        for i in 0..7 {
            caller_a.push_str(&format!("    hub_{i}(1)\n"));
        }
        caller_a.push_str("    single_spoke(1)\n");

        let mut caller_b = String::from(
            "from core.model import hub_0, hub_1, hub_2, hub_3, hub_4, hub_5, hub_6\n",
        );
        caller_b.push_str("def uncalled_b():\n");
        for i in 0..7 {
            caller_b.push_str(&format!("    hub_{i}(2)\n"));
        }

        let (_dir, large) = write_repo(&[
            ("core/model.py", &core_src),
            ("api/a.py", &caller_a),
            ("worker/b.py", &caller_b),
            ("tests/helpers.py", "def test_helper():\n    return 1\n"),
            (
                "tests/test_a.py",
                "from tests.helpers import test_helper\ndef test_one():\n    return test_helper()\n",
            ),
            (
                "tests/test_b.py",
                "from tests.helpers import test_helper\ndef test_two():\n    return test_helper()\n",
            ),
        ]);
        let (_, sections, _, _) = build(&large, 4096);
        let hubs = sections.iter().find(|s| s.key == "hubs").unwrap();
        assert_eq!(hubs.title, "Hubs · 7 · in/out");
        assert_eq!(hubs.values.len() + hubs.unlisted, 7);
        let names: BTreeSet<&str> = hubs
            .values
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect();
        for i in 0..7 {
            let expected = format!("hub_{i}");
            assert!(names.contains(expected.as_str()), "{names:?}");
        }
        for excluded in [
            "single_spoke",
            "local_helper",
            "uncalled_a",
            "uncalled_b",
            "test_helper",
        ] {
            assert!(
                !names.contains(excluded),
                "{excluded} leaked into hubs: {names:?}"
            );
        }
        assert!(
            hubs.values.iter().all(|v| {
                v["in"].as_u64().unwrap() > 0 && v["caller_files"].as_u64().unwrap() >= 2
            }),
            "every large-graph hub must have in > 0 and caller_files >= 2: {:?}",
            hubs.values
        );

        // 2. Single-file library crate with multi-file `tests/`: production symbol
        // called by tests stays in `hubs` instead of being displaced by test helpers.
        let (_dir2, lib_with_tests) = write_repo(&[
            ("src/core.py", "def prod_api(x):\n    return x + 1\n"),
            ("tests/helpers.py", "def make_input():\n    return 41\n"),
            (
                "tests/test_one.py",
                "from src.core import prod_api\nfrom tests.helpers import make_input\ndef test_one():\n    assert prod_api(make_input()) == 42\n",
            ),
            (
                "tests/test_two.py",
                "from src.core import prod_api\nfrom tests.helpers import make_input\ndef test_two():\n    assert prod_api(make_input()) == 42\n",
            ),
        ]);
        let lib_hubs = hub_names(&lib_with_tests, 2400);
        assert_eq!(lib_hubs, vec!["prod_api"]);

        // 3. Single-file repo falls back to local multi-caller hubs while excluding
        // `in 0` callers and single-use helpers.
        let (_dir3, single_file) = write_repo(&[(
            "src/app.py",
            concat!(
                "def core_util(x):\n    return x + 1\n",
                "def once_helper(x):\n    return x\n",
                "def entry_a():\n    return core_util(once_helper(1))\n",
                "def entry_b():\n    return core_util(2)\n",
            ),
        )]);
        assert_eq!(hub_names(&single_file, 2400), vec!["core_util"]);

        // 4. Isolated repo with zero links reports `Hubs · no indexed links`.
        let (_dir4, isolated) = write_repo(&[(
            "src/lonely.py",
            "def alpha():\n    return 1\ndef beta():\n    return 2\n",
        )]);
        let (_, iso_sections, _, _) = build(&isolated, 2400);
        let iso_hubs = iso_sections.iter().find(|s| s.key == "hubs").unwrap();
        assert_eq!(iso_hubs.title, "Hubs · no indexed links");
        assert!(iso_hubs.values.is_empty());
    }

    #[test]
    fn label_and_explain_clip_long_names_with_ellipsis_while_preserving_full_json() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let long_test_name = "sticky_cache_replays_identical_prefix_across_all_providers_and_verifies_sha256_integrity";
        assert!(
            long_test_name.len() > NAME_BYTES,
            "fixture test name must exceed NAME_BYTES ({NAME_BYTES})"
        );
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"clip_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            &format!(
                concat!(
                    "pub fn compute_prefix(v: usize) -> usize {{ v + 1 }}\n",
                    "#[cfg(test)]\n",
                    "mod tests {{\n",
                    "    #[test]\n",
                    "    fn {long_test_name}() {{\n",
                    "        assert_eq!(super::compute_prefix(1), 2);\n",
                    "    }}\n",
                    "}}\n",
                ),
                long_test_name = long_test_name,
            ),
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let target_id = index.select("compute_prefix").unwrap();
        let test_id = index.select(long_test_name).unwrap();

        // `map::label` clips >80-byte symbol/test names cleanly with `…`.
        let rendered_label = label(&index.definitions[test_id]);
        let (shown_name, _) = rendered_label
            .split_once(" [test] ")
            .expect("label contains [test] marker");
        assert!(
            shown_name.ends_with('…'),
            "long label must end with ellipsis: {rendered_label}"
        );
        assert!(
            shown_name.len() <= NAME_BYTES,
            "clipped display name must stay within NAME_BYTES: {} ({shown_name})",
            shown_name.len()
        );

        // `map --explain` display clips with `…`, while JSON preserves the full test name.
        let explained = render_explain(&index, "compute_prefix", 4096);
        assert!(
            explained.contains("… [test]"),
            "explain text should show ellipsis on >80-byte test name:\n{explained}"
        );
        let (_, sections, _, _) = build_explain(&index, target_id, 4096);
        let tests_section = sections
            .iter()
            .find(|s| s.key == "reachable_tests")
            .expect("reachable_tests section");
        let full_expected = format!("tests::{long_test_name}");
        assert_eq!(
            tests_section.values[0]["symbol"]["name"].as_str(),
            Some(full_expected.as_str()),
            "JSON must never truncate long test names: {:?}",
            tests_section.values
        );
    }

    #[test]
    fn explain_discovers_deep_reachable_tests_beyond_three_hops() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"deep_explain\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        // 9-hop call chain: step_0 <- step_1 <- ... <- step_8 <- test_reaches_deep_leaf.
        let mut src = String::from("pub fn step_0(x: usize) -> usize { x + 1 }\n");
        for hop in 1..=8 {
            src.push_str(&format!(
                "pub fn step_{hop}(x: usize) -> usize {{ step_{}(x) }}\n",
                hop - 1
            ));
        }
        src.push_str(concat!(
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    #[test]\n",
            "    fn test_reaches_deep_leaf() {\n",
            "        assert_eq!(super::step_8(1), 2);\n",
            "    }\n",
            "}\n",
        ));
        write("src/lib.rs", &src);

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let leaf_id = index.select("step_0").unwrap();
        let (_, sections, summary, _) = build_explain(&index, leaf_id, 4096);
        assert_eq!(summary["blast_radius"]["hop_1"], 1, "{summary:?}");
        assert_eq!(summary["blast_radius"]["hop_3"], 3, "{summary:?}");
        assert_eq!(summary["blast_radius"]["reachable_tests"], 1, "{summary:?}");

        let tests_section = sections
            .iter()
            .find(|s| s.key == "reachable_tests")
            .unwrap();
        assert_eq!(tests_section.values.len(), 1);
        assert_eq!(tests_section.values[0]["hops"], 9);
        assert_eq!(
            tests_section.values[0]["symbol"]["name"],
            "tests::test_reaches_deep_leaf"
        );

        let rendered = render_explain(&index, "step_0", 4096);
        assert!(
            rendered.contains("Reachable tests (≤16 hops) · 1"),
            "{rendered}"
        );
        assert!(
            rendered.contains("tests::test_reaches_deep_leaf [test]")
                && rendered.contains("· 9 hops"),
            "{rendered}"
        );
    }

    #[test]
    fn explain_expands_file_backed_rust_module_and_leaves_inline_mod_untouched() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"mod_explain\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            concat!(
                "pub mod util;\n",
                "pub mod read_gate;\n",
                "pub mod agents;\n",
                "pub mod inline_only {\n",
                "    pub fn inner_value() -> usize { 7 }\n",
                "}\n",
            ),
        );
        write(
            "src/util.rs",
            "pub fn digest(input: &str) -> usize { input.len() }\n",
        );
        write(
            "src/read_gate.rs",
            concat!(
                "pub struct Decision { pub allow: bool }\n",
                "pub fn evaluate(input: &str) -> Decision {\n",
                "    Decision { allow: crate::util::digest(input) > 0 }\n",
                "}\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    #[test]\n",
                "    fn unit_evaluate_works() {\n",
                "        assert!(super::evaluate(\"ok\").allow);\n",
                "    }\n",
                "}\n",
            ),
        );
        write(
            "src/agents.rs",
            concat!(
                "pub fn handle_read(input: &str) -> bool {\n",
                "    let d: crate::read_gate::Decision = crate::read_gate::evaluate(input);\n",
                "    d.allow\n",
                "}\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    #[test]\n",
                "    fn external_agent_test() {\n",
                "        assert!(super::handle_read(\"hi\"));\n",
                "    }\n",
                "}\n",
            ),
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        // 1. File-backed `pub mod read_gate;` expands to `src/read_gate.rs` with
        //    external callers, external dependencies, and both in-module + external tests.
        let rg_id = index.select("read_gate").unwrap();
        let (_, sections, summary, mod_info) = build_explain(&index, rg_id, 4096);
        assert!(mod_info.is_some(), "expected file-backed RustModuleInfo");
        assert_eq!(summary["module"]["file"], "src/read_gate.rs");
        assert!(
            summary["degree"]["in"].as_u64().unwrap() >= 1,
            "expected aggregated external callers: {summary:?}"
        );
        assert!(
            summary["degree"]["out"].as_u64().unwrap() >= 1,
            "expected aggregated external deps: {summary:?}"
        );
        assert!(
            summary["blast_radius"]["hop_1"].as_u64().unwrap() >= 1,
            "{summary:?}"
        );
        assert_eq!(summary["blast_radius"]["reachable_tests"], 2, "{summary:?}");

        let callers = sections.iter().find(|s| s.key == "callers").unwrap();
        assert!(
            callers
                .values
                .iter()
                .any(|v| v["symbol"]["name"] == "agents::handle_read"),
            "expected external caller agents::handle_read: {:?}",
            callers.values
        );
        let deps = sections.iter().find(|s| s.key == "dependencies").unwrap();
        assert!(
            deps.values
                .iter()
                .any(|v| v["symbol"]["name"] == "util::digest"),
            "expected external dependency util::digest: {:?}",
            deps.values
        );
        let tests = sections
            .iter()
            .find(|s| s.key == "reachable_tests")
            .unwrap();
        assert!(
            tests.values.iter().any(|v| {
                v["symbol"]["name"] == "read_gate::tests::unit_evaluate_works"
                    && v["in_module"] == true
            }),
            "expected in-module test: {:?}",
            tests.values
        );
        assert!(
            tests
                .values
                .iter()
                .any(|v| v["symbol"]["name"] == "agents::tests::external_agent_test"),
            "expected external reaching test: {:?}",
            tests.values
        );

        let rendered = render_explain(&index, "read_gate", 4096);
        assert!(
            rendered.contains("Module · file: src/read_gate.rs ·"),
            "{rendered}"
        );
        assert!(rendered.contains("agents::handle_read"), "{rendered}");
        assert!(rendered.contains("util::digest"), "{rendered}");
        assert!(rendered.contains("· in module"), "{rendered}");
        assert!(
            rendered.contains("agents::tests::external_agent_test"),
            "{rendered}"
        );
        assert!(
            rendered.contains("Next: justless read src/read_gate.rs --outline"),
            "{rendered}"
        );

        // 2. Inline `mod inline_only { ... }` and inline `mod tests { ... }` stay untouched.
        let inline_id = index.select("inline_only").unwrap();
        let (_, _, inline_summary, inline_mod) = build_explain(&index, inline_id, 4096);
        assert!(inline_mod.is_none());
        assert!(inline_summary.get("module").is_none(), "{inline_summary:?}");
        let inline_rendered = render_explain(&index, "inline_only", 4096);
        assert!(
            !inline_rendered.contains("Module · file:"),
            "{inline_rendered}"
        );
    }

    #[test]
    fn map_unused_flags_enforce_mutual_exclusions() {
        let parses = |args: &[&str]| command().try_get_matches_from(args).is_ok();
        assert!(parses(&["map", "--unused"]));
        assert!(parses(&["map", "--unused", "--json", "--budget", "900"]));
        assert!(!parses(&["map", "--unused", "--html"]));
        assert!(!parses(&["map", "--unused", "--explain", "f"]));
        assert!(!parses(&["map", "--unused", "--cycles"]));
        assert!(!parses(&["map", "--unused", "--html", "--changed"]));
    }

    #[test]
    fn map_unused_rust_classifies_visibility_and_eliminates_false_positives() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"unused_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("build.rs", "fn build_helper() {}\nfn main() {}\n");
        write(
            "src/main.rs",
            concat!(
                "use std::fmt;\n",
                "\n",
                "// dead_commented_fn should still be reported even if mentioned in comments\n",
                "fn dead_private() -> usize { 1 }\n",
                "fn dead_commented_fn() -> usize { 2 }\n",
                "fn dead_recursive(n: usize) -> usize { if n == 0 { 0 } else { dead_recursive(n - 1) } }\n",
                "pub(crate) fn dead_crate_internal() -> usize { 3 }\n",
                "pub(super) fn dead_super_internal() -> usize { 4 }\n",
                "pub fn dead_exported_api() -> usize { 5 }\n",
                "\n",
                "const USED_FMT_CONST: &str = \"hello\";\n",
                "const DEAD_CONST: usize = 99;\n",
                "\n",
                "macro_rules! used_macro { () => { 1 } }\n",
                "macro_rules! dead_macro { () => { 2 } }\n",
                "\n",
                "struct DeadPlainStruct { val: usize }\n",
                "\n",
                "struct DeadStruct { val: usize }\n",
                "impl DeadStruct {\n",
                "    fn dead_method(&self) -> usize { self.val }\n",
                "}\n",
                "\n",
                "struct LiveViaMethod;\n",
                "impl LiveViaMethod {\n",
                "    fn invoke_me() -> usize { 42 }\n",
                "}\n",
                "\n",
                "struct Displayable(usize);\n",
                "impl fmt::Display for Displayable {\n",
                "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n",
                "        write!(f, \"{}\", self.0)\n",
                "    }\n",
                "}\n",
                "\n",
                "trait CustomHook {\n",
                "    fn on_event(&self) -> usize;\n",
                "}\n",
                "impl CustomHook for Displayable {\n",
                "    fn on_event(&self) -> usize { self.0 }\n",
                "}\n",
                "\n",
                "struct HrtbOwner<F>(F);\n",
                "impl<F: for<'a> Fn(&'a str)> HrtbOwner<F> {\n",
                "    fn dead_inherent_on_hrtb(&self) {}\n",
                "}\n",
                "\n",
                "#[no_mangle]\n",
                "pub extern \"C\" fn ffi_callback() -> i32 { 0 }\n",
                "\n",
                "#[serde(default = \"serde_default_port\")]\n",
                "struct SerdeCfg { port: u16 }\n",
                "fn serde_default_port() -> u16 { 8080 }\n",
                "\n",
                "#[cfg(not(test))]\n",
                "fn prod_only_dead() -> usize { 7 }\n",
                "\n",
                "#[cfg(test)]\n",
                "fn standalone_cfg_test_helper() -> usize { 10 }\n",
                "\n",
                "#[cfg(test)]\n",
                "mod custom_test_helpers {\n",
                "    pub fn never_flag_me() -> usize { 11 }\n",
                "}\n",
                "\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    fn local_test_fixture() -> usize { 12 }\n",
                "    #[test]\n",
                "    fn runs_cleanly() {\n",
                "        assert_eq!(local_test_fixture(), 12);\n",
                "    }\n",
                "}\n",
                "\n",
                "fn live_helper() -> usize { used_macro!() }\n",
                "\n",
                "fn main() {\n",
                "    let _ = format!(\"{USED_FMT_CONST}\");\n",
                "    let _ = LiveViaMethod::invoke_me() + live_helper();\n",
                "    let d = Displayable(1);\n",
                "    let _ = format!(\"{d}\");\n",
                "    let _: Option<SerdeCfg> = None;\n",
                "    let _: Option<HrtbOwner<fn(&str)>> = None;\n",
                "}\n",
            ),
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let report = build_unused(&ws, &index);

        let priv_map: BTreeMap<&str, (&str, &str)> = report
            .private
            .iter()
            .map(|i| (i.name.as_str(), (i.kind.as_str(), i.visibility.as_str())))
            .collect();
        let exp_map: BTreeMap<&str, (&str, &str)> = report
            .exported
            .iter()
            .map(|i| (i.name.as_str(), (i.kind.as_str(), i.visibility.as_str())))
            .collect();

        // Expected private / crate-internal unused symbols.
        assert_eq!(priv_map.get("dead_private"), Some(&("function", "private")));
        assert_eq!(
            priv_map.get("dead_commented_fn"),
            Some(&("function", "private"))
        );
        assert_eq!(
            priv_map.get("dead_recursive"),
            Some(&("function", "private"))
        );
        assert_eq!(
            priv_map.get("dead_crate_internal"),
            Some(&("function", "internal"))
        );
        assert_eq!(
            priv_map.get("dead_super_internal"),
            Some(&("function", "internal"))
        );
        assert_eq!(priv_map.get("DEAD_CONST"), Some(&("constant", "private")));
        assert_eq!(priv_map.get("dead_macro"), Some(&("macro", "private")));
        assert_eq!(
            priv_map.get("DeadPlainStruct"),
            Some(&("struct", "private"))
        );
        assert_eq!(
            priv_map.get("DeadStruct::dead_method"),
            Some(&("method", "private"))
        );
        assert_eq!(
            priv_map.get("HrtbOwner::dead_inherent_on_hrtb"),
            Some(&("method", "private"))
        );
        assert_eq!(
            priv_map.get("prod_only_dead"),
            Some(&("function", "private"))
        );

        // Expected exported unused symbols.
        assert_eq!(
            exp_map.get("dead_exported_api"),
            Some(&("function", "exported"))
        );

        // None of the excluded symbols may appear in either tier.
        let all_names: BTreeSet<&str> = priv_map.keys().chain(exp_map.keys()).copied().collect();
        for excluded in [
            "main",
            "build_helper",
            "live_helper",
            "USED_FMT_CONST",
            "used_macro",
            "LiveViaMethod",
            "LiveViaMethod::invoke_me",
            "Displayable",
            "Displayable::fmt",
            "CustomHook",
            "CustomHook::on_event",
            "Displayable::on_event",
            "ffi_callback",
            "SerdeCfg",
            "serde_default_port",
            "standalone_cfg_test_helper",
            "custom_test_helpers::never_flag_me",
            "tests::local_test_fixture",
            "tests::runs_cleanly",
        ] {
            assert!(
                !all_names.contains(excluded),
                "{excluded} should be excluded from unused report: {all_names:?}"
            );
        }
    }

    #[test]
    fn map_unused_polyglot_text_json_and_budget_prioritize_private_over_exported() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        let long_dead_name = "dead_private_function_with_an_extremely_long_identifier_exceeding_eighty_bytes_for_truncation_check";
        assert!(long_dead_name.len() > NAME_BYTES);
        write(
            "src/service.py",
            &format!(
                concat!(
                    "from fastapi import APIRouter\n",
                    "router = APIRouter()\n",
                    "class Box:\n",
                    "    def __repr__(self):\n",
                    "        return 'Box'\n",
                    "class UsedViaMethod:\n",
                    "    def active_step(self):\n",
                    "        return 7\n",
                    "@router.get('/api/items')\n",
                    "def list_items(worker):\n",
                    "    return _live_helper() + worker.active_step()\n",
                    "def _live_helper():\n",
                    "    return 1\n",
                    "def _{long_dead_name}():\n",
                    "    return 2\n",
                    "def unused_public_py():\n",
                    "    return 3\n",
                ),
                long_dead_name = long_dead_name,
            ),
        );
        write(
            "src/ui.ts",
            concat!(
                "function deadLocalTs() { return 1; }\n",
                "export function deadExportedTs() { return 2; }\n",
                "export class Widget {\n",
                "  constructor() {}\n",
                "  render() { return 'ok'; }\n",
                "}\n",
            ),
        );
        write(
            "src/server.go",
            concat!(
                "package main\n",
                "func init() {}\n",
                "func main() {}\n",
                "type Handler struct{}\n",
                "func (Handler) ServeHTTP() {}\n",
                "func deadLowerGo() {}\n",
                "func DeadUpperGo() {}\n",
            ),
        );
        write(
            "db/schema.sql",
            "CREATE TABLE unused_table (id INTEGER PRIMARY KEY);\n",
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let report = build_unused(&ws, &index);

        let priv_names: BTreeSet<&str> = report.private.iter().map(|i| i.name.as_str()).collect();
        let exp_names: BTreeSet<&str> = report.exported.iter().map(|i| i.name.as_str()).collect();
        let full_py_priv = format!("_{long_dead_name}");
        assert!(priv_names.contains(full_py_priv.as_str()), "{priv_names:?}");
        assert!(priv_names.contains("deadLocalTs"), "{priv_names:?}");
        assert!(priv_names.contains("deadLowerGo"), "{priv_names:?}");
        assert!(exp_names.contains("unused_public_py"), "{exp_names:?}");
        assert!(exp_names.contains("deadExportedTs"), "{exp_names:?}");
        assert!(exp_names.contains("DeadUpperGo"), "{exp_names:?}");

        for excluded in [
            "list_items",
            "_live_helper",
            "UsedViaMethod",
            "UsedViaMethod::active_step",
            "Box::__repr__",
            "Widget::constructor",
            "Widget::render",
            "init",
            "main",
            "Handler::ServeHTTP",
            "unused_table",
        ] {
            assert!(
                !priv_names.contains(excluded) && !exp_names.contains(excluded),
                "{excluded} leaked into unused report"
            );
        }

        // Full text output format and clipped display name.
        let (full_text, sp, se) = format_unused_text(&report, "justless", 4096);
        assert_eq!(sp, report.private.len());
        assert_eq!(se, report.exported.len());
        assert!(full_text.starts_with("Unused symbols: "), "{full_text}");
        assert!(full_text.contains("Note: static graph only"), "{full_text}");
        assert!(full_text.contains("Private / internal · "), "{full_text}");
        assert!(
            full_text.contains("Exported · ") && full_text.contains("(may be external API)"),
            "{full_text}"
        );
        assert!(full_text.contains("… [function] :L"), "{full_text}");
        assert!(
            full_text.contains("Next: justless query SYMBOL or expand FILE L10-20"),
            "{full_text}"
        );

        // JSON preserves exact untruncated symbol names and required fields.
        let (json_out, _, _) = format_unused_json(&report, "justless", 4096);
        assert_eq!(json_out["total"], report.total());
        assert_eq!(json_out["private_count"], report.private.len());
        assert_eq!(json_out["exported_count"], report.exported.len());
        assert_eq!(json_out["files"], report.total_files);
        assert_eq!(json_out["caveat"], UNUSED_CAVEAT);
        assert_eq!(json_out["capped"], false);
        let py_item = json_out["private"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == full_py_priv)
            .expect("full untruncated private name in JSON");
        assert_eq!(py_item["file"], "src/service.py");
        assert_eq!(py_item["kind"], "function");
        assert_eq!(py_item["visibility"], "private");
        assert!(py_item["line"].as_u64().unwrap() >= 1);
        assert!(py_item["end_line"].as_u64().unwrap() >= py_item["line"].as_u64().unwrap());

        // Tight budget stays <= budget and prioritizes Private / internal first.
        let (tight_text, tight_p, tight_e) = format_unused_text(&report, "justless", 480);
        assert!(
            tight_text.len() <= 480,
            "tight text exceeded budget: {} bytes:\n{tight_text}",
            tight_text.len()
        );
        assert!(tight_p >= 1, "expected private items first:\n{tight_text}");
        assert!(
            tight_e < report.exported.len(),
            "tight budget should clip exported tier:\n{tight_text}"
        );
        assert!(
            tight_text.contains("… +") || tight_text.contains("Not shown: Exported"),
            "expected omission count under tight budget:\n{tight_text}"
        );

        // Clean repo with zero unused symbols prints `Unused symbols: none`.
        let (_clean_dir, clean_idx) = write_repo(&[(
            "src/app.py",
            "def _helper():\n    return 1\n\ndef main():\n    return _helper()\n",
        )]);
        let clean_ws = Workspace::discover(Some(_clean_dir.path())).unwrap();
        let clean_report = build_unused(&clean_ws, &clean_idx);
        assert_eq!(clean_report.total(), 0);
        let (clean_text, _, _) = format_unused_text(&clean_report, "justless", 2400);
        assert_eq!(clean_text, "Unused symbols: none\n");
        let (clean_json, _, _) = format_unused_json(&clean_report, "justless", 2400);
        assert_eq!(clean_json["total"], 0);
        assert_eq!(clean_json["private"], json!([]));
        assert_eq!(clean_json["exported"], json!([]));
    }

    #[test]
    fn map_html_embeds_unused_panel_prioritizes_private_and_escapes_xss() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"html_unused\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/main.rs",
            concat!(
                "fn dead_private() -> usize { 1 }\n",
                "pub(crate) fn dead_internal() -> usize { 2 }\n",
                "pub fn dead_exported() -> usize { 3 }\n",
                "fn live_helper() -> usize { 4 }\n",
                "fn main() { let _ = live_helper(); }\n",
            ),
        );
        write(
            "app/worker.py",
            concat!(
                "def _dead_py_priv():\n    return 1\n",
                "def dead_py_exported():\n    return 2\n",
            ),
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let rendered =
            build_html_with_workspace(Some(&ws), &index, "unused-html", "justless", None, None);
        let html = &rendered.html;

        // Offline, zero-CDN, zero-innerHTML, exactly 2 closing script tags.
        assert!(!html.contains("http://") && !html.contains("https://"));
        assert!(!html.contains("<script src") && !html.contains("<link "));
        assert!(!html.contains("innerHTML"));
        assert_eq!(html.matches("</script>").count(), 2);

        // Unused toolbar button, empty-state text, and CLI copy helpers present.
        assert!(html.contains(r#"id="unusedBtn""#));
        assert!(html.contains("No unreferenced symbols detected"));
        assert!(html.contains("Copy query"));
        assert!(html.contains("Copy expand"));

        let payload = extract_embedded_json(html);
        assert_eq!(payload["summary"]["unused"], 5, "{payload:#}");
        assert_eq!(payload["summary"]["unused_private_count"], 3, "{payload:#}");
        assert_eq!(
            payload["summary"]["unused_exported_count"], 2,
            "{payload:#}"
        );
        let unused_items = payload["unused"].as_array().unwrap();
        assert_eq!(unused_items.len(), 5, "{unused_items:?}");

        // Private/internal items precede exported items.
        let vis_order: Vec<&str> = unused_items
            .iter()
            .map(|u| u["visibility"].as_str().unwrap())
            .collect();
        let first_exported = vis_order
            .iter()
            .position(|&v| v == "exported")
            .expect("exported items present");
        assert_eq!(
            first_exported, 3,
            "expected 3 private/internal first: {vis_order:?}"
        );
        assert!(
            vis_order[..first_exported]
                .iter()
                .all(|&v| v == "private" || v == "internal"),
            "{vis_order:?}"
        );
        assert!(
            vis_order[first_exported..].iter().all(|&v| v == "exported"),
            "{vis_order:?}"
        );

        // Plotted unused symbols link directly to their canvas node and carry `unused` visibility.
        let dead_priv = unused_items
            .iter()
            .find(|u| u["name"] == "dead_private")
            .expect("dead_private in unused list");
        assert_eq!(dead_priv["visibility"], "private");
        assert_eq!(dead_priv["kind"], "function");
        assert_eq!(dead_priv["file"], "src/main.rs");
        let node_idx = dead_priv["node"].as_u64().expect("linked to plotted node") as usize;
        assert_eq!(payload["nodes"][node_idx]["name"], "dead_private");
        assert_eq!(payload["nodes"][node_idx]["unused"], "private");
        assert!(
            !unused_items
                .iter()
                .any(|u| u["name"] == "live_helper" || u["name"] == "main"),
            "live symbols must not appear in unused list: {unused_items:?}"
        );

        // Adversarial XSS payload in unused symbol name & file path is safely escaped.
        let mut hostile_index = index;
        let xss = "</script><img src=x onerror=alert(1)><!--";
        let hostile_file = format!("src/{xss}.rs");
        if let Some(content) = hostile_index.files.remove("src/main.rs") {
            hostile_index.files.insert(hostile_file.clone(), content);
        }
        for def in &mut hostile_index.definitions {
            if def.location.file == "src/main.rs" {
                def.location.file = hostile_file.clone();
                if def.qualified.ends_with("::dead_private") {
                    def.qualified = format!("html_unused_bin::{xss}");
                }
            }
        }
        for edge in &mut hostile_index.edges {
            if edge.location.file == "src/main.rs" {
                edge.location.file = hostile_file.clone();
            }
        }
        let hostile_html = render_html(&hostile_index, xss, "justless", None);
        assert!(!hostile_html.contains(xss));
        assert!(!hostile_html.contains("<img src=x"));
        assert!(!hostile_html.contains("<!--"));
        assert_eq!(hostile_html.matches("</script>").count(), 2);
        let hostile_payload = extract_embedded_json(&hostile_html);
        assert!(
            hostile_payload["unused"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["file"] == hostile_file && u["name"] == xss),
            "hostile unused symbol must round-trip losslessly: {hostile_payload:#}"
        );

        // Clean repo with 0 unused symbols embeds empty unused array and 0 counts.
        let clean_dir = TempDir::new().unwrap();
        let clean_root = clean_dir.path().canonicalize().unwrap();
        fs::create_dir_all(clean_root.join("src")).unwrap();
        fs::write(
            clean_root.join("src/app.py"),
            "def _helper():\n    return 1\n\ndef main():\n    return _helper()\n",
        )
        .unwrap();
        let clean_ws = Workspace::discover(Some(&clean_root)).unwrap();
        let clean_idx = Index::open(&clean_ws).unwrap();
        let clean_html =
            build_html_with_workspace(Some(&clean_ws), &clean_idx, "clean", "justless", None, None)
                .html;
        let clean_payload = extract_embedded_json(&clean_html);
        assert_eq!(clean_payload["summary"]["unused"], 0);
        assert_eq!(clean_payload["summary"]["unused_private_count"], 0);
        assert_eq!(clean_payload["summary"]["unused_exported_count"], 0);
        assert_eq!(clean_payload["unused"], json!([]));

        // Bounding: >HTML_MAX_UNUSED items cap payload to HTML_MAX_UNUSED, private first.
        let cap_dir = TempDir::new().unwrap();
        let cap_root = cap_dir.path().canonicalize().unwrap();
        fs::create_dir_all(cap_root.join("src")).unwrap();
        let mut many_py = String::new();
        for i in 0..60 {
            many_py.push_str(&format!("def _priv_{i:02}():\n    return {i}\n"));
            many_py.push_str(&format!("def pub_{i:02}():\n    return {i}\n"));
        }
        fs::write(cap_root.join("src/many.py"), &many_py).unwrap();
        let cap_ws = Workspace::discover(Some(&cap_root)).unwrap();
        let cap_idx = Index::open(&cap_ws).unwrap();
        let cap_html =
            build_html_with_workspace(Some(&cap_ws), &cap_idx, "capped", "justless", None, None)
                .html;
        let cap_payload = extract_embedded_json(&cap_html);
        assert_eq!(cap_payload["summary"]["unused"], 120);
        assert_eq!(cap_payload["summary"]["unused_private_count"], 60);
        assert_eq!(cap_payload["summary"]["unused_exported_count"], 60);
        let cap_items = cap_payload["unused"].as_array().unwrap();
        assert_eq!(cap_items.len(), HTML_MAX_UNUSED);
        assert_eq!(
            cap_items
                .iter()
                .filter(|u| u["visibility"] == "private")
                .count(),
            60,
            "all 60 private items should be kept before exported items"
        );
        assert_eq!(
            cap_items
                .iter()
                .filter(|u| u["visibility"] == "exported")
                .count(),
            HTML_MAX_UNUSED - 60
        );
    }

    #[test]
    fn map_html_changed_flags_coverage_gaps_and_leaves_tested_symbols_unmarked() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "src/pricing.py",
            concat!(
                "def tested_calc(x):\n    return x * 2\n\n",
                "def untested_discount(x):\n    return x - 1\n\n",
                "def main():\n    return tested_calc(1)\n",
            ),
        );
        write(
            "src/api.py",
            "from src.pricing import tested_calc\n\ndef handle_quote():\n    return tested_calc(10)\n",
        );
        write(
            "tests/test_api.py",
            "from src.api import handle_quote\n\ndef test_handle_quote():\n    assert handle_quote() == 20\n",
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let tested_id = index.select("tested_calc").unwrap();
        let untested_id = index.select("untested_discount").unwrap();
        let test_id = index.select("test_handle_quote").unwrap();
        let main_id = index.select("main").unwrap();

        let view = ChangedView {
            against: "HEAD".into(),
            files: 2,
            seeds: vec![tested_id, untested_id, test_id, main_id],
            note: None,
        };
        let rendered =
            build_html_with_workspace(Some(&ws), &index, "gap-demo", "justless", None, Some(&view));
        let html = &rendered.html;

        assert!(!html.contains("http://") && !html.contains("https://"));
        assert!(!html.contains("innerHTML"));
        assert_eq!(html.matches("</script>").count(), 2);
        assert!(html.contains("Coverage gaps ("));
        assert!(html.contains("coverage gap · 0 tests"));

        let payload = extract_embedded_json(html);
        assert_eq!(
            payload["summary"]["changes"]["coverage_gaps"], 1,
            "{payload:#}"
        );

        let nodes = payload["nodes"].as_array().unwrap();
        let by_name = |sym: &str| {
            nodes
                .iter()
                .find(|n| n["name"] == sym)
                .unwrap_or_else(|| panic!("missing node {sym}: {nodes:?}"))
        };
        let gap_node = by_name("untested_discount");
        assert_eq!(gap_node["role"], "changed");
        assert_eq!(gap_node["coverage_gap"], true);

        let tested_node = by_name("tested_calc");
        assert_eq!(tested_node["role"], "changed");
        assert!(
            tested_node.get("coverage_gap").is_none(),
            "tested changed symbol must not be marked as a coverage gap: {tested_node}"
        );

        let test_node = by_name("test_handle_quote");
        assert_eq!(test_node["role"], "changed");
        assert!(
            test_node.get("coverage_gap").is_none(),
            "changed test symbol must not be marked as a coverage gap: {test_node}"
        );

        let main_node = by_name("main");
        assert_eq!(main_node["role"], "changed");
        assert!(
            main_node.get("coverage_gap").is_none(),
            "changed main entrypoint must not be marked as a coverage gap: {main_node}"
        );
    }

    #[test]
    fn map_idl_languages_proto_cycles_and_zero_unused_false_positives() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"idl_map_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            "fn truly_unused_helper() -> u32 { 1 }\npub fn entry() -> u32 { 2 }\n",
        );
        write(
            "proto/a.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import \"b.proto\";\n",
                "service OrderService {\n",
                "  rpc CreateOrder(OrderA) returns (OrderB);\n",
                "}\n",
                "message OrderA { OrderB peer = 1; }\n",
                "enum ProtoStatus { PROTO_STATUS_UNSPECIFIED = 0; }\n",
            ),
        );
        write(
            "proto/b.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import \"a.proto\";\n",
                "message OrderB { OrderA back = 1; }\n",
            ),
        );
        write(
            "schema/api.graphql",
            concat!(
                "interface Node { id: ID! }\n",
                "type GqlOrder implements Node { id: ID! }\n",
                "enum GqlStatus { OPEN CLOSED }\n",
                "union GqlResult = GqlOrder\n",
                "type Query { orders: [GqlOrder!]! }\n",
                "type Mutation { closeOrder(id: ID!): GqlOrder! }\n",
            ),
        );
        write(
            "prisma/schema.prisma",
            concat!(
                "model PrismaOrder { id Int @id status PrismaStatus }\n",
                "enum PrismaStatus { NEW DONE }\n",
                "type PrismaAddress { city String }\n",
                "view ActivePrismaOrder { id Int }\n",
            ),
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        // 1. Language labels are reported for all three IDL schema languages.
        assert_eq!(language("proto/a.proto"), Some("Protobuf"));
        assert_eq!(language("schema/api.graphql"), Some("GraphQL"));
        assert_eq!(language("schema/api.gql"), Some("GraphQL"));
        assert_eq!(language("prisma/schema.prisma"), Some("Prisma"));
        let (_, _, _, summary) = build(&index, 4096);
        let langs = summary["languages"].as_object().unwrap();
        assert_eq!(langs.get("Protobuf").and_then(Value::as_u64), Some(2));
        assert_eq!(langs.get("GraphQL").and_then(Value::as_u64), Some(1));
        assert_eq!(langs.get("Prisma").and_then(Value::as_u64), Some(1));
        assert_eq!(
            summary["import_cycle_sccs"].as_u64(),
            Some(1),
            "circular .proto import must be surfaced in map summary: {summary:?}"
        );

        // 2. `map --cycles` detects the circular `.proto` import chain.
        let (cycle_header, cycle_sections, cycle_summary) = build_cycles(&ws, &index);
        assert_eq!(cycle_summary["scc_count"].as_u64(), Some(1));
        assert_eq!(cycle_summary["affected_files"].as_u64(), Some(2));
        assert!(
            cycle_header[0].contains("1 cycle"),
            "unexpected cycle header: {cycle_header:?}"
        );
        assert!(
            cycle_sections[0].lines[0]
                .contains("proto/a.proto:2 → proto/b.proto:2 → proto/a.proto"),
            "unexpected cycle line: {:?}",
            cycle_sections[0].lines
        );

        // 3. `map --unused` produces ZERO false positives on `.proto`, `.graphql`, `.prisma`,
        //    while still flagging the real unused private Rust helper.
        let unused_report = build_unused(&ws, &index);
        let unused_names: BTreeSet<&str> = unused_report
            .private
            .iter()
            .chain(&unused_report.exported)
            .map(|item| item.name.as_str())
            .collect();
        assert!(
            unused_names.contains("truly_unused_helper"),
            "real unused Rust helper should still be reported: {unused_names:?}"
        );
        for idl_sym in [
            "OrderService",
            "CreateOrder",
            "OrderA",
            "OrderB",
            "ProtoStatus",
            "Node",
            "GqlOrder",
            "GqlStatus",
            "GqlResult",
            "Query",
            "orders",
            "Mutation",
            "closeOrder",
            "PrismaOrder",
            "PrismaStatus",
            "PrismaAddress",
            "ActivePrismaOrder",
        ] {
            assert!(
                !unused_names.contains(idl_sym),
                "IDL schema symbol {idl_sym} must not be flagged as unused: {unused_names:?}"
            );
        }
    }

    #[test]
    fn map_openapi_language_cycles_and_zero_unused_false_positives() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"oa_map_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            "fn truly_unused_rust_fn() -> u32 { 1 }\npub fn entry() -> u32 { 2 }\n",
        );
        write(
            "api/orders.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "paths:\n",
                "  /api/orders/{id}:\n",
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
                "        peer:\n",
                "          $ref: './billing.yaml#/components/schemas/BillingRef'\n",
                "    UnusedOpenApiSchema:\n",
                "      type: object\n",
            ),
        );
        write(
            "api/billing.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "components:\n",
                "  schemas:\n",
                "    BillingRef:\n",
                "      type: object\n",
                "      properties:\n",
                "        order:\n",
                "          $ref: './orders.yaml#/components/schemas/Order'\n",
            ),
        );
        write(
            "api/swagger.json",
            r##"{"swagger": "2.0", "paths": {"/ping": {"get": {"operationId": "pingHealth"}}}, "definitions": {"HealthResp": {"type": "object"}}}"##,
        );
        // Normal YAML/JSON files must NOT be counted as OpenAPI.
        write(
            "package.json",
            "{\"name\": \"demo\", \"dependencies\": {\"swagger\": \"2.0.0\"}}\n",
        );
        write(
            ".github/workflows/ci.yml",
            "name: CI\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n",
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        // 1. Language summary counts the 3 OpenAPI/Swagger specs only.
        let (_, _, _, summary) = build(&index, 4096);
        let langs = summary["languages"].as_object().unwrap();
        assert_eq!(
            langs.get("OpenAPI").and_then(Value::as_u64),
            Some(3),
            "{langs:?}"
        );

        // 2. `map --cycles` detects circular OpenAPI `$ref` imports.
        let (cycle_header, cycle_sections, cycle_summary) = build_cycles(&ws, &index);
        assert_eq!(cycle_summary["scc_count"].as_u64(), Some(1));
        assert!(cycle_header[0].contains("1 cycle"), "{cycle_header:?}");
        assert!(
            cycle_sections[0].lines[0].contains("api/billing.yaml")
                && cycle_sections[0].lines[0].contains("api/orders.yaml"),
            "{:?}",
            cycle_sections[0].lines
        );

        // 3. `map --unused` has ZERO false positives on OpenAPI endpoints and schemas,
        //    while still flagging the real unused private Rust helper.
        let unused_report = build_unused(&ws, &index);
        let unused_names: BTreeSet<&str> = unused_report
            .private
            .iter()
            .chain(&unused_report.exported)
            .map(|item| item.name.as_str())
            .collect();
        assert!(
            unused_names.contains("truly_unused_rust_fn"),
            "real unused Rust helper should still be reported: {unused_names:?}"
        );
        for oa_sym in [
            "getOrder",
            "Order",
            "UnusedOpenApiSchema",
            "BillingRef",
            "pingHealth",
            "HealthResp",
        ] {
            assert!(
                !unused_names.contains(oa_sym),
                "OpenAPI symbol {oa_sym} must not be flagged as unused: {unused_names:?}"
            );
        }
    }

    #[test]
    fn map_html_highlights_cycle_overlay_schema_layer_badges_shortcuts_and_escapes_xss() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"multilayer\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("src/lib.rs", "pub fn rust_entry() -> u32 { 1 }\n");
        // OpenAPI spec with both an HTTP endpoint AND a circular $ref to api/billing.yaml.
        write(
            "api/orders.yaml",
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
                "        billing:\n",
                "          $ref: './billing.yaml#/components/schemas/BillingRef'\n",
            ),
        );
        write(
            "api/billing.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "components:\n",
                "  schemas:\n",
                "    BillingRef:\n",
                "      type: object\n",
                "      properties:\n",
                "        order:\n",
                "          $ref: './orders.yaml#/components/schemas/Order'\n",
            ),
        );
        write(
            "proto/orders.proto",
            "syntax = \"proto3\";\nservice OrderRpc { rpc GetOrder (ProtoOrder) returns (ProtoOrder); }\nmessage ProtoOrder { string id = 1; }\n",
        );
        write(
            "schema/api.graphql",
            "type Query { order(id: ID!): GqlOrder }\ntype GqlOrder { id: ID! }\n",
        );
        write("prisma/schema.prisma", "model PrismaOrder { id Int @id }\n");
        write(
            "db/schema.sql",
            "CREATE TABLE purchase_orders (id INTEGER PRIMARY KEY);\n",
        );
        write(
            "backend/orders.py",
            concat!(
                "from fastapi import APIRouter\n",
                "router = APIRouter(prefix=\"/api/v1\")\n\n",
                "@router.get(\"/orders/{order_id}\")\n",
                "def get_order_handler(order_id: str):\n",
                "    return db.execute(\"SELECT id FROM purchase_orders\")\n",
            ),
        );

        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();
        let rendered =
            build_html_with_workspace(Some(&ws), &index, "multilayer-demo", "justless", None, None);
        let html = &rendered.html;

        // 1. Offline, zero-CDN, zero-innerHTML, CSP-hardened, exactly 2 closing script tags.
        assert!(!html.contains("http://") && !html.contains("https://"));
        assert!(!html.contains("<script src") && !html.contains("<link "));
        assert!(!html.contains("innerHTML"));
        assert!(html.contains("Content-Security-Policy"));
        assert_eq!(html.matches("</script>").count(), 2);

        // 2. Import Cycles overlay badge, API / Schema layer pills & legend, and `/` + `Escape` shortcuts.
        assert!(html.contains(r#"id="cycleOverlay""#));
        assert!(html.contains("Import Cycles: "));
        assert!(html.contains("has-cycles"));
        assert!(html.contains("API / Schema ("));
        assert!(html.contains("Languages & Layers"));
        assert!(html.contains("layer-api"));
        assert!(html.contains("layer-schema"));
        assert!(html.contains("e.key === '/'"));
        assert!(html.contains("searchEl.focus()"));
        assert!(html.contains("e.key === 'Escape'"));
        assert!(html.contains("state.layer !== null"));

        // 3. Embedded JSON payload carries cycle summary/edges AND all API/Schema layer metadata.
        let payload = extract_embedded_json(html);
        assert!(
            payload["summary"]["cycles"].as_u64().unwrap_or(0) >= 1,
            "{payload:#}"
        );
        let schema_layers = payload["summary"]["schema_layers"].as_array().unwrap();
        let layer_pairs: Vec<(&str, &str)> = schema_layers
            .iter()
            .map(|v| (v["lang"].as_str().unwrap(), v["layer"].as_str().unwrap()))
            .collect();
        for expected in [
            ("OpenAPI", "api"),
            ("GraphQL", "api"),
            ("Protobuf", "api"),
            ("Prisma", "schema"),
        ] {
            assert!(
                layer_pairs.contains(&expected),
                "missing schema layer {expected:?} in {layer_pairs:?}"
            );
        }
        if Grammar::Sql.is_available() {
            assert!(
                layer_pairs.contains(&("SQL", "schema")),
                "missing SQL schema layer in {layer_pairs:?}"
            );
        }
        // Verify architectural order (API layers before Schema layers).
        let first_schema_pos = layer_pairs
            .iter()
            .position(|(_, layer)| *layer == "schema")
            .unwrap();
        assert!(
            layer_pairs[..first_schema_pos]
                .iter()
                .all(|(_, layer)| *layer == "api"),
            "expected API layers ahead of schema layers: {layer_pairs:?}"
        );

        let nodes = payload["nodes"].as_array().unwrap();
        let oa_node = nodes.iter().find(|n| n["name"] == "getOrder").unwrap();
        assert_eq!(oa_node["lang"], "OpenAPI");
        assert_eq!(oa_node["layer"], "api");
        let proto_node = nodes.iter().find(|n| n["lang"] == "Protobuf").unwrap();
        assert_eq!(proto_node["layer"], "api");
        let gql_node = nodes.iter().find(|n| n["lang"] == "GraphQL").unwrap();
        assert_eq!(gql_node["layer"], "api");
        let prisma_node = nodes.iter().find(|n| n["lang"] == "Prisma").unwrap();
        assert_eq!(prisma_node["layer"], "schema");
        if Grammar::Sql.is_available() {
            let sql_node = nodes
                .iter()
                .find(|n| n["name"] == "purchase_orders")
                .unwrap();
            assert_eq!(sql_node["lang"], "SQL");
            assert_eq!(sql_node["layer"], "schema");
        }
        let rust_node = nodes.iter().find(|n| n["name"] == "rust_entry").unwrap();
        assert!(
            rust_node.get("layer").is_none(),
            "regular code nodes should not carry a schema layer tag: {rust_node}"
        );

        let edges = payload["edges"].as_array().unwrap();
        assert!(
            edges.iter().any(|e| e["cycle"] == true),
            "expected circular OpenAPI $ref edges highlighted in graph: {edges:?}"
        );

        // 4. Adversarial XSS payload in title, OpenAPI endpoint, and cycle path stays airtight.
        let mut hostile_index = index;
        let xss = "</script><img src=x onerror=alert(1)><!--";
        for def in &mut hostile_index.definitions {
            if def.qualified.ends_with("::getOrder") {
                def.qualified = format!("api/orders.yaml::{xss}");
            }
        }
        let hostile_html = render_html(&hostile_index, xss, "justless", None);
        assert!(!hostile_html.contains(xss));
        assert!(!hostile_html.contains("<img src=x"));
        assert!(!hostile_html.contains("<!--"));
        assert_eq!(hostile_html.matches("</script>").count(), 2);
        let hostile_payload = extract_embedded_json(&hostile_html);
        assert!(
            hostile_payload["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["name"] == xss && n["layer"] == "api"),
            "hostile OpenAPI node must round-trip safely through JSON: {hostile_payload:#}"
        );

        // 5. Cycle-free repo reports 0 cycles and keeps cycle overlay hidden.
        let (_clean_dir, clean_idx) = write_repo(&[(
            "src/lib.rs",
            "pub fn helper() -> u32 { 1 }\npub fn main_entry() -> u32 { helper() }\n",
        )]);
        let clean_html = render_html(&clean_idx, "clean-dag", "justless", None);
        let clean_payload = extract_embedded_json(&clean_html);
        assert_eq!(clean_payload["summary"]["cycles"], 0);
        assert_eq!(clean_payload["summary"]["schema_layers"], json!([]));
    }

    #[test]
    fn map_asyncapi_language_cycles_html_and_zero_unused_false_positives() {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, content: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[package]\nname = \"asyncapi_map\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "src/lib.rs",
            "fn truly_unused_rust_fn() -> u32 { 1 }\npub fn entry() -> u32 { 2 }\n",
        );
        write(
            "events/orders.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "channels:\n",
                "  orders.created:\n",
                "    publish:\n",
                "      operationId: publishOrder\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderEvent'\n",
                "components:\n",
                "  messages:\n",
                "    OrderEvent:\n",
                "      payload:\n",
                "        $ref: './billing.yaml#/components/schemas/BillingRef'\n",
                "  schemas:\n",
                "    UnusedAsyncSchema:\n",
                "      type: object\n",
            ),
        );
        write(
            "events/billing.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "components:\n",
                "  schemas:\n",
                "    BillingRef:\n",
                "      $ref: './orders.yaml#/components/schemas/UnusedAsyncSchema'\n",
            ),
        );
        write(
            "package.json",
            "{\"name\":\"web\",\"dependencies\":{\"asyncapi\":\"3.0.0\"}}\n",
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        // 1. Language summary counts the 2 AsyncAPI specs only.
        let (_, _, _, summary) = build(&index, 4096);
        let langs = summary["languages"].as_object().unwrap();
        assert_eq!(langs.get("AsyncAPI").and_then(Value::as_u64), Some(2));
        assert_eq!(langs.get("OpenAPI"), None);

        // 2. `map --cycles` detects circular AsyncAPI `$ref` imports.
        let (cycle_header, cycle_sections, cycle_summary) = build_cycles(&ws, &index);
        assert_eq!(cycle_summary["scc_count"].as_u64(), Some(1));
        assert!(cycle_header[0].contains("1 cycle"), "{cycle_header:?}");
        assert!(
            cycle_sections[0].lines[0].contains("events/billing.yaml")
                && cycle_sections[0].lines[0].contains("events/orders.yaml"),
            "{:?}",
            cycle_sections[0].lines
        );

        // 3. `map --unused` has ZERO false positives on AsyncAPI channels/operations/messages/schemas.
        let unused_report = build_unused(&ws, &index);
        let unused_names: BTreeSet<&str> = unused_report
            .private
            .iter()
            .chain(&unused_report.exported)
            .map(|i| i.name.as_str())
            .collect();
        assert!(
            unused_names.contains("truly_unused_rust_fn"),
            "real unused Rust helper should still be reported: {unused_names:?}"
        );
        for async_sym in [
            "orders.created",
            "publishOrder",
            "OrderEvent",
            "UnusedAsyncSchema",
            "BillingRef",
        ] {
            assert!(
                !unused_names.contains(async_sym),
                "AsyncAPI symbol {async_sym} must not be flagged as unused: {unused_names:?}"
            );
        }

        // 4. `map --html` includes AsyncAPI under the `api` schema layer.
        let html = render_html(&index, "asyncapi-html", "justless", None);
        let payload = extract_embedded_json(&html);
        let layers = payload["summary"]["schema_layers"].as_array().unwrap();
        assert!(
            layers
                .iter()
                .any(|l| l["lang"] == "AsyncAPI" && l["layer"] == "api" && l["files"] == 2),
            "expected AsyncAPI api layer in HTML summary: {layers:?}"
        );
    }

    #[test]
    fn cpp_and_c_header_impl_bridge_has_no_false_unused_or_import_cycles() {
        if !Grammar::Cpp.is_available() || !Grammar::C.is_available() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let write = |rel: &str, body: &str| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        };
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
        write(
            "c/api.h",
            "int compute_tax(int cents);\nint total_with_tax(int cents);\n",
        );
        write(
            "c/api.c",
            concat!(
                "#include \"api.h\"\n",
                "int compute_tax(int cents) { return cents / 10; }\n",
                "int total_with_tax(int cents) { return cents + compute_tax(cents); }\n",
            ),
        );
        write(
            "c/main.c",
            concat!(
                "#include \"api.h\"\n",
                "int main(void) { return total_with_tax(100); }\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        // 1. Bridging `.hpp -> .cpp` and `.h -> .c` must never create false import cycles.
        let (_, _, cycle_summary) = build_cycles(&ws, &index);
        assert_eq!(cycle_summary["scc_count"].as_u64(), Some(0));

        // 2. Neither header declarations nor out-of-line implementations are falsely flagged unused.
        let unused_report = build_unused(&ws, &index);
        let unused_names: BTreeSet<&str> = unused_report
            .private
            .iter()
            .chain(&unused_report.exported)
            .map(|i| i.name.as_str())
            .collect();
        for used in [
            "OrderService",
            "OrderService::create",
            "OrderService::validate",
            "compute_tax",
            "total_with_tax",
        ] {
            assert!(
                !unused_names.contains(used),
                "bridged C/C++ symbol {used} must not be flagged as unused: {unused_names:?}"
            );
        }
    }

    #[test]
    fn map_and_map_html_surface_nextjs_sveltekit_routes_openapi_overlay_and_orm_sql() {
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
                "  /api/items/{id}:\n",
                "    post:\n",
                "      operationId: saveItem\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
            ),
        );
        if Grammar::Sql.is_available() {
            write(
                "db/schema.sql",
                "CREATE TABLE purchase_orders (id INT PRIMARY KEY);\n",
            );
        }
        write(
            "src/app/api/orders/[id]/route.ts",
            concat!(
                "export async function GET() {\n",
                "  return db.selectFrom(\"purchase_orders\").selectAll();\n",
                "}\n",
            ),
        );
        write(
            "src/routes/api/items/[id]/+server.ts",
            "export async function POST() { return Response.json({}); }\n",
        );
        write(
            "src/web/client.ts",
            concat!(
                "export function fetchOrder() { return fetch('/api/orders/42'); }\n",
                "export function submitItem() { return ky.post('/api/items/9', { json: {} }); }\n",
            ),
        );

        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace::discover(Some(&root)).unwrap();
        let index = Index::open(&ws).unwrap();

        // 1. `map --unused` emits ZERO false positives on Next.js/SvelteKit handlers.
        let unused = build_unused(&ws, &index);
        let unused_names: BTreeSet<&str> = unused
            .private
            .iter()
            .chain(&unused.exported)
            .map(|i| i.name.as_str())
            .collect();
        assert!(
            !unused_names.contains("GET") && !unused_names.contains("POST"),
            "Next.js/SvelteKit route handlers must never be flagged unused: {unused_names:?}"
        );

        // 2. `map --explain` surfaces entry point + HTTP route template on Next.js handler.
        let get_id = index
            .select("src/app/api/orders/[id]/route.ts::GET")
            .unwrap();
        let (explain_hdr, _, _, _) = build_explain(&index, get_id, 4096);
        let explain_text = explain_hdr.join("\n");
        assert!(
            explain_text.contains("HTTP route /api/orders/:param"),
            "explain missed HTTP route template:\n{explain_text}"
        );

        // 3. `map --html` API overlay surfaces OpenAPI + Next.js + SvelteKit routes,
        //    keeps route handlers labeled `handler` (not `handler+client`), and tags route edges.
        let rendered =
            build_html_with_workspace(Some(&ws), &index, "next-sk-demo", "justless", None, None);
        let html = &rendered.html;
        assert!(!html.contains("http://") && !html.contains("https://"));
        let payload = extract_embedded_json(html);

        let routes = payload["routes"].as_array().unwrap();
        assert!(
            routes
                .iter()
                .any(|r| r["path"] == "/api/orders/:param" && r["handler_lang"] == "TypeScript"),
            "HTML routes catalog missed Next.js /api/orders/:param: {routes:?}"
        );
        assert!(
            routes
                .iter()
                .any(|r| r["path"] == "/api/items/:param" && r["handler_lang"] == "TypeScript"),
            "HTML routes catalog missed SvelteKit /api/items/:param: {routes:?}"
        );

        let nodes = payload["nodes"].as_array().unwrap();
        let next_node = nodes
            .iter()
            .find(|n| n["file"] == "src/app/api/orders/[id]/route.ts" && n["name"] == "GET")
            .unwrap();
        assert_eq!(
            next_node["route_role"], "handler",
            "Next.js handler linked to OpenAPI endpoint must stay route_role=handler: {next_node}"
        );
        let sk_node = nodes
            .iter()
            .find(|n| n["file"] == "src/routes/api/items/[id]/+server.ts" && n["name"] == "POST")
            .unwrap();
        assert_eq!(
            sk_node["route_role"], "handler",
            "SvelteKit handler linked to OpenAPI endpoint must stay route_role=handler: {sk_node}"
        );
        let oa_node = nodes.iter().find(|n| n["name"] == "getOrder").unwrap();
        assert_eq!(oa_node["lang"], "OpenAPI");
        assert_eq!(oa_node["layer"], "api");

        let edges = payload["edges"].as_array().unwrap();
        assert!(
            edges
                .iter()
                .any(|e| e["route"] == true && e["route_path"] == "/api/orders/:param"),
            "HTML edges missed tagged Next.js HTTP route edge: {edges:?}"
        );
        assert!(
            edges
                .iter()
                .any(|e| e["route"] == true && e["route_path"] == "/api/items/:param"),
            "HTML edges missed tagged SvelteKit HTTP route edge: {edges:?}"
        );

        let schema_layers = payload["summary"]["schema_layers"].as_array().unwrap();
        assert!(
            schema_layers
                .iter()
                .any(|l| l["lang"] == "OpenAPI" && l["layer"] == "api"),
            "HTML schema_layers missed OpenAPI api layer: {schema_layers:?}"
        );
        if Grammar::Sql.is_available() {
            assert!(
                schema_layers
                    .iter()
                    .any(|l| l["lang"] == "SQL" && l["layer"] == "schema"),
                "HTML schema_layers missed SQL schema layer: {schema_layers:?}"
            );
        }
    }
}
