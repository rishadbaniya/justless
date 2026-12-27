//! `justless init --remove`: take Justless back out of a project.
//!
//! Setup records each file it writes in `.justless/setup.json`: a digest of the
//! bytes it wrote and the file as it was without Justless, or that it did not
//! exist. It also records the directories it creates and the clients each `init`
//! set up. A file that still holds exactly what Justless wrote is restored from that
//! record byte for byte. Any other file, such as one edited since, one set up by an
//! older version or one in a fresh clone, is edited in place: only the instruction
//! section, Justless hook handlers, a status line that runs `justless` and the
//! `justless` MCP server are deleted, and every other byte stays.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::ArgMatches;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use toml_edit::{DocumentMut, Item};

use crate::agents::{self, Agent, END, START};
use crate::mcp::Client;
use justless_core::json_edit::{self, Step};
use justless_core::workspace::{Workspace, lock_state, write_json, write_text};

/// Every client `init` sets up, by the name `--agent` takes.
const AGENTS: [&str; 12] = [
    "codex", "claude", "agy", "opencode", "cursor", "gemini", "copilot", "windsurf", "cline",
    "roo", "kiro", "kilo",
];
const RECORD: &str = "setup.json";
const IGNORE_LINE: &str = "/.justless/";
const STATUSLINE_IGNORE_LINE: &str = "/.claude/settings.local.json";
const PLUGIN_HEADER: &str = "// Managed by Justless.";
const FIX: &str = "fix it or delete its justless entries by hand, then run this again";

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<()> {
    // `--agent` defaults to codex for setup. Removal without it covers every client.
    let selected = if matches.occurrences_of("agent") == 0 {
        None
    } else {
        Some(
            matches
                .values_of("agent")
                .into_iter()
                .flatten()
                .map(Agent::parse)
                .collect::<Result<Vec<_>>>()?,
        )
    };
    let purge = matches.is_present("purge");
    ensure!(
        !(purge && selected.is_some()),
        "--purge deletes state that every client shares; run it without --agent"
    );
    // Below the home directory, root discovery can stop at a `~/.justless/` that
    // any command run there creates. The client folders there hold user settings
    // that apply to every project, so only an explicit root reaches them.
    if !matches.is_present("root")
        && let Some(reason) = user_level(&workspace.root)
    {
        bail!(
            "{reason}. Run `justless init --remove` inside a project folder, or pass --root {} to remove Justless from those settings",
            workspace.root.display()
        );
    }
    remove(
        workspace,
        selected.as_deref(),
        matches.is_present("dry-run"),
        purge,
    )
}

/// Why `root` holds the user's own client settings, if it does.
fn user_level(root: &Path) -> Option<String> {
    let directory = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .and_then(|value| PathBuf::from(value).canonicalize().ok())
    };
    if ["HOME", "USERPROFILE"]
        .into_iter()
        .any(|name| directory(name).as_deref() == Some(root))
    {
        return Some(format!(
            "{} is your home directory, where .claude, .codex, .cursor and .gemini hold your user settings",
            root.display()
        ));
    }
    for (name, folder) in [
        ("CLAUDE_CONFIG_DIR", ".claude"),
        ("CODEX_HOME", ".codex"),
        ("GEMINI_CONFIG_DIR", ".gemini"),
        ("KIRO_HOME", ".kiro"),
        ("OPENCODE_CONFIG_DIR", ".opencode"),
    ] {
        if let Some(config) = directory(name)
            && root
                .join(folder)
                .canonicalize()
                .is_ok_and(|dir| dir == config)
        {
            return Some(format!(
                "{folder} in {} is your {name}, which holds your user settings",
                root.display()
            ));
        }
    }
    if let Some(gemini_home) = directory("GEMINI_CLI_HOME")
        && root == gemini_home
    {
        return Some(format!(
            "{} is your GEMINI_CLI_HOME, where .gemini holds your user settings",
            root.display()
        ));
    }
    None
}

fn remove(
    workspace: &Workspace,
    selected: Option<&[Agent]>,
    dry_run: bool,
    purge: bool,
) -> Result<()> {
    // Removal never creates the state directory. It locks out a concurrent setup
    // only when the directory is already there.
    let state = fs::symlink_metadata(&workspace.state).is_ok_and(|meta| meta.is_dir());
    let mut guard = if state && !dry_run {
        Some(lock_state(&workspace.state.join("setup.lock"))?)
    } else {
        None
    };
    let mut record = if state {
        load(workspace)
    } else {
        Record::default()
    };
    let chosen = selected.map_or_else(all_agents, <[Agent]>::to_vec);
    // Every file is read and checked before any is changed.
    let plan = plan(workspace, &chosen, purge, &record).context("nothing was removed")?;
    let mut kept = Vec::new();
    if selected.is_none() && !purge {
        if state {
            kept.push(".justless/");
        }
        let ignore = workspace.root.join(".gitignore");
        if regular_file(&workspace.root, &ignore)?
            && justless_core::text::read_regular_to_string_nofollow(&ignore)
                .is_ok_and(|text| text.lines().any(|line| line.trim() == IGNORE_LINE))
        {
            kept.push("the /.justless/ line in .gitignore");
        }
    }

    for filename in &plan.skipped {
        eprintln!(
            "Skipped {filename}, a link to a file outside the project. Remove the Justless section from its target yourself."
        );
    }
    let root = workspace.root.display();
    if dry_run {
        if plan.is_empty() {
            println!("Nothing to remove in {root}.");
        } else {
            println!("Dry run, nothing changed. Removing Justless from {root} would change:");
        }
        for line in plan.lines(true) {
            println!("  {line}");
        }
        plan.notes(&kept);
        return Ok(());
    }

    let applied = apply(workspace, &plan, &mut guard);
    if purge && applied.error.is_none() {
        justless_core::registry::forget(&workspace.root);
    }
    if state && !applied.state && forget(&mut record, &plan, &applied, &chosen) {
        // A stale entry never matches the edited file, so this is best effort.
        let _ = save(workspace, &record);
    }
    drop(guard);
    let lines = plan.applied(&applied);
    if let Some(error) = applied.error {
        if !lines.is_empty() {
            println!("Removed part of Justless from {root} before an error:");
            for line in &lines {
                println!("  {line}");
            }
        }
        bail!("{error:#}. Fix it and run this command again to finish");
    }
    if plan.is_empty() {
        println!("Nothing to remove in {root}.");
    } else {
        println!("Removed Justless from {root}:");
    }
    for line in &lines {
        println!("  {line}");
    }
    plan.notes(&kept);
    if plan.changes.iter().any(|change| change.config) {
        println!("Start a new agent session so the clients stop loading Justless.");
    }
    Ok(())
}

/// What `apply` got done before it finished or stopped.
#[derive(Default)]
struct Applied {
    /// How many of the planned file changes were made, in order.
    changes: usize,
    directories: Vec<PathBuf>,
    state: bool,
    error: Option<anyhow::Error>,
}

/// Make the planned changes in order, stopping at the first file that fails.
fn apply(workspace: &Workspace, plan: &Plan, guard: &mut Option<fs::File>) -> Applied {
    let mut applied = Applied::default();
    for change in &plan.changes {
        let result = match &change.outcome {
            Outcome::Write(text) => write_text(&change.path, text),
            Outcome::Delete => fs::remove_file(&change.path).map_err(Into::into),
        };
        if let Err(error) = result {
            applied.error = Some(error.context(format!("remove Justless from {}", change.key)));
            break;
        }
        applied.changes += 1;
    }
    // Directories go even after a file failed, since one that still holds that
    // file is not empty and stays.
    for directory in &plan.directories {
        match fs::remove_dir(directory) {
            Ok(()) => applied.directories.push(directory.clone()),
            Err(error) if applied.error.is_none() => {
                let name = key(&plan.root, directory).unwrap_or_default();
                applied.error = Some(anyhow!(error).context(format!("remove {name}/")));
            }
            Err(_) => {}
        }
    }
    if applied.error.is_none()
        && let Some(purge) = plan.state
    {
        // Release the setup lock, which lives in the directory.
        drop(guard.take());
        let result = match purge {
            Purge::Directory => fs::remove_dir_all(&workspace.state),
            Purge::Link => fs::remove_file(&workspace.state),
        };
        match result {
            Ok(()) => applied.state = true,
            Err(error) => applied.error = Some(anyhow!(error).context("delete .justless")),
        }
    }
    applied
}

/// Drop what was removed from the setup record, and the chosen clients from the
/// files they read. Returns whether the record changed.
fn forget(record: &mut Record, plan: &Plan, applied: &Applied, chosen: &[Agent]) -> bool {
    let mut changed = false;
    for change in &plan.changes[..applied.changes] {
        if change.preserve_record_digest
            && let Outcome::Write(text) = &change.outcome
            && let Some(entry) = record.files.get_mut(&change.key)
        {
            entry.digest = digest(text);
            changed = true;
            continue;
        }
        changed |= record.files.remove(&change.key).is_some();
        if change.instructions {
            changed |= record.readers.remove(&change.key).is_some();
        }
    }
    for directory in &applied.directories {
        if let Ok(name) = key(&plan.root, directory) {
            changed |= record.directories.remove(&name);
        }
    }
    for readers in record.readers.values_mut() {
        for &agent in chosen {
            changed |= readers.remove(name(agent));
        }
    }
    record.readers.retain(|_, readers| !readers.is_empty());
    changed
}

// ---------------------------------------------------------------------------
// Setup record

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    files: BTreeMap<String, Written>,
    /// Directories setup created, relative to the root.
    directories: BTreeSet<String>,
    /// The clients `init` set up, by the instructions file each reads.
    readers: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Written {
    /// SHA-256 of the bytes Justless last wrote.
    digest: String,
    /// The file without Justless, or `None` when Justless created it.
    before: Option<String>,
}

impl Written {
    fn restore(&self) -> Outcome {
        match &self.before {
            Some(text) => Outcome::Write(text.clone()),
            None => Outcome::Delete,
        }
    }
}

fn load(workspace: &Workspace) -> Record {
    justless_core::text::read_regular(&workspace.state.join(RECORD))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save(workspace: &Workspace, record: &Record) -> Result<()> {
    write_json(&workspace.state.join(RECORD), record)
}

fn digest(text: &str) -> String {
    justless_core::text::source_digest(text.as_bytes())
}

/// Note that setup is about to replace `path` with `contents`, and the directories
/// it is about to create for it, so call this before creating them. Setup calls
/// this with the setup lock held. A missing record only costs exactness when
/// Justless is removed, so a failure here never stops setup.
pub fn remember(workspace: &Workspace, path: &Path, contents: &str) {
    let _ = try_remember(workspace, path, contents);
}

fn try_remember(workspace: &Workspace, path: &Path, contents: &str) -> Result<()> {
    let root = &workspace.root;
    let file = key(root, path)?;
    let current = match justless_core::text::read_regular_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut record = load(workspace);
    for directory in path.ancestors().skip(1) {
        if directory == root.as_path() || !directory.starts_with(root) {
            break;
        }
        match fs::symlink_metadata(directory) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                record.directories.insert(key(root, directory)?);
            }
            // The ancestors of a directory that exists exist too.
            _ => break,
        }
    }
    let before = match (&current, record.files.get(&file)) {
        (None, _) => None,
        // Justless wrote the current bytes, so the earlier original still applies.
        (Some(text), Some(entry)) if entry.digest == digest(text) => entry.before.clone(),
        // Otherwise the original is the current file without any Justless setup
        // already in it, which is the file itself in the usual case.
        (Some(text), _) => match strip(&file, kind_of(&file), text) {
            Ok(Scan { found: None, .. }) => Some(text.clone()),
            Ok(Scan {
                found: Some(found), ..
            }) => match found.outcome {
                Outcome::Write(text) => Some(text),
                Outcome::Delete => None,
            },
            Err(_) => {
                record.files.remove(&file);
                return save(workspace, &record);
            }
        },
    };
    record.files.insert(
        file,
        Written {
            digest: digest(contents),
            before,
        },
    );
    save(workspace, &record)
}

/// Note the instructions file each client `init` set up reads, so removing another
/// client that shares the file keeps the section while this one is still set up.
/// Claude Code reads the `AGENTS.md` that `CLAUDE.md` imports.
pub fn remember_readers(workspace: &Workspace, clients: &[Agent]) {
    let root = &workspace.root;
    let mut record = load(workspace);
    let mut changed = false;
    let imported = agents::imported_instructions(root, false).map(|(_, target)| target);
    for &agent in clients {
        let path = match &imported {
            Some(target) if agent == Agent::Claude => target.clone(),
            _ => match agents::instructions_file(root, &root.join(agent.instructions_for(root))) {
                Ok(Some(path)) => path,
                _ => continue,
            },
        };
        if let Ok(file) = key(root, &path) {
            changed |= record
                .readers
                .entry(file)
                .or_default()
                .insert(name(agent).to_owned());
        }
    }
    if changed {
        let _ = save(workspace, &record);
    }
}

/// A path relative to the root with `/` separators, as the record and output use.
fn key(root: &Path, path: &Path) -> Result<String> {
    let relative = path
        .strip_prefix(root)
        .with_context(|| format!("{} is outside the project", path.display()))?;
    let parts = relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .with_context(|| format!("unexpected path {}", path.display()))?;
    Ok(parts.join("/"))
}

// ---------------------------------------------------------------------------
// What Justless writes where

#[derive(Clone, Copy, Default)]
struct JsonRules {
    /// A top-level `hooks` object of events.
    hooks: bool,
    /// Antigravity's top-level `justless` hook group.
    group: bool,
    /// Claude Code's `statusLine`.
    status_line: bool,
    /// The object that lists MCP servers.
    servers: Option<&'static str>,
    /// Cursor and Copilot hook files get `"version": 1` when setup creates them.
    versioned: bool,
    /// Only the handlers `init --global` writes, which run `justless hook-… --global`.
    global: bool,
}

#[derive(Clone, Copy)]
enum Kind {
    Instructions,
    Json(JsonRules),
    Toml,
    Plugin,
    Ignore { justless: bool, statusline: bool },
}

fn all_agents() -> Vec<Agent> {
    AGENTS
        .iter()
        .map(|name| Agent::parse(name).expect("known agent"))
        .collect()
}

fn name(agent: Agent) -> &'static str {
    AGENTS
        .into_iter()
        .find(|name| Agent::parse(name).is_ok_and(|parsed| parsed == agent))
        .expect("known agent")
}

/// The MCP client whose project file belongs to an agent. VS Code's file goes with
/// Copilot, the agent harness that reads it. Antigravity CLI's and Windsurf's MCP
/// configs live in user-level files (`~/.gemini/config/mcp_config.json` and
/// `~/.codeium/windsurf/mcp_config.json`) rather than in a project, so project-level
/// `init --remove` leaves them alone (`global::remove` prints a non-destructive note
/// when Antigravity's user-level file still lists `justless`).
fn mcp_client(agent: Agent) -> Option<Client> {
    match agent {
        Agent::Claude => Some(Client::Claude),
        Agent::Cursor => Some(Client::Cursor),
        Agent::Gemini => Some(Client::Gemini),
        Agent::Codex => Some(Client::Codex),
        Agent::Copilot => Some(Client::VsCode),
        Agent::Cline => Some(Client::Cline),
        Agent::Roo => Some(Client::Roo),
        Agent::Kiro => Some(Client::Kiro),
        Agent::Kilo => Some(Client::Kilo),
        Agent::Agy | Agent::OpenCode | Agent::Windsurf => None,
    }
}

/// Every config file `init --hooks` and `mcp --install` write, with its kind and
/// the agent that owns it.
fn catalog() -> Vec<(String, Kind, Agent)> {
    let mut files = Vec::new();
    for agent in all_agents() {
        if agent.has_hooks() {
            let (directory, file) = agent.config();
            let hooks = match agent {
                Agent::OpenCode => Kind::Plugin,
                _ => Kind::Json(JsonRules {
                    hooks: true,
                    group: agent == Agent::Agy,
                    status_line: agent == Agent::Claude,
                    servers: None,
                    versioned: matches!(agent, Agent::Cursor | Agent::Copilot | Agent::Kiro),
                    global: false,
                }),
            };
            files.push((format!("{directory}/{file}"), hooks, agent));
            // A status line can also be a personal setting.
            if agent == Agent::Claude {
                files.push((format!("{directory}/settings.local.json"), hooks, agent));
            }
        }
        if let Some(client) = mcp_client(agent) {
            let kind = match client {
                Client::Codex => Kind::Toml,
                _ => Kind::Json(JsonRules {
                    servers: Some(client.servers_key()),
                    ..JsonRules::default()
                }),
            };
            files.push((client.file().to_owned(), kind, agent));
        }
    }
    files
}

/// Whether `key` is a nested per-agent rules file (such as `.windsurf/rules/justless.md`,
/// `.clinerules/justless.md`, or `.roo/rules/justless.md`) inside an agent-owned directory.
fn is_agent_rules_file(key: &str) -> bool {
    all_agents().into_iter().any(|agent| {
        let file = agent.instructions();
        file.contains('/') && file == key
    })
}

/// Everything Justless may have put in a file, merged across the clients that
/// share it, such as Gemini CLI's hooks and MCP server in one settings file.
fn kind_of(key: &str) -> Kind {
    let mut kind = None;
    for (file, found, _) in catalog() {
        if file != key {
            continue;
        }
        kind = Some(match (kind, found) {
            (Some(Kind::Json(a)), Kind::Json(b)) => Kind::Json(JsonRules {
                hooks: a.hooks || b.hooks,
                group: a.group || b.group,
                status_line: a.status_line || b.status_line,
                servers: a.servers.or(b.servers),
                versioned: a.versioned || b.versioned,
                global: false,
            }),
            _ => found,
        });
    }
    kind.unwrap_or(if key == ".gitignore" {
        Kind::Ignore {
            justless: true,
            statusline: false,
        }
    } else {
        Kind::Instructions
    })
}

// ---------------------------------------------------------------------------
// Planning

#[derive(Default)]
struct Plan {
    changes: Vec<Change>,
    directories: Vec<PathBuf>,
    /// Shared instruction sections left in place, with the reason.
    kept: Vec<String>,
    /// Justless mentions removal leaves in place, by file and JSON pointer or
    /// TOML key, or with no location for a whole file.
    leftover: Vec<(String, String)>,
    /// Instruction files that link outside the project to a Justless section.
    skipped: Vec<&'static str>,
    /// Delete `.justless`.
    state: Option<Purge>,
    root: PathBuf,
}

#[derive(Clone, Copy)]
enum Purge {
    Directory,
    Link,
}

struct Change {
    key: String,
    path: PathBuf,
    what: Vec<String>,
    outcome: Outcome,
    /// The file is one Justless wrote whole, such as the OpenCode plugin.
    whole: bool,
    /// A client config file rather than instructions or `.gitignore`.
    config: bool,
    /// A file inside a client-owned directory (config or nested rules) whose empty
    /// parent directories removal may clean up.
    owned_dir: bool,
    /// An instructions file.
    instructions: bool,
    /// When true, `forget` updates `.justless/setup.json`'s stored digest for
    /// this file (keeping its original `before` snapshot) instead of dropping
    /// the entry, e.g. when stripping `/.claude/settings.local.json` from
    /// `.gitignore` while keeping `/.justless/` until `--purge`.
    preserve_record_digest: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Write(String),
    Delete,
}

/// What a file holds of Justless's, and the file without it.
struct Found {
    what: Vec<String>,
    outcome: Outcome,
}

/// What reading one file found: what to remove, and the Justless mentions that
/// stay because setup does not write them in that form.
#[derive(Default)]
struct Scan {
    found: Option<Found>,
    leftover: Vec<String>,
}

fn verbs(dry_run: bool) -> (&'static str, &'static str) {
    if dry_run {
        ("remove", "delete")
    } else {
        ("removed", "deleted")
    }
}

impl Change {
    fn line(&self, dry_run: bool) -> String {
        let (remove, delete) = verbs(dry_run);
        let what = join(&self.what);
        match self.outcome {
            Outcome::Delete if self.whole => format!("{}: {delete} {what}", self.key),
            Outcome::Delete => format!(
                "{}: {remove} {what} and {delete} the file, which held nothing else",
                self.key
            ),
            Outcome::Write(_) => format!("{}: {remove} {what}", self.key),
        }
    }
}

impl Purge {
    fn line(self, dry_run: bool) -> String {
        let (_, delete) = verbs(dry_run);
        match self {
            Self::Directory => format!(".justless/: {delete} the archived runs, index and history"),
            Self::Link => format!(".justless: {delete} the link"),
        }
    }
}

impl Plan {
    fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.directories.is_empty() && self.state.is_none()
    }

    fn directory_line(&self, directory: &Path, dry_run: bool) -> String {
        let (remove, _) = verbs(dry_run);
        let name = key(&self.root, directory).unwrap_or_default();
        format!("{name}/: {remove} the empty directory")
    }

    fn lines(&self, dry_run: bool) -> Vec<String> {
        let mut lines: Vec<String> = self
            .changes
            .iter()
            .map(|change| change.line(dry_run))
            .collect();
        for directory in &self.directories {
            lines.push(self.directory_line(directory, dry_run));
        }
        lines.extend(self.state.map(|purge| purge.line(dry_run)));
        lines
    }

    /// The lines for what was done, which is all of the plan unless it stopped.
    fn applied(&self, applied: &Applied) -> Vec<String> {
        let mut lines: Vec<String> = self.changes[..applied.changes]
            .iter()
            .map(|change| change.line(false))
            .collect();
        for directory in &applied.directories {
            lines.push(self.directory_line(directory, false));
        }
        if applied.state {
            lines.extend(self.state.map(|purge| purge.line(false)));
        }
        lines
    }

    fn notes(&self, kept: &[&str]) {
        for note in &self.kept {
            println!("{note}");
        }
        if !self.leftover.is_empty() {
            println!(
                "Left in place, since setup does not write them in this form. Edit them by hand if they still run Justless:"
            );
            for (file, at) in &self.leftover {
                if at.is_empty() {
                    println!("  {file}");
                } else {
                    println!("  {file} {at}");
                }
            }
        }
        if !kept.is_empty() {
            println!(
                "Kept {}. Add --purge to remove {} too.",
                kept.join(" and "),
                if kept.len() == 1 { "it" } else { "them" }
            );
        }
    }
}

fn plan(workspace: &Workspace, chosen: &[Agent], purge: bool, record: &Record) -> Result<Plan> {
    let root = &workspace.root;
    let mut plan = Plan {
        root: root.clone(),
        ..Plan::default()
    };

    // Instruction files, grouped by the file each client reads, so a link such as
    // `CLAUDE.md -> AGENTS.md` is handled once, as setup does. Claude Code also
    // reads the `AGENTS.md` that `CLAUDE.md` imports, which keeps that section
    // while Claude Code is not removed, as its own copy in `CLAUDE.md` once did.
    let mut readers: Vec<(PathBuf, Vec<Agent>)> = Vec::new();
    let imported = agents::imported_instructions(root, false).map(|(_, target)| target);
    if let Some(target) = &imported {
        readers.push((target.clone(), vec![Agent::Claude]));
    }
    for agent in all_agents() {
        let filename = agent.instructions_for(root);
        let file = root.join(filename);
        let resolved = if filename.contains('/') {
            // Nested rules files live inside agent directories that setup never traverses
            // through symlinks or non-directory files.
            match file.parent().map(|parent| real(root, parent)) {
                Some(Ok(Some(metadata))) if metadata.is_dir() => {
                    agents::instructions_file(root, &file)
                }
                Some(Err(error)) => Err(error),
                _ => Ok(None),
            }
        } else {
            agents::instructions_file(root, &file)
        };
        let resolved = if chosen.contains(&agent) {
            resolved.with_context(|| format!("inspect {filename}"))?
        } else {
            // A client cannot read a link that does not resolve, such as one to
            // itself, so it shares no file with the chosen clients.
            let Ok(resolved) = resolved else {
                continue;
            };
            resolved
        };
        match resolved {
            Some(path) => match readers.iter_mut().find(|(file, _)| *file == path) {
                Some((_, owners)) => owners.push(agent),
                None => readers.push((path, vec![agent])),
            },
            None if chosen.contains(&agent)
                && !plan.skipped.contains(&filename)
                && holds_section(&file) =>
            {
                plan.skipped.push(filename);
            }
            None => {}
        }
    }
    for (path, owners) in readers {
        if !owners.iter().any(|owner| chosen.contains(owner)) {
            continue;
        }
        let key = key(root, &path)?;
        let Some(change) = plan_file(
            workspace,
            record,
            &key,
            &path,
            Kind::Instructions,
            &mut plan.leftover,
        )?
        else {
            continue;
        };
        // Keep a shared section while another client that reads it is still set up.
        // A `CLAUDE.md` import alone counts only when the record names no reader
        // of the file, as after a setup that kept no record: a record that lists
        // other readers shows Claude Code was not set up through it.
        let others: Vec<&str> = owners
            .iter()
            .copied()
            .filter(|&owner| {
                !chosen.contains(&owner)
                    && (configured(workspace, record, owner, &key)
                        || owner == Agent::Claude
                            && imported.as_ref() == Some(&path)
                            && !record.readers.contains_key(&key))
            })
            .map(name)
            .collect();
        if others.is_empty() {
            plan.changes.push(change);
        } else {
            plan.kept.push(format!(
                "Kept the Justless section in {key}, which {} also {}.",
                join(&others),
                if others.len() == 1 { "reads" } else { "read" }
            ));
        }
    }

    let mut seen = BTreeSet::new();
    for (key, _, agent) in catalog() {
        if !chosen.contains(&agent) || !seen.insert(key.clone()) {
            continue;
        }
        let path = root.join(&key);
        if let Some(change) = plan_file(
            workspace,
            record,
            &key,
            &path,
            kind_of(&key),
            &mut plan.leftover,
        )? {
            plan.changes.push(change);
        }
    }

    let deleting_local_claude = plan.changes.iter().any(|change| {
        change.key == ".claude/settings.local.json" && change.outcome == Outcome::Delete
    });
    let user_had_statusline_ignore = record
        .files
        .get(".gitignore")
        .and_then(|entry| entry.before.as_deref())
        .is_some_and(|before| {
            before
                .lines()
                .any(|line| line.trim() == STATUSLINE_IGNORE_LINE)
        });
    let remove_statusline_ignore = deleting_local_claude && !user_had_statusline_ignore;

    if purge {
        let path = root.join(".gitignore");
        if let Some(change) = plan_file(
            workspace,
            record,
            ".gitignore",
            &path,
            Kind::Ignore {
                justless: true,
                statusline: remove_statusline_ignore,
            },
            &mut plan.leftover,
        )? {
            plan.changes.push(change);
        }
        plan.state = match fs::symlink_metadata(&workspace.state) {
            Ok(metadata) if metadata.is_dir() => Some(Purge::Directory),
            Ok(metadata) if metadata.file_type().is_symlink() => Some(Purge::Link),
            Ok(_) => bail!(
                ".justless is not a directory, so --purge would not delete it. Move it away, or run without --purge"
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("inspect .justless"),
        };
    } else if remove_statusline_ignore {
        let path = root.join(".gitignore");
        if regular_file(&workspace.root, &path)? {
            let text = justless_core::text::read_regular_to_string_nofollow(&path)
                .context("read .gitignore")?;
            let has_justless_ignore = text.lines().any(|line| line.trim() == IGNORE_LINE);
            if has_justless_ignore {
                // Keep `/.justless/` until `--purge`, stripping only the statusline line.
                if let Some(left) = strip_ignore_line(&text, STATUSLINE_IGNORE_LINE)
                    && left != text
                {
                    plan.changes.push(Change {
                        key: ".gitignore".into(),
                        path,
                        what: vec![format!("the {STATUSLINE_IGNORE_LINE} line")],
                        outcome: if left.is_empty() {
                            Outcome::Delete
                        } else {
                            Outcome::Write(left)
                        },
                        whole: false,
                        config: false,
                        owned_dir: false,
                        instructions: false,
                        preserve_record_digest: true,
                    });
                }
            } else if let Some(change) = plan_file(
                workspace,
                record,
                ".gitignore",
                &path,
                Kind::Ignore {
                    justless: false,
                    statusline: true,
                },
                &mut plan.leftover,
            )? {
                plan.changes.push(change);
            }
        }
    }

    plan.directories = empty_directories(root, chosen, record, &plan.changes);
    Ok(plan)
}

/// The directories removal leaves empty and deletes, deepest first. A directory
/// goes when setup created it, or when every deleted file in it is one setup has
/// no record of, as in a fresh clone. A directory setup created that is already
/// empty also goes, such as one left by a removal that stopped partway.
fn empty_directories(
    root: &Path,
    chosen: &[Agent],
    record: &Record,
    changes: &[Change],
) -> Vec<PathBuf> {
    let deleted: Vec<&Path> = changes
        .iter()
        .filter(|change| change.owned_dir && change.outcome == Outcome::Delete)
        .map(|change| change.path.as_path())
        .collect();
    let mut candidates: BTreeSet<PathBuf> = deleted
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .filter(|dir| dir.starts_with(root) && *dir != root)
        .map(Path::to_path_buf)
        .collect();
    let files = catalog();
    for directory in &record.directories {
        let prefix = format!("{directory}/");
        let matches_config = files
            .iter()
            .any(|(file, _, agent)| chosen.contains(agent) && file.starts_with(&prefix));
        let matches_rules = chosen.iter().any(|agent| {
            let file = agent.instructions();
            file.contains('/') && file.starts_with(&prefix)
        });
        if matches_config || matches_rules {
            candidates.insert(root.join(directory));
        }
    }
    let mut candidates: Vec<PathBuf> = candidates.into_iter().collect();
    candidates.sort_by_key(|dir| Reverse(dir.components().count()));
    let mut removed: Vec<PathBuf> = Vec::new();
    for directory in candidates {
        let created = key(root, &directory).is_ok_and(|name| record.directories.contains(&name));
        let unrecorded = || {
            let mut inside = deleted
                .iter()
                .filter(|path| path.starts_with(&directory))
                .peekable();
            inside.peek().is_some()
                && inside
                    .all(|path| key(root, path).is_ok_and(|name| !record.files.contains_key(&name)))
        };
        let directory_here = real(root, &directory)
            .ok()
            .flatten()
            .is_some_and(|meta| meta.is_dir());
        if !(created || unrecorded()) || !directory_here {
            continue;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let empty = entries.into_iter().all(|entry| {
            entry.is_ok_and(|entry| {
                let path = entry.path();
                deleted.contains(&path.as_path()) || removed.contains(&path)
            })
        });
        if empty {
            removed.push(directory);
        }
    }
    removed
}

/// Whether an instructions file outside the project, reached through a link, may
/// hold a Justless section.
fn holds_section(path: &Path) -> bool {
    match justless_core::text::read_regular_to_string(path) {
        Ok(text) => text.contains(START),
        Err(error) => error.kind() == ErrorKind::PermissionDenied,
    }
}

/// The change that takes Justless out of one file, or `None` when it holds nothing
/// of Justless's. Mentions of Justless it leaves are added to `leftover`.
fn plan_file(
    workspace: &Workspace,
    record: &Record,
    key: &str,
    path: &Path,
    kind: Kind,
    leftover: &mut Vec<(String, String)>,
) -> Result<Option<Change>> {
    if !regular_file(&workspace.root, path)? {
        return Ok(None);
    }
    let text = justless_core::text::read_regular_to_string_nofollow(path)
        .with_context(|| format!("read {key}"))?;
    let scan = strip(key, kind, &text)?;
    leftover.extend(scan.leftover.into_iter().map(|at| (key.to_owned(), at)));
    let recorded = record
        .files
        .get(key)
        .filter(|entry| entry.digest == digest(&text));
    let (what, outcome) = match (scan.found, recorded) {
        (None, None) => return Ok(None),
        (Some(found), Some(entry)) => (found.what, entry.restore()),
        (Some(found), None) => (found.what, found.outcome),
        (None, Some(entry)) => (vec!["the changes Justless made".into()], entry.restore()),
    };
    if outcome == Outcome::Write(text) {
        return Ok(None);
    }
    let config = matches!(kind, Kind::Json(_) | Kind::Toml | Kind::Plugin);
    let instructions = matches!(kind, Kind::Instructions);
    Ok(Some(Change {
        key: key.to_owned(),
        path: path.to_path_buf(),
        what,
        outcome,
        whole: matches!(kind, Kind::Plugin),
        config,
        owned_dir: config || instructions && is_agent_rules_file(key),
        instructions,
        preserve_record_digest: false,
    }))
}

/// Whether a client is still set up to read the instructions `file`: `init`
/// recorded it, or it has Justless hooks, its plugin or an MCP server here. A
/// file that cannot be read counts, so a shared section is kept rather than lost.
fn configured(workspace: &Workspace, record: &Record, agent: Agent, file: &str) -> bool {
    record
        .readers
        .get(file)
        .is_some_and(|readers| readers.contains(name(agent)))
        || catalog()
            .into_iter()
            .filter(|(_, _, owner)| *owner == agent)
            .any(|(key, _, _)| {
                let path = workspace.root.join(&key);
                match regular_file(&workspace.root, &path) {
                    Ok(false) => false,
                    Ok(true) => justless_core::text::read_regular_to_string_nofollow(&path).map_or(
                        true,
                        |text| {
                            strip(&key, kind_of(&key), &text)
                                .map_or(true, |scan| scan.found.is_some())
                        },
                    ),
                    Err(_) => true,
                }
            })
}

/// The metadata of `path` when it is reached through real directories, or `None`
/// when it or a directory on the way is missing or a link. Setup never writes
/// through a link, so a linked file or directory holds nothing of Justless's.
fn real(root: &Path, path: &Path) -> Result<Option<fs::Metadata>> {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<Component> = relative.components().collect();
    let mut current = root.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if index + 1 == parts.len() => {
                return Ok((!metadata.file_type().is_symlink()).then_some(metadata));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", current.display()));
            }
        }
    }
    Ok(None)
}

/// Whether `path` is a regular file reached through real directories.
fn regular_file(root: &Path, path: &Path) -> Result<bool> {
    Ok(real(root, path)?.is_some_and(|metadata| metadata.is_file()))
}

// ---------------------------------------------------------------------------
// Finding Justless in one file

/// Whether text mentions Justless in any letter case.
fn mentions(text: &str) -> bool {
    text.to_ascii_lowercase().contains("justless")
}

fn strip(key: &str, kind: Kind, text: &str) -> Result<Scan> {
    let rest = |rest: String| {
        if rest.is_empty() {
            Outcome::Delete
        } else {
            Outcome::Write(rest)
        }
    };
    let found = |found: Option<Found>| Scan {
        found,
        leftover: Vec::new(),
    };
    Ok(match kind {
        Kind::Instructions => found(strip_section(key, text)?.map(|left| Found {
            what: vec!["the Justless section".into()],
            outcome: rest(left),
        })),
        Kind::Ignore {
            justless,
            statusline,
        } => {
            let mut current = text.to_owned();
            let mut what = Vec::new();
            if justless && let Some(left) = strip_ignore_line(&current, IGNORE_LINE) {
                current = left;
                what.push(format!("the {IGNORE_LINE} line"));
            }
            if statusline && let Some(left) = strip_ignore_line(&current, STATUSLINE_IGNORE_LINE) {
                current = left;
                what.push(format!("the {STATUSLINE_IGNORE_LINE} line"));
            }
            found((!what.is_empty()).then(|| Found {
                what,
                outcome: rest(current),
            }))
        }
        Kind::Plugin if text.starts_with(PLUGIN_HEADER) => found(Some(Found {
            what: vec!["the Justless plugin".into()],
            outcome: Outcome::Delete,
        })),
        // A plugin Justless did not write, such as one the user adapted.
        Kind::Plugin => Scan {
            found: None,
            leftover: if mentions(text) {
                vec![String::new()]
            } else {
                Vec::new()
            },
        },
        // A config file that never mentions Justless holds nothing to remove, even
        // in a form such as JSON with comments that removal cannot edit.
        Kind::Json(_) | Kind::Toml if !mentions(text) => Scan::default(),
        Kind::Toml => strip_toml(key, text)?,
        Kind::Json(rules) => strip_json(key, rules, text, &Keep::default())?,
    })
}

/// The text without its Justless section, checked the way setup checks it.
pub fn strip_section(key: &str, text: &str) -> Result<Option<String>> {
    let Some(start) = text.find(START) else {
        ensure!(
            !text.contains(END),
            "{key} has an incomplete Justless section"
        );
        return Ok(None);
    };
    let (prefix, rest) = (&text[..start], &text[start + START.len()..]);
    let (inside, suffix) = rest
        .split_once(END)
        .with_context(|| format!("{key} has an incomplete Justless section"))?;
    ensure!(
        !prefix.contains(END) && !suffix.contains(END) && !rest.contains(START),
        "duplicate Justless markers in {key}"
    );
    let end = start + START.len() + inside.len() + END.len();
    Ok(Some(cut(text, start, end)))
}

/// The text without its `/.justless/` lines, or `None` when it has none.
#[cfg(test)]
fn strip_ignore(text: &str) -> Option<String> {
    strip_ignore_line(text, IGNORE_LINE)
}

/// The text without lines matching `target`, or `None` when it has none.
fn strip_ignore_line(text: &str, target: &str) -> Option<String> {
    let mut text = text.to_owned();
    let mut found = false;
    loop {
        let mut offset = 0;
        let mut line = None;
        for raw in text.split_inclusive('\n') {
            let body = raw.trim_end_matches(['\n', '\r']);
            if body.trim() == target {
                line = Some(offset..offset + body.len());
                break;
            }
            offset += raw.len();
        }
        let Some(line) = line else {
            break;
        };
        text = cut(&text, line.start, line.end);
        found = true;
    }
    found.then_some(text)
}

/// Remove `start..end`, a block that begins a line, with the line break after it.
/// At the end of the file it also takes the blank line `init` adds before an
/// appended block. Between blank lines it takes one of them.
fn cut(text: &str, start: usize, end: usize) -> String {
    let line_break = |text: &str| -> usize {
        if text.starts_with("\r\n") {
            2
        } else {
            usize::from(text.starts_with('\n'))
        }
    };
    let prefix = &text[..start];
    let mut suffix = &text[end..];
    suffix = &suffix[line_break(suffix)..];
    if suffix.is_empty() {
        let prefix = ["\r\n", "\n"]
            .into_iter()
            .find_map(|eol| prefix.strip_suffix(eol).filter(|left| left.ends_with(eol)))
            .unwrap_or(prefix);
        return prefix.to_owned();
    }
    if prefix.is_empty() || prefix.ends_with("\n\n") || prefix.ends_with("\n\r\n") {
        suffix = &suffix[line_break(suffix)..];
    }
    format!("{prefix}{suffix}")
}

/// Whether a program path names the Justless binary, with `/` or `\` separators.
fn is_justless(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    name == "justless" || name.eq_ignore_ascii_case("justless.exe")
}

use justless_shell::wrappers::assignment;

/// The words after the program of a shell command whose program is `justless`,
/// after any leading assignments or `env`, or `None`. Words are split as the shell
/// splits them, so a quoted path may hold spaces, and as plain whitespace for a
/// Windows path whose backslashes the shell would read as escapes.
fn justless_args(command: Option<&str>) -> Option<Vec<String>> {
    let command = command?;
    let plain = command
        .split_whitespace()
        .map(|word| word.trim_matches(['"', '\'']).to_owned())
        .collect();
    [shlex::split(command), Some(plain)]
        .into_iter()
        .flatten()
        .find_map(|words| {
            let mut words = words
                .into_iter()
                .skip_while(|word| word == "env" || assignment(word));
            let program = words.next()?;
            is_justless(&program).then(|| words.collect())
        })
}

/// The subcommand in Justless arguments: the first word that is neither an option
/// nor the value of the global `--root`.
fn subcommand(args: &[String]) -> Option<&str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--root" {
            args.next();
        } else if !arg.starts_with('-') {
            return Some(arg);
        }
    }
    None
}

/// A hook handler that runs `justless hook-CLIENT`, in the `command` field most
/// clients use or Copilot's `bash`.
fn is_hook(handler: &Value) -> bool {
    ["command", "bash"].into_iter().any(|field| {
        justless_args(handler.get(field).and_then(Value::as_str)).is_some_and(|args| {
            subcommand(&args)
                .and_then(|name| name.strip_prefix("hook-"))
                .is_some_and(|client| AGENTS.contains(&client))
        })
    })
}

/// A hook handler that `init --global` writes: its command passes `--global`.
fn is_global(handler: &Value) -> bool {
    justless_args(handler.get("command").and_then(Value::as_str))
        .is_some_and(|args| args.iter().any(|arg| arg == "--global"))
}

/// What `init --remove --global` takes out of a user-level hook file: a summary
/// of the handlers that run `justless hook-… --global`, and the file without them,
/// or `None` when nothing else is left in it. `Ok(None)` when it has none.
/// `before`, the file as setup's record holds it from before setup, keeps the
/// hook groups and event arrays it had even when removal empties them.
pub fn strip_global(
    agent: Agent,
    key: &str,
    text: &str,
    before: Option<&str>,
) -> Result<Option<(String, Option<String>)>> {
    if agent == Agent::OpenCode {
        if text.starts_with(PLUGIN_HEADER) && text.contains("const GLOBAL = true;") {
            return Ok(Some(("the global Justless plugin".into(), None)));
        }
        return Ok(None);
    }
    let rules = JsonRules {
        hooks: agent != Agent::Agy,
        group: agent == Agent::Agy,
        // Setup creates `~/.cursor/hooks.json` with `"version": 1`. A file that was
        // there before setup, as its record holds it, is never deleted for that.
        versioned: agent == Agent::Cursor && before.is_none(),
        global: true,
        ..JsonRules::default()
    };
    let scan = if mentions(text) {
        strip_json(key, rules, text, &Keep::of(before))?
    } else {
        Scan::default()
    };
    Ok(scan.found.map(|found| {
        let left = match found.outcome {
            Outcome::Write(text) => Some(text),
            Outcome::Delete => None,
        };
        (join(&found.what), left)
    }))
}

/// Whether a regular JSON config file at `path` configures a `justless` MCP
/// server under `servers_key`. Read-only; returns `false` when missing, a
/// symlink/directory, unreadable or invalid JSON.
pub fn has_json_mcp_server(path: &Path, servers_key: &str) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    let Ok(text) = crate::global::read_regular_file(path) else {
        return false;
    };
    has_json_mcp_server_in_text(&text, servers_key)
}

fn has_json_mcp_server_in_text(text: &str, servers_key: &str) -> bool {
    if !mentions(text) {
        return false;
    }
    let Ok(config) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let Some(entry) = config
        .get(servers_key)
        .and_then(Value::as_object)
        .and_then(|servers| servers.get("justless"))
    else {
        return false;
    };
    let args: Vec<&str> = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|args| args.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    is_server(entry.get("command").and_then(Value::as_str), &args)
}

/// An MCP server entry that runs `justless mcp`. Clients start `command` directly,
/// so a path with spaces needs no quotes there.
fn is_server(command: Option<&str>, args: &[&str]) -> bool {
    let Some(command) = command else {
        return false;
    };
    let mut words = if is_justless(command.trim()) {
        Vec::new()
    } else {
        match justless_args(Some(command)) {
            Some(words) => words,
            None => return false,
        }
    };
    words.extend(args.iter().map(|arg| (*arg).to_owned()));
    subcommand(&words) == Some("mcp")
}

/// A JSON pointer, as in `/hooks/PreToolUse/0/command`.
fn pointer(path: &[Step]) -> String {
    path.iter()
        .map(|step| match step {
            Step::Key(name) => format!("/{}", name.replace('~', "~0").replace('/', "~1")),
            Step::Index(index) => format!("/{index}"),
        })
        .collect()
}

/// A path into the original document as it reads once `deleted` are gone: each
/// array index drops by the deleted elements before it.
fn shifted(path: &[Step], deleted: &[Vec<Step>]) -> Vec<Step> {
    let mut shifted = path.to_vec();
    for (depth, step) in path.iter().enumerate() {
        let Step::Index(index) = step else {
            continue;
        };
        let before = deleted
            .iter()
            .filter(|gone| {
                gone.len() == depth + 1
                    && gone[..depth] == path[..depth]
                    && matches!(gone[depth], Step::Index(other) if other < *index)
            })
            .count();
        shifted[depth] = Step::Index(index - before);
    }
    shifted
}

/// Add the pointer of each string under `value` that mentions Justless and is not
/// deleted, or of a key that does when nothing under it does, as the file reads
/// after the deletions.
fn mentions_at(value: &Value, at: Vec<Step>, deleted: &[Vec<Step>], found: &mut Vec<String>) {
    if deleted.iter().any(|path| at.starts_with(path)) {
        return;
    }
    match value {
        Value::String(text) if mentions(text) => found.push(pointer(&shifted(&at, deleted))),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let mut next = at.clone();
                next.push(Step::Index(index));
                mentions_at(item, next, deleted, found);
            }
        }
        Value::Object(members) => {
            for (name, member) in members {
                let mut next = at.clone();
                next.push(Step::Key(name.clone()));
                let before = found.len();
                mentions_at(member, next.clone(), deleted, found);
                if found.len() == before
                    && mentions(name)
                    && !deleted.iter().any(|path| next.starts_with(path))
                {
                    found.push(pointer(&shifted(&next, deleted)));
                }
            }
        }
        _ => {}
    }
}

/// The hook groups and event arrays a user file held before setup, which removal
/// keeps when it leaves them empty, so only those setup created go with the
/// handlers.
#[derive(Default)]
struct Keep {
    /// Top-level groups, such as `hooks`.
    groups: BTreeSet<String>,
    /// Each group's events, such as `SessionStart` in `hooks`.
    events: BTreeSet<(String, String)>,
}

impl Keep {
    /// What `before`, the file as it was before setup, held. `None`, for a file
    /// setup created or one without a record, keeps nothing.
    fn of(before: Option<&str>) -> Self {
        let mut keep = Self::default();
        let Some(Ok(Value::Object(root))) = before.map(serde_json::from_str::<Value>) else {
            return keep;
        };
        for (group, value) in root {
            if let Value::Object(events) = value {
                for event in events.keys() {
                    keep.events.insert((group.clone(), event.clone()));
                }
                keep.groups.insert(group);
            }
        }
        keep
    }
}

fn strip_json(key: &str, rules: JsonRules, text: &str, keep: &Keep) -> Result<Scan> {
    let config: Value = serde_json::from_str(text)
        .map_err(|error| anyhow!("{key} is not valid JSON; {FIX}: {error}"))?;
    let root = config
        .as_object()
        .with_context(|| format!("{key} must contain a JSON object"))?;
    let mut paths: Vec<Vec<Step>> = Vec::new();
    let mut removed = BTreeSet::new();
    let (mut hooks, mut status_line, mut server) = (0, false, false);
    for (name, value) in root {
        let member = || vec![Step::Key(name.clone())];
        let group = (rules.hooks && name == "hooks") || (rules.group && name == "justless");
        if group && let Some(events) = value.as_object() {
            let start = paths.len();
            let (found, emptied) = prune_group(events, name, rules.global, keep, &mut paths);
            hooks += found;
            // A group the file held before setup stays, even when left empty.
            if emptied && !keep.groups.contains(name) {
                paths.truncate(start);
                paths.push(member());
                removed.insert(name.as_str());
            }
        } else if rules.status_line
            && name == "statusLine"
            && justless_args(value.get("command").and_then(Value::as_str)).is_some()
        {
            status_line = true;
            paths.push(member());
            removed.insert(name.as_str());
        } else if rules.servers == Some(name.as_str())
            && let Some(servers) = value.as_object()
            && let Some(entry) = servers.get("justless")
        {
            let args: Vec<&str> = entry
                .get("args")
                .and_then(Value::as_array)
                .map(|args| args.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !is_server(entry.get("command").and_then(Value::as_str), &args) {
                continue;
            }
            server = true;
            if servers.len() == 1 {
                paths.push(member());
                removed.insert(name.as_str());
            } else {
                paths.push(vec![Step::Key(name.clone()), Step::Key("justless".into())]);
            }
        }
    }
    // Hooks, the status line and servers in a form setup does not write stay, so
    // name any that still mention Justless.
    let mut leftover = Vec::new();
    for (name, value) in root {
        let scanned = (rules.hooks && name == "hooks")
            || (rules.group && name == "justless")
            || (rules.status_line && name == "statusLine")
            || rules.servers == Some(name.as_str());
        if scanned {
            mentions_at(value, vec![Step::Key(name.clone())], &paths, &mut leftover);
        }
    }
    if paths.is_empty() {
        return Ok(Scan {
            found: None,
            leftover,
        });
    }
    let mut what = Vec::new();
    if hooks > 0 {
        what.push(format!("{hooks} hook{}", if hooks == 1 { "" } else { "s" }));
    }
    if status_line {
        what.push("the status line".into());
    }
    if server {
        what.push("the justless MCP server".into());
    }
    let left: Vec<&str> = root
        .keys()
        .map(String::as_str)
        .filter(|name| !removed.contains(name))
        .collect();
    // Setup creates Cursor/Copilot hook files with `"version": 1` and Kiro with
    // `"version": "v1"`.
    let outcome = if left.is_empty()
        || rules.versioned
            && left == ["version"]
            && (root["version"] == 1 || root["version"] == "v1")
    {
        Outcome::Delete
    } else {
        let edited = json_edit::delete(text, &paths).with_context(|| format!("edit {key}"))?;
        let mut expected = config.clone();
        json_edit::delete_value(&mut expected, &paths);
        ensure!(
            serde_json::from_str::<Value>(&edited).ok() == Some(expected),
            "could not edit {key} without changing its other settings"
        );
        Outcome::Write(edited)
    };
    Ok(Scan {
        found: Some(Found { what, outcome }),
        leftover,
    })
}

/// Add the paths that delete Justless handlers from one group of hook events, such
/// as `hooks`. A handler shares an entry with other handlers in some clients, so
/// only the handler goes unless the entry holds nothing else. Returns how many
/// handlers were found and whether every event of the group was emptied.
fn prune_group(
    events: &Map<String, Value>,
    group: &str,
    global: bool,
    keep: &Keep,
    paths: &mut Vec<Vec<Step>>,
) -> (usize, bool) {
    let is_hook = |handler: &Value| is_hook(handler) && (!global || is_global(handler));
    let mut found = 0;
    let mut emptied = 0;
    for (event, entries) in events {
        let Some(entries) = entries.as_array() else {
            continue;
        };
        let prefix = vec![Step::Key(group.into()), Step::Key(event.clone())];
        let start = paths.len();
        let mut dropped = 0;
        for (index, entry) in entries.iter().enumerate() {
            let mut at = prefix.clone();
            at.push(Step::Index(index));
            if is_hook(entry) {
                found += 1;
                dropped += 1;
                paths.push(at);
                continue;
            }
            let Some(handlers) = entry.get("hooks").and_then(Value::as_array) else {
                continue;
            };
            let ours: Vec<usize> = (0..handlers.len())
                .filter(|&index| is_hook(&handlers[index]))
                .collect();
            found += ours.len();
            if !ours.is_empty() && ours.len() == handlers.len() {
                dropped += 1;
                paths.push(at);
            } else {
                for index in ours {
                    let mut handler = at.clone();
                    handler.extend([Step::Key("hooks".into()), Step::Index(index)]);
                    paths.push(handler);
                }
            }
        }
        // An event the file held before setup keeps its emptied array.
        if dropped > 0
            && dropped == entries.len()
            && !keep.events.contains(&(group.to_owned(), event.clone()))
        {
            paths.truncate(start);
            paths.push(prefix);
            emptied += 1;
        }
    }
    (found, emptied > 0 && emptied == events.len())
}

fn strip_toml(key: &str, text: &str) -> Result<Scan> {
    let mut document = text
        .parse::<DocumentMut>()
        .map_err(|error| anyhow!("{key} is not valid TOML; {FIX}: {error}"))?;
    let table = document.as_table_mut();
    let Some(servers) = table
        .get_mut("mcp_servers")
        .and_then(Item::as_table_like_mut)
    else {
        return Ok(Scan::default());
    };
    let ours = servers
        .get("justless")
        .and_then(Item::as_table_like)
        .is_some_and(|entry| {
            let args: Vec<&str> = entry
                .get("args")
                .and_then(Item::as_array)
                .map(|args| args.iter().filter_map(|arg| arg.as_str()).collect())
                .unwrap_or_default();
            is_server(entry.get("command").and_then(Item::as_str), &args)
        });
    let leftover: Vec<String> = servers
        .iter()
        .filter(|(name, item)| {
            !(ours && *name == "justless") && (mentions(name) || mentions(&item.to_string()))
        })
        .map(|(name, _)| format!("mcp_servers.{name}"))
        .collect();
    if !ours {
        return Ok(Scan {
            found: None,
            leftover,
        });
    }
    servers.remove("justless");
    // Setup adds an implicit `mcp_servers` table, one with no header of its own.
    if servers.is_empty()
        && table
            .get("mcp_servers")
            .and_then(Item::as_table)
            .is_some_and(|servers| servers.is_implicit())
    {
        table.remove("mcp_servers");
    }
    let edited = document.to_string();
    Ok(Scan {
        found: Some(Found {
            what: vec!["the justless MCP server".into()],
            outcome: if edited.trim().is_empty() {
                Outcome::Delete
            } else {
                Outcome::Write(edited)
            },
        }),
        leftover,
    })
}

fn join(items: &[impl AsRef<str>]) -> String {
    match items {
        [] => String::new(),
        [one] => one.as_ref().to_owned(),
        [first @ .., last] => format!(
            "{} and {}",
            first
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>()
                .join(", "),
            last.as_ref()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: &str = "<!-- justless:begin -->\nrules\n<!-- justless:end -->";

    #[test]
    fn a_removed_section_takes_the_separator_setup_added() {
        for (text, expected) in [
            (format!("{BLOCK}\n"), ""),
            (format!("# Team\n\n{BLOCK}\n"), "# Team\n"),
            (format!("# Team\n\n\n{BLOCK}\n"), "# Team\n\n"),
            (format!("# A\n\n{BLOCK}\n\n# B\n"), "# A\n\n# B\n"),
            (format!("# A\n{BLOCK}\n# B\n"), "# A\n# B\n"),
            (format!("# A\r\n\r\n{BLOCK}\r\n"), "# A\r\n"),
        ] {
            let stripped = strip_section("AGENTS.md", &text).unwrap();
            assert_eq!(stripped.as_deref(), Some(expected), "{text:?}");
        }
        assert_eq!(strip_section("AGENTS.md", "# Only\n").unwrap(), None);
        assert!(strip_section("AGENTS.md", "<!-- justless:begin -->\n").is_err());
        assert!(strip_section("AGENTS.md", "<!-- justless:end -->\n").is_err());
        assert!(strip_section("AGENTS.md", &format!("{BLOCK}\n{BLOCK}\n")).is_err());
    }

    #[test]
    fn ignore_lines_are_matched_exactly() {
        for (text, expected) in [
            ("target\n\n/.justless/\n", Some("target\n")),
            ("/.justless/\n", Some("")),
            ("a\n/.justless/\nb\n", Some("a\nb\n")),
            (".justless/\n", None),
        ] {
            assert_eq!(strip_ignore(text).as_deref(), expected, "{text:?}");
        }
    }

    #[test]
    fn hooks_match_in_every_shell_form_and_only_hook_subcommands() {
        let hook = |command: &str| is_hook(&serde_json::json!({ "command": command }));
        for command in [
            "justless hook-claude before-command",
            "\"/Users/Jane Doe/.cargo/bin/justless\" hook-claude before-command",
            "JUSTLESS_LOCK_TIMEOUT=1 justless hook-claude before-command",
            "env A=1 B=2 justless hook-codex session-start",
            "\"$CLAUDE_PROJECT_DIR\"/bin/justless hook-claude after-read",
            "justless --root /work/app hook-claude before-command",
            "justless --root=/work/app hook-gemini before-command",
            "C:\\Users\\me\\.cargo\\bin\\justless.exe hook-claude before-command",
        ] {
            assert!(hook(command), "{command}");
        }
        // Copilot names its command `bash`.
        let copilot = "/opt/bin/justless hook-copilot session-start || true";
        assert!(is_hook(&serde_json::json!({ "bash": copilot })));
        for command in [
            "justless run -- cargo test",
            "justless run -- npm run hook-setup",
            "notjustless hook-claude x",
            "justless hook-unknown before-command",
            "justless statusline",
            "input=$(cat); printf '%s' \"$input\" | { ~/bin/s.sh; }; printf '%s' \"$input\" | justless statusline",
            "sh -c 'justless hook-claude before-command'",
            "justless",
        ] {
            assert!(!hook(command), "{command}");
        }
        let server = |command: &str, args: &[&str]| is_server(Some(command), args);
        assert!(server("/Users/Jane Doe/.cargo/bin/justless", &["mcp"]));
        assert!(server("justless mcp", &[]));
        assert!(server("justless", &["mcp", "--root", "x"]));
        assert!(server("justless", &["--root", "mcp", "mcp"]));
        assert!(!server("justless", &["run", "--", "mcp"]));
        assert!(!server("node", &["mcp"]));
    }

    #[test]
    fn unmatched_mentions_are_named_by_pointer() {
        let text = serde_json::json!({
            "permissions": {"allow": ["Bash(justless:*)"]},
            "statusLine": {"type": "command", "command": "input=$(cat); echo \"$input\" | justless statusline"},
            "hooks": {"PreToolUse": [
                {"matcher": "^Bash$", "hooks": [{"type": "command", "command": "justless hook-claude before-command"}]},
                {"matcher": "^Bash$", "hooks": [{"type": "command", "command": "sh -c 'justless hook-claude before-command'"}]}
            ]},
            "mcpServers": {"justless-dev": {"command": "node", "args": ["server.js"]}, "a/b~": {"command": "Justless"}}
        })
        .to_string();
        let rules = JsonRules {
            hooks: true,
            status_line: true,
            servers: Some("mcpServers"),
            ..JsonRules::default()
        };
        let scan = strip_json("s", rules, &text, &Keep::default()).unwrap();
        assert_eq!(scan.found.unwrap().what, ["1 hook"]);
        assert_eq!(
            scan.leftover,
            [
                "/statusLine/command",
                "/hooks/PreToolUse/0/hooks/0/command",
                "/mcpServers/justless-dev",
                "/mcpServers/a~1b~0/command",
            ]
        );
        // A file that never mentions Justless is not parsed at all.
        let scan = strip("s", Kind::Json(rules), "{ // comment\n \"a\": 1, }").unwrap();
        assert!(scan.found.is_none() && scan.leftover.is_empty());
        let error = strip("s", Kind::Json(rules), "{ // justless\n}")
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .starts_with(&format!("s is not valid JSON; {FIX}: ")),
            "{error}"
        );
        let toml = "[mcp_servers.justless]\ncommand = \"justless\"\nargs = [\"mcp\"]\n\n[mcp_servers.dev]\ncommand = \"/opt/justless-dev/bin/server\"\n";
        let scan = strip_toml("c", toml).unwrap();
        assert!(scan.found.is_some());
        assert_eq!(scan.leftover, ["mcp_servers.dev"]);
    }

    #[test]
    fn the_catalog_matches_setup() {
        let keys: Vec<String> = catalog().into_iter().map(|(key, _, _)| key).collect();
        for expected in [
            ".claude/settings.json",
            ".codex/hooks.json",
            ".agents/hooks.json",
            ".opencode/plugins/justless.js",
            ".cursor/hooks.json",
            ".gemini/settings.json",
            ".github/hooks/justless.json",
            ".windsurf/hooks.json",
            ".kiro/hooks/justless.json",
            ".mcp.json",
            ".cursor/mcp.json",
            ".vscode/mcp.json",
            ".codex/config.toml",
            ".cline/mcp.json",
            ".roo/mcp.json",
            ".kiro/settings/mcp.json",
            ".kilocode/mcp.json",
        ] {
            assert!(keys.iter().any(|key| key == expected), "{expected}");
        }
        assert!(mcp_client(Agent::Windsurf).is_none());
        assert_eq!(mcp_client(Agent::Cline), Some(Client::Cline));
        assert_eq!(mcp_client(Agent::Roo), Some(Client::Roo));
        assert_eq!(mcp_client(Agent::Kiro), Some(Client::Kiro));
        assert_eq!(mcp_client(Agent::Kilo), Some(Client::Kilo));
        assert!(
            !keys.iter().any(|key| key == "/"),
            "agents without hooks must not add empty config entries: {keys:?}"
        );
        assert!(matches!(
            kind_of(".gemini/settings.json"),
            Kind::Json(JsonRules {
                hooks: true,
                servers: Some("mcpServers"),
                ..
            })
        ));
        assert!(matches!(kind_of("docs/AGENTS.md"), Kind::Instructions));
        assert!(is_agent_rules_file(".windsurf/rules/justless.md"));
        assert!(is_agent_rules_file(".clinerules/justless.md"));
        assert!(is_agent_rules_file(".roo/rules/justless.md"));
        assert!(is_agent_rules_file(".kiro/steering/justless.md"));
        assert!(is_agent_rules_file(".kilocode/rules/justless.md"));
        assert!(!is_agent_rules_file("docs/AGENTS.md"));
        assert_eq!(name(Agent::OpenCode), "opencode");
        assert_eq!(name(Agent::Windsurf), "windsurf");
        assert_eq!(name(Agent::Cline), "cline");
        assert_eq!(name(Agent::Roo), "roo");
        assert_eq!(name(Agent::Kiro), "kiro");
        assert_eq!(name(Agent::Kilo), "kilo");
    }

    #[test]
    fn toml_removal_keeps_other_servers_and_formatting() {
        let original =
            "# Codex\nmodel = \"o\"   # pinned\n\n[mcp_servers.other]\ncommand = \"x\"\n";
        let mut document = original.parse::<DocumentMut>().unwrap();
        let servers = document["mcp_servers"].as_table_like_mut().unwrap();
        let mut table = toml_edit::Table::new();
        table.insert("command", toml_edit::value("justless"));
        table.insert(
            "args",
            toml_edit::value(["mcp"].into_iter().collect::<toml_edit::Array>()),
        );
        servers.insert("justless", Item::Table(table));
        let installed = document.to_string();
        let found = strip_toml("c", &installed).unwrap().found.unwrap();
        assert_eq!(found.outcome, Outcome::Write(original.into()));
        assert!(strip_toml("c", original).unwrap().found.is_none());
    }

    #[test]
    fn agy_global_mcp_stays_out_of_project_catalog_and_detects_server_entries() {
        assert!(mcp_client(Agent::Agy).is_none());
        assert!(has_json_mcp_server_in_text(
            r#"{"mcpServers":{"other":{"command":"other-mcp"},"justless":{"command":"justless","args":["mcp"]}}}"#,
            "mcpServers",
        ));
        assert!(has_json_mcp_server_in_text(
            r#"{"mcpServers":{"justless":{"command":"/opt/bin/justless","args":["--root","/work","mcp"]}}}"#,
            "mcpServers",
        ));
        assert!(!has_json_mcp_server_in_text(
            r#"{"mcpServers":{"other":{"command":"other-mcp"}}}"#,
            "mcpServers",
        ));
        assert!(!has_json_mcp_server_in_text(
            r#"{"mcpServers":{"justless":{"command":"justless","args":["run","--","mcp"]}}}"#,
            "mcpServers",
        ));
        assert!(!has_json_mcp_server_in_text(
            "{not json justless",
            "mcpServers"
        ));

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("mcp_config.json");
        assert!(!has_json_mcp_server(&path, "mcpServers"));
        fs::write(
            &path,
            r#"{"mcpServers":{"justless":{"command":"justless","args":["mcp"]}}}"#,
        )
        .unwrap();
        assert!(has_json_mcp_server(&path, "mcpServers"));
    }

    #[test]
    fn uninstall_restores_windsurf_cline_and_roo_and_removes_created_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        // Pre-existing `.windsurf` user file must stay; `.windsurf/rules` was created by setup and must go.
        fs::create_dir_all(root.join(".windsurf")).unwrap();
        fs::write(root.join(".windsurf/keep.txt"), "keep\n").unwrap();
        // Pre-existing `.roo/mcp.json` must be restored byte-for-byte.
        fs::create_dir_all(root.join(".roo")).unwrap();
        let original_roo_mcp = "{\n    \"mcpServers\": { \"docs\": { \"command\": \"docs\" } }\n}";
        fs::write(root.join(".roo/mcp.json"), original_roo_mcp).unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        crate::agents::init(&ws, &[Agent::Windsurf, Agent::Cline, Agent::Roo], true).unwrap();
        let clients = std::collections::BTreeSet::from([Client::Cline, Client::Roo]);
        // Simulate mcp --install for Cline and Roo via config_entries + remember.
        for file in crate::mcp::config_entries(&ws, &clients).unwrap() {
            if let Some(contents) = file.contents {
                remember(&ws, &file.path, &contents);
                justless_core::workspace::private_dir(file.path.parent().unwrap()).unwrap();
                write_text(&file.path, &contents).unwrap();
            }
        }

        assert!(root.join(".windsurf/rules/justless.md").is_file());
        assert!(root.join(".windsurf/hooks.json").is_file());
        assert!(root.join(".clinerules/justless.md").is_file());
        assert!(root.join(".cline/mcp.json").is_file());
        assert!(root.join(".roo/rules/justless.md").is_file());

        remove(&ws, None, false, true).unwrap();

        assert!(!root.join(".windsurf/rules").exists());
        assert!(!root.join(".windsurf/hooks.json").exists());
        assert_eq!(
            fs::read_to_string(root.join(".windsurf/keep.txt")).unwrap(),
            "keep\n"
        );
        assert!(!root.join(".clinerules").exists());
        assert!(!root.join(".cline").exists());
        assert!(!root.join(".roo/rules").exists());
        assert_eq!(
            fs::read_to_string(root.join(".roo/mcp.json")).unwrap(),
            original_roo_mcp
        );
        assert!(!root.join(".justless").exists());

        // Legacy single-file `.clinerules` restores byte-for-byte on removal.
        let legacy_temp = tempfile::tempdir().unwrap();
        let legacy_root = legacy_temp.path().canonicalize().unwrap();
        fs::write(legacy_root.join("package.json"), "{}\n").unwrap();
        let original_cline = "# Team Cline rules\nUse spaces.";
        fs::write(legacy_root.join(".clinerules"), original_cline).unwrap();
        let legacy_ws = Workspace::discover_from(&legacy_root).unwrap();
        crate::agents::init(&legacy_ws, &[Agent::Cline], true).unwrap();
        assert!(
            fs::read_to_string(legacy_root.join(".clinerules"))
                .unwrap()
                .contains(START)
        );
        remove(&legacy_ws, Some(&[Agent::Cline]), false, false).unwrap();
        assert_eq!(
            fs::read_to_string(legacy_root.join(".clinerules")).unwrap(),
            original_cline
        );
    }

    #[test]
    fn uninstall_cleanly_undoes_all_agents_and_statusline_gitignore() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        let original_gitignore = "target/\nnode_modules/";
        fs::write(root.join(".gitignore"), original_gitignore).unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let all = all_agents();
        crate::agents::init(&ws, &all, true).unwrap();
        // Simulate `init --statusline` writing `.claude/settings.local.json` and
        // appending `/.claude/settings.local.json` to `.gitignore` via setup record.
        let local_path = root.join(".claude/settings.local.json");
        let local_contents = "{\n  \"statusLine\": {\n    \"command\": \"justless statusline\",\n    \"type\": \"command\"\n  }\n}\n";
        remember(&ws, &local_path, local_contents);
        write_text(&local_path, local_contents).unwrap();
        let gitignore_path = root.join(".gitignore");
        let after_hooks = fs::read_to_string(&gitignore_path).unwrap();
        let after_statusline = format!("{after_hooks}{STATUSLINE_IGNORE_LINE}\n");
        remember(&ws, &gitignore_path, &after_statusline);
        write_text(&gitignore_path, &after_statusline).unwrap();

        // Step 1: non-purge removal of Claude removes `.claude/settings.local.json`
        // and strips `/.claude/settings.local.json` while keeping `/.justless/`.
        remove(&ws, Some(&[Agent::Claude]), false, false).unwrap();
        assert!(!local_path.exists());
        assert!(!root.join(".claude").exists());
        let mid_ignore = fs::read_to_string(&gitignore_path).unwrap();
        assert!(mid_ignore.contains(IGNORE_LINE), "{mid_ignore:?}");
        assert!(
            !mid_ignore.contains(STATUSLINE_IGNORE_LINE),
            "{mid_ignore:?}"
        );

        // Step 2: full `--purge` removal restores `.gitignore` byte-for-byte and
        // leaves zero Justless files or empty agent directories behind.
        remove(&ws, None, false, true).unwrap();
        assert_eq!(
            fs::read_to_string(&gitignore_path).unwrap(),
            original_gitignore
        );
        let remaining: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let mut sorted = remaining;
        sorted.sort();
        assert_eq!(sorted, vec![".gitignore", "package.json"]);

        // Pre-existing user `/.claude/settings.local.json` in `.gitignore` is preserved.
        let user_temp = tempfile::tempdir().unwrap();
        let user_root = user_temp.path().canonicalize().unwrap();
        fs::write(user_root.join("package.json"), "{}\n").unwrap();
        let user_ignore = format!("target/\n{STATUSLINE_IGNORE_LINE}\n");
        fs::write(user_root.join(".gitignore"), &user_ignore).unwrap();
        let user_ws = Workspace::discover_from(&user_root).unwrap();
        crate::agents::init(&user_ws, &[Agent::Claude], true).unwrap();
        let user_local = user_root.join(".claude/settings.local.json");
        remember(&user_ws, &user_local, local_contents);
        write_text(&user_local, local_contents).unwrap();
        remove(&user_ws, None, false, true).unwrap();
        assert_eq!(
            fs::read_to_string(user_root.join(".gitignore")).unwrap(),
            user_ignore
        );
    }

    #[test]
    fn repeated_init_and_remove_cycles_stay_clean_for_all_12_agents_and_global_strip() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        let original_gitignore = "dist/\n";
        fs::write(root.join(".gitignore"), original_gitignore).unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let all = all_agents();
        let project_mcp: BTreeSet<Client> = all.iter().filter_map(|&a| mcp_client(a)).collect();
        let local_path = root.join(".claude/settings.local.json");
        let local_contents = "{\n  \"statusLine\": {\n    \"command\": \"justless statusline\",\n    \"type\": \"command\"\n  }\n}\n";

        let install_all = || {
            crate::agents::init(&ws, &all, true).unwrap();
            for file in crate::mcp::config_entries(&ws, &project_mcp).unwrap() {
                if let Some(contents) = file.contents {
                    remember(&ws, &file.path, &contents);
                    if let Some(parent) = file.path.parent() {
                        if let Some(outer) = parent.parent().filter(|d| !d.exists()) {
                            justless_core::workspace::private_dir(outer).unwrap();
                        }
                        justless_core::workspace::private_dir(parent).unwrap();
                    }
                    write_text(&file.path, &contents).unwrap();
                }
            }
            remember(&ws, &local_path, local_contents);
            justless_core::workspace::private_dir(local_path.parent().unwrap()).unwrap();
            write_text(&local_path, local_contents).unwrap();
            let gi = root.join(".gitignore");
            let current_gi = fs::read_to_string(&gi).unwrap();
            if !current_gi
                .lines()
                .any(|l| l.trim() == STATUSLINE_IGNORE_LINE)
            {
                let next_gi = format!("{current_gi}{STATUSLINE_IGNORE_LINE}\n");
                remember(&ws, &gi, &next_gi);
                write_text(&gi, &next_gi).unwrap();
            }
        };

        // Cycle 1: install all 12 agents + MCP + statusline -> non-purge remove.
        install_all();
        assert!(root.join(".kiro/hooks/justless.json").is_file());
        assert!(root.join(".kiro/settings/mcp.json").is_file());
        assert!(root.join(".kilocode/rules/justless.md").is_file());
        assert!(root.join(".kilocode/mcp.json").is_file());
        remove(&ws, None, false, false).unwrap();

        let after_cycle1: BTreeSet<String> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            after_cycle1,
            BTreeSet::from([
                ".gitignore".into(),
                ".justless".into(),
                "package.json".into()
            ]),
            "non-purge cycle 1 should leave only .gitignore, .justless, package.json"
        );
        let mid_gi = fs::read_to_string(root.join(".gitignore")).unwrap();
        assert!(mid_gi.contains(IGNORE_LINE) && !mid_gi.contains(STATUSLINE_IGNORE_LINE));

        // Cycle 2: re-install everything again -> full `--purge` removal restores exact state.
        install_all();
        assert!(root.join(".kiro/hooks/justless.json").is_file());
        assert!(root.join(".kilocode/mcp.json").is_file());
        assert!(local_path.is_file());
        remove(&ws, None, false, true).unwrap();

        let after_cycle2: BTreeSet<String> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            after_cycle2,
            BTreeSet::from([".gitignore".into(), "package.json".into()]),
            "cycle 2 purge must leave zero client files or directories"
        );
        assert_eq!(
            fs::read_to_string(root.join(".gitignore")).unwrap(),
            original_gitignore
        );

        // `strip_global` cleanly strips every client in `global::CLIENTS` when created
        // fresh (returns `None` -> delete) AND preserves user hooks when pre-existing.
        let tmp_global = tempfile::tempdir().unwrap();
        for agent in crate::global::CLIENTS {
            let fresh_path = tmp_global.path().join(format!("{}-fresh", name(agent)));
            let installed = crate::agents::merge_hooks(&fresh_path, agent, " --global")
                .unwrap()
                .expect("fresh global hooks");
            let (_, left) = strip_global(agent, "fresh", &installed, None)
                .unwrap()
                .unwrap_or_else(|| panic!("strip_global should match fresh {agent:?}"));
            assert_eq!(
                left, None,
                "fresh global file for {agent:?} should delete cleanly"
            );

            if agent == Agent::OpenCode {
                continue;
            }
            let pre_existing = match agent {
                Agent::Agy => "{\n  \"custom\": {\"PreToolUse\": []}\n}\n",
                Agent::Cursor => {
                    "{\n  \"version\": 1,\n  \"hooks\": {\"afterFileEdit\": [{\"command\": \"fmt\"}]}\n}\n"
                }
                _ => "{\n  \"hooks\": {\"Stop\": [{\"command\": \"notify\"}]}\n}\n",
            };
            let existing_path = tmp_global.path().join(format!("{}-existing", name(agent)));
            fs::write(&existing_path, pre_existing).unwrap();
            let merged = crate::agents::merge_hooks(&existing_path, agent, " --global")
                .unwrap()
                .expect("merged global hooks");
            let (_, left) = strip_global(agent, "existing", &merged, Some(pre_existing))
                .unwrap()
                .unwrap_or_else(|| panic!("strip_global should strip merged {agent:?}"));
            let left = left.expect("pre-existing user hooks must be preserved");
            assert!(
                !left.contains("justless"),
                "{agent:?} leftover justless: {left}"
            );
            let parsed_left: Value = serde_json::from_str(&left).unwrap();
            let parsed_orig: Value = serde_json::from_str(pre_existing).unwrap();
            assert_eq!(parsed_left, parsed_orig, "{agent:?}");
        }
    }

    #[test]
    fn ten_client_idempotent_reinstall_partial_removal_and_purge_roundtrip() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();

        let original_gitignore = "node_modules/\n";
        let original_agents_md = "# Project Guidelines\n\nWrite deterministic tests.\n";
        let original_claude_md = "# Claude Notes\n\nFollow repo conventions.\n";
        let original_gemini_md = "# Gemini Notes\n";
        let original_claude_settings = "{\n  \"theme\": \"dark\",\n  \"hooks\": {\n    \"Stop\": [{\"command\": \"echo done\"}]\n  }\n}\n";
        let original_cursor_hooks = "{\n  \"version\": 1,\n  \"hooks\": {\n    \"afterFileEdit\": [{\"command\": \"fmt\"}]\n  }\n}\n";

        fs::write(root.join(".gitignore"), original_gitignore).unwrap();
        fs::write(root.join("AGENTS.md"), original_agents_md).unwrap();
        fs::write(root.join("CLAUDE.md"), original_claude_md).unwrap();
        fs::write(root.join("GEMINI.md"), original_gemini_md).unwrap();
        fs::create_dir_all(root.join(".claude")).unwrap();
        fs::write(root.join(".claude/settings.json"), original_claude_settings).unwrap();
        fs::create_dir_all(root.join(".cursor")).unwrap();
        fs::write(root.join(".cursor/hooks.json"), original_cursor_hooks).unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let ten_clients = [
            Agent::Claude,
            Agent::Codex,
            Agent::Agy,
            Agent::Cursor,
            Agent::Gemini,
            Agent::Copilot,
            Agent::Windsurf,
            Agent::Kiro,
            Agent::Cline,
            Agent::Roo,
        ];

        // First install + idempotent second install must NOT overwrite `before` snapshots.
        crate::agents::init(&ws, &ten_clients, true).unwrap();
        crate::agents::init(&ws, &ten_clients, true).unwrap();

        for expected in [
            ".claude/settings.json",
            ".codex/hooks.json",
            ".agents/hooks.json",
            ".cursor/hooks.json",
            ".gemini/settings.json",
            ".github/hooks/justless.json",
            ".windsurf/hooks.json",
            ".windsurf/rules/justless.md",
            ".kiro/hooks/justless.json",
            ".kiro/steering/justless.md",
            ".clinerules/justless.md",
            ".roo/rules/justless.md",
        ] {
            assert!(root.join(expected).is_file(), "expected `{expected}`");
        }

        // Partial removal of Codex alone removes `.codex/hooks.json` & `.codex/` while
        // keeping the shared `AGENTS.md` Justless section for Agy/Cursor/Copilot.
        remove(&ws, Some(&[Agent::Codex]), false, false).unwrap();
        assert!(!root.join(".codex").exists());
        assert!(
            fs::read_to_string(root.join("AGENTS.md"))
                .unwrap()
                .contains(START),
            "shared AGENTS.md section must stay while other readers remain"
        );

        // Full `init --remove --purge` restores every pre-existing file byte-for-byte
        // and deletes every file/directory setup created, including `.justless/`.
        remove(&ws, None, false, true).unwrap();
        assert_eq!(
            fs::read_to_string(root.join(".gitignore")).unwrap(),
            original_gitignore
        );
        assert_eq!(
            fs::read_to_string(root.join("AGENTS.md")).unwrap(),
            original_agents_md
        );
        assert_eq!(
            fs::read_to_string(root.join("CLAUDE.md")).unwrap(),
            original_claude_md
        );
        assert_eq!(
            fs::read_to_string(root.join("GEMINI.md")).unwrap(),
            original_gemini_md
        );
        assert_eq!(
            fs::read_to_string(root.join(".claude/settings.json")).unwrap(),
            original_claude_settings
        );
        assert_eq!(
            fs::read_to_string(root.join(".cursor/hooks.json")).unwrap(),
            original_cursor_hooks
        );
        for gone in [
            ".codex",
            ".agents",
            ".gemini",
            ".github",
            ".windsurf",
            ".kiro",
            ".clinerules",
            ".roo",
            ".justless",
        ] {
            assert!(!root.join(gone).exists(), "`{gone}` should be deleted");
        }
    }
}
