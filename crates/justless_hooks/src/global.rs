//! `justless init --global`: opt-in user-level hooks for Claude Code, Codex,
//! Antigravity CLI, Cursor, Gemini CLI, OpenCode and Windsurf.
//!
//! Setup writes the same hooks `init --hooks` writes into the user's own hook file:
//! `settings.json` in `CLAUDE_CONFIG_DIR` or `~/.claude`, `hooks.json` in
//! `CODEX_HOME` or `~/.codex`, `hooks.json` in `~/.gemini/config`, `hooks.json` in
//! `~/.cursor`, `settings.json` in `$GEMINI_CLI_HOME/.gemini` or `~/.gemini`,
//! `plugins/justless.js` in `OPENCODE_CONFIG_DIR`, `$XDG_CONFIG_HOME/opencode` or
//! `~/.config/opencode`, and `hooks.json` in `~/.codeium/windsurf`, with every
//! other key kept. Each handler runs `justless hook-CLIENT MODE --global`, which
//! finds the project per call from the folder the hook input names (see
//! `agents::hook_cwd`) and answers with the client's no-op when there is none to
//! serve: outside a marked project, in the home directory or a client's config
//! directory, in a project whose `.justless.toml` sets `global_hooks = false` or
//! fails to load, and in a project whose own settings already run Justless's hook
//! for that event, which takes precedence so no command is handled twice.
//!
//! Setup records each file it writes, with its digest and the file as it was, in
//! the private `global-setup.json` beside the project registry. `init --remove
//! --global` restores a file that still holds what setup wrote byte for byte, and
//! otherwise deletes only the handlers that pass `--global`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::ArgMatches;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agents::{self, Agent};
use justless_core::workspace::{Workspace, private_dir, write_json, write_text};

/// The clients with user-level hooks.
pub const CLIENTS: [Agent; 7] = [
    Agent::Claude,
    Agent::Codex,
    Agent::Agy,
    Agent::Cursor,
    Agent::Gemini,
    Agent::OpenCode,
    Agent::Windsurf,
];
/// What each global handler passes after its mode.
const SUFFIX: &str = " --global";
const RECORD: &str = "global-setup.json";

fn variable(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

use justless_core::workspace::user_home as home;

/// The `--agent` name of a client with user-level hooks.
pub fn name(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "claude",
        Agent::Codex => "codex",
        Agent::Cursor => "cursor",
        Agent::Gemini => "gemini",
        Agent::OpenCode => "opencode",
        Agent::Windsurf => "windsurf",
        _ => "agy",
    }
}

fn label(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "Claude Code",
        Agent::Codex => "Codex",
        Agent::Cursor => "Cursor",
        Agent::Gemini => "Gemini CLI",
        Agent::OpenCode => "OpenCode",
        Agent::Windsurf => "Windsurf",
        _ => "Antigravity CLI",
    }
}

/// A client's user-level config directory: `CLAUDE_CONFIG_DIR` or `~/.claude`,
/// `CODEX_HOME` or `~/.codex`, `~/.gemini/config` for Antigravity CLI, `~/.cursor`
/// for Cursor, `$GEMINI_CLI_HOME/.gemini` or `~/.gemini` for Gemini CLI, which
/// reads no `GEMINI_CONFIG_DIR`, `OPENCODE_CONFIG_DIR`,
/// `$XDG_CONFIG_HOME/opencode` or `~/.config/opencode` for OpenCode, and
/// `~/.codeium/windsurf` for Windsurf. Tests override Agy, Cursor, Gemini and
/// Windsurf with `JUSTLESS_TEST_AGY_CONFIG_DIR`,
/// `JUSTLESS_TEST_CURSOR_CONFIG_DIR`, `JUSTLESS_TEST_GEMINI_CONFIG_DIR` and
/// `JUSTLESS_TEST_WINDSURF_CONFIG_DIR`.
pub fn config_dir(agent: Agent) -> Option<PathBuf> {
    if agent == Agent::Gemini {
        return variable("JUSTLESS_TEST_GEMINI_CONFIG_DIR")
            .or_else(|| variable("GEMINI_CLI_HOME").map(|dir| dir.join(".gemini")))
            .or_else(|| home().map(|home| home.join(".gemini")));
    }
    if agent == Agent::OpenCode {
        return variable("OPENCODE_CONFIG_DIR")
            .or_else(|| variable("XDG_CONFIG_HOME").map(|dir| dir.join("opencode")))
            .or_else(|| home().map(|home| home.join(".config/opencode")));
    }
    let (keys, folder): (&[&str], &str) = match agent {
        Agent::Claude => (&["CLAUDE_CONFIG_DIR"], ".claude"),
        Agent::Codex => (&["CODEX_HOME"], ".codex"),
        Agent::Agy => (&["JUSTLESS_TEST_AGY_CONFIG_DIR"], ".gemini/config"),
        Agent::Cursor => (&["JUSTLESS_TEST_CURSOR_CONFIG_DIR"], ".cursor"),
        Agent::Windsurf => (&["JUSTLESS_TEST_WINDSURF_CONFIG_DIR"], ".codeium/windsurf"),
        _ => return None,
    };
    keys.iter()
        .find_map(|key| variable(key))
        .or_else(|| home().map(|home| home.join(folder)))
}

/// The user-level file `init --global` writes for a client.
pub fn hook_file(agent: Agent) -> Option<PathBuf> {
    let file = match agent {
        Agent::Claude | Agent::Gemini => "settings.json",
        Agent::OpenCode => "plugins/justless.js",
        _ => "hooks.json",
    };
    config_dir(agent).map(|directory| directory.join(file))
}

// ---------------------------------------------------------------------------
// Setup and removal

#[derive(Default, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    files: BTreeMap<PathBuf, Written>,
    /// Directories setup created for those files.
    #[serde(default)]
    directories: BTreeSet<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct Written {
    /// SHA-256 of the bytes Justless last wrote.
    digest: String,
    /// The file without Justless, or `None` when Justless created it.
    before: Option<String>,
}

fn digest(text: &str) -> String {
    justless_core::text::source_digest(text.as_bytes())
}

fn load() -> Record {
    justless_core::registry::home()
        .and_then(|home| justless_core::text::read_regular(&home.join(RECORD)).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save(record: &Record) -> Result<()> {
    let home = justless_core::registry::home()
        .context("no state or home directory for the setup record")?;
    if let Some(parent) = home.parent() {
        fs::create_dir_all(parent)?;
    }
    private_dir(&home)?;
    write_json(&home.join(RECORD), record)
}

/// Note that setup is about to replace `path` with `contents`, and the directories
/// it is about to create, as `uninstall::remember` does for project files. A lost
/// record only costs exactness on removal, so a failure never stops setup.
fn remember(agent: Agent, path: &Path, contents: &str) {
    let mut record = load();
    for directory in path.ancestors().skip(1) {
        match fs::symlink_metadata(directory) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                record.directories.insert(directory.to_path_buf());
            }
            _ => break,
        }
    }
    let current = read_regular_file(path).ok();
    let key = path.display().to_string();
    let recorded = record.files.get(path);
    let before = match (&current, recorded) {
        (None, _) => None,
        (Some(text), Some(entry)) if entry.digest == digest(text) => entry.before.clone(),
        (Some(text), _) => match crate::uninstall::strip_global(
            agent,
            &key,
            text,
            recorded.and_then(|entry| entry.before.as_deref()),
        ) {
            Ok(None) => Some(text.clone()),
            Ok(Some((_, left))) => left,
            Err(_) => {
                record.files.remove(path);
                let _ = save(&record);
                return;
            }
        },
    };
    record.files.insert(
        path.to_path_buf(),
        Written {
            digest: digest(contents),
            before,
        },
    );
    let _ = save(&record);
}

/// The files removal cleans for `agent`: its hook file, and for Gemini CLI the
/// `settings.json` in `GEMINI_CONFIG_DIR` when the record shows an earlier setup
/// wrote it there, as setup read that variable before Gemini CLI was found to
/// ignore it.
fn removal_files(agent: Agent, record: &Record) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = hook_file(agent).into_iter().collect();
    if agent == Agent::Gemini
        && let Some(earlier) = variable("GEMINI_CONFIG_DIR").map(|dir| dir.join("settings.json"))
        && record.files.contains_key(&earlier)
        && !files.iter().any(|file| same_file(file, &earlier))
    {
        files.push(earlier);
    }
    files
}

/// Whether two paths name one file, as through a link, or the same text when
/// either cannot be resolved.
fn same_file(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// The clients `--agent` names, which must have user-level hooks. Without it,
/// setup takes those [`detected`] here and removal takes all of them.
pub fn chosen(matches: &ArgMatches, setup: bool) -> Result<Vec<Agent>> {
    if matches.occurrences_of("agent") > 0 {
        let mut agents = Vec::new();
        for value in matches.values_of("agent").into_iter().flatten() {
            let agent = Agent::parse(value)?;
            ensure!(
                CLIENTS.contains(&agent),
                "--global sets up Claude Code, Codex, Antigravity CLI, Cursor, Gemini CLI, OpenCode and Windsurf only, not {value}"
            );
            if !agents.contains(&agent) {
                agents.push(agent);
            }
        }
        return Ok(agents);
    }
    if !setup {
        return Ok(CLIENTS.to_vec());
    }
    let found: Vec<Agent> = CLIENTS
        .into_iter()
        .filter(|&agent| detected(agent))
        .collect();
    ensure!(
        !found.is_empty(),
        "found no Claude Code, Codex, Antigravity CLI, Cursor, Gemini CLI, OpenCode or Windsurf config directory; name the client with --agent claude, --agent codex, --agent agy, --agent cursor, --agent gemini, --agent opencode or --agent windsurf"
    );
    Ok(found)
}

/// Whether setup without `--agent` takes `agent`: its config directory exists.
/// Antigravity CLI keeps its own files in `~/.gemini` too, `config/` and
/// `antigravity-cli/`, so that folder alone does not show Gemini CLI: it counts
/// only when the folder also holds Gemini CLI's `settings.json`, or its `tmp/`
/// folder of per-project chats and logs, the one `discover` reads.
fn detected(agent: Agent) -> bool {
    let Some(directory) = config_dir(agent).filter(|directory| directory.is_dir()) else {
        return false;
    };
    agent != Agent::Gemini
        || directory.join("settings.json").is_file()
        || directory.join("tmp").is_dir()
}

/// `justless init --global`.
pub fn init(matches: &ArgMatches) -> Result<()> {
    let chosen = chosen(matches, true)?;
    // Every file is read and merged before any is written.
    let mut plan = Vec::new();
    for agent in chosen {
        let path = hook_file(agent).context("no home directory to find the user settings in")?;
        match agents::merge_hooks(&path, agent, SUFFIX)? {
            Some(contents) => plan.push((agent, path, contents)),
            None => println!(
                "{} already has the global {} hooks",
                path.display(),
                label(agent)
            ),
        }
    }
    for (agent, path, contents) in &plan {
        remember(*agent, path, contents);
        let parent = path.parent().context("hook file without a directory")?;
        if fs::symlink_metadata(parent).is_err() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        write_text(path, contents)?;
        println!("Updated {}", path.display());
    }
    if !plan.is_empty() {
        println!(
            "The global hooks work in every project with a .git, .justless.toml or project file, except the home directory. A project's own Justless hooks take precedence, and `global_hooks = false` in its .justless.toml keeps the global hooks out. Start a new agent session to load them."
        );
    }
    if plan.iter().any(|(agent, _, _)| *agent == Agent::Codex) {
        println!("Review and trust the new hooks with /hooks in Codex.");
    }
    Ok(())
}

/// User-level MCP config paths (Antigravity CLI and Windsurf) that currently
/// configure a `justless` MCP server. `init --remove --global` only edits the
/// hook files setup manages, so it prints a non-destructive note pointing to
/// each such file.
fn user_mcp_notices(selected: &[Agent]) -> Vec<PathBuf> {
    let mut notices = Vec::new();
    for (agent, client) in [
        (Agent::Agy, crate::mcp::Client::Agy),
        (Agent::Windsurf, crate::mcp::Client::Windsurf),
    ] {
        if !selected.contains(&agent) {
            continue;
        }
        let Some(path) = config_dir(agent).map(|dir| dir.join("mcp_config.json")) else {
            continue;
        };
        if crate::uninstall::has_json_mcp_server(&path, client.servers_key()) {
            notices.push(path);
        }
    }
    notices
}

/// `justless init --remove --global`.
pub fn remove(matches: &ArgMatches) -> Result<()> {
    let dry_run = matches.is_present("dry-run");
    let selected = chosen(matches, false)?;
    let mcp_notices = user_mcp_notices(&selected);
    let print_mcp_notes = || {
        for path in &mcp_notices {
            println!(
                "Note: {} still configures the user-level `justless` MCP server (`init --remove --global` removes only global hooks; edit that file to remove the MCP entry).",
                path.display()
            );
        }
    };
    let mut record = load();
    let mut changes: Vec<(PathBuf, String, Option<String>)> = Vec::new();
    for (agent, path) in selected.into_iter().flat_map(|agent| {
        removal_files(agent, &record)
            .into_iter()
            .map(move |path| (agent, path))
    }) {
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
            Ok(metadata) if !metadata.is_file() => {
                bail!(
                    "{} is not a regular file; remove its Justless hooks by hand",
                    path.display()
                )
            }
            Ok(_) => {}
        }
        let text = read_regular_file(&path).with_context(|| format!("read {}", path.display()))?;
        let key = path.display().to_string();
        // Setup's record of the file as it was keeps the user's own hook arrays,
        // even after the file changed since.
        let entry = record.files.get(&path);
        let stripped = crate::uninstall::strip_global(
            agent,
            &key,
            &text,
            entry.and_then(|entry| entry.before.as_deref()),
        )?;
        let recorded = entry.filter(|entry| entry.digest == digest(&text));
        let (what, outcome) = match (stripped, recorded) {
            (None, None) => continue,
            (Some((what, _)), Some(entry)) => (what, entry.before.clone()),
            (Some((what, left)), None) => (what, left),
            (None, Some(entry)) => ("the changes Justless made".into(), entry.before.clone()),
        };
        if outcome.as_deref() == Some(text.as_str()) {
            continue;
        }
        changes.push((path, what, outcome));
    }
    let (remove, delete) = if dry_run {
        ("remove", "delete")
    } else {
        ("removed", "deleted")
    };
    let line = |path: &Path, what: &str, outcome: &Option<String>| match outcome {
        Some(_) => format!("{}: {remove} {what}", path.display()),
        None => format!(
            "{}: {remove} {what} and {delete} the file, which held nothing else",
            path.display()
        ),
    };
    if changes.is_empty() {
        println!("No global Justless hooks to remove.");
        print_mcp_notes();
        return Ok(());
    }
    if dry_run {
        println!("Dry run, nothing changed. Removing the global hooks would change:");
        for (path, what, outcome) in &changes {
            println!("  {}", line(path, what, outcome));
        }
        print_mcp_notes();
        return Ok(());
    }
    println!("Removed the global Justless hooks:");
    for (path, what, outcome) in &changes {
        match outcome {
            Some(text) => write_text(path, text)?,
            None => fs::remove_file(path).with_context(|| format!("delete {}", path.display()))?,
        }
        record.files.remove(path);
        println!("  {}", line(path, what, outcome));
    }
    // Directories setup created go when they are empty, deepest first.
    let mut directories: Vec<PathBuf> = record.directories.iter().cloned().collect();
    directories.sort_by_key(|directory| std::cmp::Reverse(directory.components().count()));
    for directory in directories {
        if fs::read_dir(&directory).is_ok_and(|mut entries| entries.next().is_none())
            && fs::remove_dir(&directory).is_ok()
        {
            println!("  {}/: {remove} the empty directory", directory.display());
            record.directories.remove(&directory);
        } else if !directory.exists() {
            record.directories.remove(&directory);
        }
    }
    let _ = save(&record);
    print_mcp_notes();
    println!("Start a new agent session so the clients stop loading the global hooks.");
    Ok(())
}

// ---------------------------------------------------------------------------
// Running a global hook

/// Answer a `justless hook-CLIENT MODE --global` call: as the project hook would
/// in the project the input's `cwd` is in, or with the client's no-op. Returns
/// the exit status (`0` for JSON clients and Windsurf allow/no-op, `2` when
/// Windsurf blocks with an outline on stderr).
pub fn run_hook(agent: Agent, mode: &str) -> i32 {
    let input = agents::read_input();
    if crate::rewrite::disabled() {
        if agent != Agent::Windsurf
            && let Some(answer) = crate::rewrite::noop(agent, mode)
        {
            println!("{answer}");
        }
        return 0;
    }
    let workspace = std::panic::catch_unwind(|| project(agent, mode, &input))
        .ok()
        .flatten();
    if agent == Agent::Windsurf {
        return workspace
            .and_then(|workspace| {
                std::panic::catch_unwind(|| {
                    agents::run_exit_hook_on(&workspace, agent, mode, &input)
                })
                .ok()
            })
            .unwrap_or(0);
    }
    if agent == Agent::Agy && mode == "post-invocation" {
        let answer = std::panic::catch_unwind(|| agy_post_invocation(workspace.as_ref(), &input))
            .ok()
            .flatten()
            .unwrap_or_else(|| serde_json::json!({}));
        println!("{answer}");
        return 0;
    }
    let answered = workspace.is_some_and(|workspace| {
        std::panic::catch_unwind(|| agents::answer_hook(&workspace, agent, mode, &input))
            .is_ok_and(|result| result.is_ok())
    });
    if !answered && let Some(answer) = crate::rewrite::noop(agent, mode) {
        println!("{answer}");
    }
    0
}

/// Delivers queued Antigravity `post-invocation` notes for `--global`, including
/// when Antigravity was launched from `$HOME`, an unmarked parent folder, or a
/// multi-root workspace so `post-invocation` carries no edited file path.
/// Never creates `.justless/`, never touches opted-out or project-hooked repos,
/// and never scans the filesystem beyond registered projects under `workspacePaths`.
fn agy_post_invocation(workspace: Option<&Workspace>, input: &Value) -> Option<Value> {
    let primary = workspace.and_then(|ws| agents::agy_post_invocation_primary(ws, input));
    let hook_cwd = agents::hook_cwd(Agent::Agy, "post-invocation", input)
        .filter(|cwd| cwd.is_absolute())
        .and_then(|cwd| justless_core::workspace::existing_dir(&cwd));
    agents::agy_drain_post_invocation_notes(primary.as_deref(), true, input, |root, ws| {
        let check_cwd = hook_cwd
            .as_deref()
            .filter(|cwd| cwd.starts_with(root))
            .unwrap_or(root);
        skip(Agent::Agy, Some("post-invocation"), check_cwd, ws).is_none()
    })
}

/// The project a global hook serves for this call, if any.
fn project(agent: Agent, mode: &str, input: &Value) -> Option<Workspace> {
    let cwd = agents::hook_cwd(agent, mode, input)?;
    if !cwd.is_absolute() {
        return None;
    }
    // A `cwd` the agent removed is served from the nearest directory above it.
    let cwd = justless_core::workspace::existing_dir(&cwd)?;
    let root = marked_project_root(&cwd)?;
    let workspace = Workspace::for_hook(Some(root), None).ok()?;
    skip(agent, Some(mode), &cwd, &workspace)
        .is_none()
        .then_some(workspace)
}

/// The nearest marked project root enclosing `cwd` that stops strictly before
/// any [`outside`] directory (such as `$HOME`, `/`, `/tmp`, or a client config
/// directory). This resolves nested Git repositories and linked Git worktrees
/// (`.git` files) cleanly without letting stray markers in `$HOME` or `/tmp`
/// shadow nested projects or trigger false positives on unmarked temp/home dirs.
pub fn marked_project_root(cwd: &Path) -> Option<&Path> {
    let ancestors: Vec<&Path> = cwd.ancestors().take_while(|dir| !outside(dir)).collect();
    ancestors
        .iter()
        .copied()
        .find(|ancestor| ancestor.join(".git").exists())
        .or_else(|| {
            ancestors.iter().copied().find(|ancestor| {
                ancestor.join(".justless").is_dir() || ancestor.join(".justless.toml").is_file()
            })
        })
        .or_else(|| {
            ancestors.iter().copied().find(|ancestor| {
                justless_core::workspace::PROJECT_MARKERS
                    .iter()
                    .any(|name| ancestor.join(name).is_file())
            })
        })
}

/// Why the global hooks leave a project alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Neither the directory nor a parent has `.git`, `.justless/`,
    /// `.justless.toml` or a project file.
    Unmarked,
    /// The root is the filesystem root, the home directory, a system temporary
    /// directory, or a client's config directory, whose settings are the user's own.
    Outside,
    /// Its `.justless.toml` sets `global_hooks = false`.
    OptedOut,
    /// Its `.justless.toml` fails to load, so it may opt out, and every Justless
    /// command stops on the error.
    Unreadable,
    /// Its own settings run Justless's hook for the same client, which wins.
    ProjectHooks,
}

/// Whether `root` is the filesystem root, the home folder, a system temporary
/// directory itself (`/tmp`, `/var/tmp`, `$TMPDIR`), or inside a client's
/// configuration folder, whose settings are the user's own. That includes the
/// folder `GEMINI_CONFIG_DIR` names, where an earlier setup wrote Gemini CLI's
/// hooks, and `KIRO_HOME` / `~/.kiro`, which `doctor --fix` leaves alone too.
pub fn outside(root: &Path) -> bool {
    let canonical = |path: Option<PathBuf>| path.and_then(|path| path.canonicalize().ok());
    let resolved = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root = resolved.as_path();
    let is_temp_root = [
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/var/tmp"),
    ]
    .into_iter()
    .filter_map(|dir| dir.canonicalize().ok())
    .any(|dir| dir == root);
    root.parent().is_none()
        || canonical(home()).as_deref() == Some(root)
        || is_temp_root
        || CLIENTS
            .into_iter()
            .filter_map(|client| canonical(config_dir(client)))
            .chain(canonical(variable("GEMINI_CONFIG_DIR")))
            .chain(canonical(
                variable("KIRO_HOME").or_else(|| home().map(|home| home.join(".kiro"))),
            ))
            .any(|directory| root.starts_with(directory))
}

/// Whether the global hooks for `agent` leave the project of a call made in
/// `cwd` alone, and why, for `mode` or any mode; `None` when they serve it.
pub fn skip(agent: Agent, mode: Option<&str>, cwd: &Path, workspace: &Workspace) -> Option<Skip> {
    leaves(cwd, workspace)
        .or_else(|| project_hooks(agent, mode, cwd, &workspace.root).then_some(Skip::ProjectHooks))
}

/// Why the global hooks leave the project of a call made in `cwd` alone whatever
/// its own hooks are, or `None` when they would serve it.
pub fn leaves(cwd: &Path, workspace: &Workspace) -> Option<Skip> {
    if outside(&workspace.root) {
        return Some(Skip::Outside);
    }
    if marked_project_root(cwd).is_none() {
        return Some(Skip::Unmarked);
    }
    match workspace.settings() {
        Err(_) => Some(Skip::Unreadable),
        Ok(settings) if !settings.global_hooks => Some(Skip::OptedOut),
        Ok(_) => None,
    }
}

/// Whether the hook files in the project folder `root` itself run Justless's
/// hook for `agent`, whatever `CLAUDE_PROJECT_DIR` names. Reads only.
pub fn hooked_at(agent: Agent, root: &Path) -> bool {
    if CLIENTS.contains(&agent) {
        return hooks_in(agent, None, &[root.to_path_buf()]);
    }
    if !agent.has_hooks() {
        return false;
    }
    read_project_file(&root.join(agent.hook_file())).is_some_and(|text| {
        text.contains("justless hook-") || text.starts_with("// Managed by Justless.")
    })
}

/// The most of a project's hook, instructions or settings file that is read, like
/// the cap on a transcript read whole.
const MAX_PROJECT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// The text of a project's hook or instructions file, or `None` when
/// [`read_regular_file`] refuses or cannot read it.
pub fn read_project_file(path: &Path) -> Option<String> {
    read_regular_file(path).ok()
}

/// The text of `path` when it is, after following symlinks, a regular file of at
/// most `MAX_PROJECT_FILE_BYTES`. A named pipe, a device or a larger file is an
/// error and is never read, so a project's files can neither block a hook nor
/// fill memory. A missing file is `NotFound` or `NotADirectory`, as from
/// `fs::read_to_string`, so a caller can tell it from one it must not trust.
pub fn read_regular_file(path: &Path) -> std::io::Result<String> {
    use std::io::Error;
    let check = |meta: fs::Metadata| {
        if !meta.is_file() {
            return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
        }
        if meta.len() > MAX_PROJECT_FILE_BYTES {
            return Err(Error::new(ErrorKind::InvalidData, "larger than 16 MiB"));
        }
        Ok(())
    };
    check(fs::metadata(path)?)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // A file swapped for a named pipe after the check still opens at once, and
    // the check on the open file then refuses it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    check(file.metadata()?)?;
    let mut text = String::new();
    file.take(MAX_PROJECT_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_PROJECT_FILE_BYTES {
        return Err(Error::new(ErrorKind::InvalidData, "larger than 16 MiB"));
    }
    Ok(text)
}

/// Whether a project's own settings run Justless's hook for `agent`, for `mode`
/// or any mode: Claude Code's project settings in `$CLAUDE_PROJECT_DIR`, where it
/// loads them, or else in `cwd` and its parents up to `root`, and the Codex,
/// Antigravity CLI, Cursor and Gemini CLI hook files in `cwd` and its parents up
/// to `root`. The user-level file never counts.
pub fn project_hooks(agent: Agent, mode: Option<&str>, cwd: &Path, root: &Path) -> bool {
    let mut directories: Vec<PathBuf> = cwd
        .ancestors()
        .take_while(|directory| directory.starts_with(root))
        .map(Path::to_path_buf)
        .collect();
    if agent == Agent::Claude
        && let Some(project) = variable("CLAUDE_PROJECT_DIR")
    {
        directories = vec![project];
    }
    hooks_in(agent, mode, &directories)
}

/// Whether a hook file of `agent` in one of `directories` runs its Justless
/// hook, for `mode` or any mode. The user-level file never counts.
fn hooks_in(agent: Agent, mode: Option<&str>, directories: &[PathBuf]) -> bool {
    let user = hook_file(agent).and_then(|file| file.canonicalize().ok());
    if agent == Agent::OpenCode {
        let files = [
            ".opencode/plugins/justless.js",
            ".opencode/plugin/justless.js",
        ];
        return directories.iter().any(|directory| {
            files.iter().any(|file| {
                let path = directory.join(file);
                if path.canonicalize().ok() == user {
                    return false;
                }
                read_project_file(&path).is_some_and(|text| {
                    text.starts_with("// Managed by Justless.")
                        || text.contains("justless hook-opencode")
                        || text.contains("justless hook-claude")
                })
            })
        });
    }
    let files: &[&str] = match agent {
        Agent::Claude => &[".claude/settings.json", ".claude/settings.local.json"],
        Agent::Codex => &[".codex/hooks.json"],
        Agent::Cursor => &[".cursor/hooks.json"],
        Agent::Gemini => &[".gemini/settings.json"],
        Agent::Windsurf => &[".windsurf/hooks.json"],
        _ => &[
            ".agents/hooks.json",
            ".agent/hooks.json",
            "_agents/hooks.json",
            "_agent/hooks.json",
        ],
    };
    directories.iter().any(|directory| {
        files.iter().any(|file| {
            let path = directory.join(file);
            if path.canonicalize().ok() == user {
                return false;
            }
            read_project_file(&path)
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|config| handlers(&config, agent, mode, false) > 0)
        })
    })
}

/// How many handlers in a hook config run `justless hook-AGENT`, for `mode` or any
/// mode, with `--global` or without it.
fn handlers(config: &Value, agent: Agent, mode: Option<&str>, global: bool) -> usize {
    let count_events = |events: &serde_json::Map<String, Value>| {
        events
            .values()
            .filter_map(Value::as_array)
            .flatten()
            .flat_map(|entry| {
                let nested = entry["hooks"].as_array().into_iter().flatten();
                std::iter::once(entry).chain(nested)
            })
            .filter_map(|handler| handler["command"].as_str())
            .filter(|command| runs(command, agent, mode, global))
            .count()
    };
    if agent == Agent::Agy {
        return config
            .as_object()
            .into_iter()
            .flat_map(|groups| groups.values())
            .filter_map(Value::as_object)
            .filter(|events| events.get("enabled") != Some(&Value::Bool(false)))
            .map(count_events)
            .sum();
    }
    config["hooks"].as_object().map_or(0, count_events)
}

/// Whether a shell command runs `justless hook-AGENT MODE`, with `--global` or not.
/// Handles quoted paths with spaces via `shlex` and Windows backslash paths via
/// plain whitespace splitting.
fn runs(command: &str, agent: Agent, mode: Option<&str>, global: bool) -> bool {
    let plain: Vec<String> = command
        .split_whitespace()
        .map(|word| word.trim_matches(['"', '\'']).to_owned())
        .collect();
    let subcommand = format!("hook-{}", name(agent));
    [shlex::split(command), Some(plain)]
        .into_iter()
        .flatten()
        .any(|words| {
            let mut words = words.iter().skip_while(|word| {
                word.as_str() == "env" || word.contains('=') && !word.starts_with('-')
            });
            let is_justless = words.next().is_some_and(|program| {
                let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
                base == "justless" || base.eq_ignore_ascii_case("justless.exe")
            });
            let rest: Vec<&str> = words.map(String::as_str).collect();
            is_justless
                && rest.contains(&"--global") == global
                && rest.iter().enumerate().any(|(index, word)| {
                    *word == subcommand
                        && mode.is_none_or(|mode| {
                            rest[index + 1..]
                                .iter()
                                .find(|word| !word.starts_with('-'))
                                .is_some_and(|next| *next == mode)
                        })
                })
        })
}

// ---------------------------------------------------------------------------
// What `doctor` reports

/// The global hooks of one client, as its user-level file holds them.
pub struct Installed {
    pub agent: Agent,
    pub label: &'static str,
    pub file: PathBuf,
    /// Handlers that pass `--global`.
    pub global: usize,
    /// Justless handlers in the same file without `--global`, which run in every
    /// project as well and so handle commands twice.
    pub plain: usize,
    /// Setup would add hooks this version writes.
    pub incomplete: bool,
    /// Why setup cannot read or update the file, such as JSON that does not
    /// parse in a file that names this client's Justless hook.
    pub broken: Option<String>,
}

/// Each client whose user-level file has Justless hooks, or names one in a file
/// setup cannot read. Reads only.
pub fn installed() -> Vec<Installed> {
    let mut found = Vec::new();
    for agent in CLIENTS {
        let Some(file) = hook_file(agent) else {
            continue;
        };
        let Ok(text) = read_regular_file(&file) else {
            continue;
        };
        let entry = |global, plain, incomplete, broken| Installed {
            agent,
            label: label(agent),
            file: file.clone(),
            global,
            plain,
            incomplete,
            broken,
        };
        if agent == Agent::OpenCode {
            let merged = agents::merge_hooks(&file, agent, SUFFIX);
            let broken = merged.as_ref().err().map(|error| format!("{error:#}"));
            if text.is_empty() && broken.is_none() {
                continue;
            }
            if text.starts_with("// Managed by Justless.") {
                let is_global = text.contains("const GLOBAL = true;");
                let global = usize::from(is_global);
                let plain = usize::from(!is_global);
                let incomplete = is_global && merged.as_ref().is_ok_and(Option::is_some);
                found.push(entry(global, plain, incomplete, broken));
            } else {
                found.push(entry(0, 0, false, broken));
            }
            continue;
        }
        let config = match serde_json::from_str::<Value>(&text) {
            Ok(config) => config,
            Err(error) if text.contains(&format!("justless hook-{}", name(agent))) => {
                let broken = format!("not valid JSON ({error})");
                found.push(entry(0, 0, false, Some(broken)));
                continue;
            }
            Err(_) => continue,
        };
        let global = handlers(&config, agent, None, true);
        let plain = handlers(&config, agent, None, false);
        if global + plain == 0 {
            continue;
        }
        let merged = agents::merge_hooks(&file, agent, SUFFIX);
        let incomplete = global > 0 && merged.as_ref().is_ok_and(Option::is_some);
        let broken = merged.err().map(|error| format!("{error:#}"));
        found.push(entry(global, plain, incomplete, broken));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_mcp_notices_checks_only_selected_global_mcp_clients() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("mcp_config.json");
        fs::write(
            &config,
            r#"{"mcpServers":{"justless":{"command":"justless","args":["mcp"]}}}"#,
        )
        .unwrap();
        assert!(crate::uninstall::has_json_mcp_server(
            &config,
            crate::mcp::Client::Agy.servers_key()
        ));
        assert!(crate::uninstall::has_json_mcp_server(
            &config,
            crate::mcp::Client::Windsurf.servers_key()
        ));
        assert!(user_mcp_notices(&[Agent::Claude, Agent::Codex]).is_empty());
    }

    #[test]
    fn outside_and_marked_project_root_resolve_nested_repos_and_worktrees_without_temp_or_home_false_positives()
     {
        // System temp root and filesystem root are always `outside`, while a
        // project directory inside the temp folder is not.
        assert!(outside(&std::env::temp_dir()));
        if let Some(root) = std::env::temp_dir().ancestors().last() {
            assert!(outside(root));
        }
        if let Some(home_dir) = home() {
            assert!(outside(&home_dir));
        }

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        assert!(!outside(&base));

        // Unmarked loose folder under temp dir resolves to no project root.
        let loose = base.join("loose");
        fs::create_dir_all(&loose).unwrap();
        assert_eq!(marked_project_root(&loose), None);

        // Outer Git repo + nested Git repo + linked Git worktree (`.git` regular file).
        let outer = base.join("outer");
        let nested_repo = outer.join("vendor/nested-repo");
        let nested_src = nested_repo.join("src");
        let worktree = outer.join(".worktrees/feature-wt");
        let worktree_src = worktree.join("src");
        let wt_gitdir = outer.join(".git/worktrees/feature-wt");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(nested_repo.join(".git")).unwrap();
        fs::create_dir_all(&nested_src).unwrap();
        fs::create_dir_all(&worktree_src).unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        fs::write(
            wt_gitdir.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();

        assert_eq!(marked_project_root(&outer), Some(outer.as_path()));
        assert_eq!(
            marked_project_root(&nested_src),
            Some(nested_repo.as_path())
        );
        assert_eq!(marked_project_root(&worktree_src), Some(worktree.as_path()));

        // Project resolution for a linked worktree uses the worktree root cleanly,
        // and respects its own project hooks without confusing them with `outer`.
        let wt_ws = Workspace::for_hook(Some(&worktree), None).unwrap();
        assert!(wt_ws.is_linked_worktree());
        assert_eq!(
            skip(Agent::Codex, Some("before-command"), &worktree_src, &wt_ws),
            None
        );
        fs::create_dir_all(worktree.join(".codex")).unwrap();
        fs::write(
            worktree.join(".codex/hooks.json"),
            agents::fresh_hooks(Agent::Codex).unwrap(),
        )
        .unwrap();
        assert_eq!(
            skip(Agent::Codex, Some("before-command"), &worktree_src, &wt_ws),
            Some(Skip::ProjectHooks)
        );
        // Outer repo without `.codex/hooks.json` is still served by global Codex hooks.
        let outer_ws = Workspace::for_hook(Some(&outer), None).unwrap();
        assert_eq!(
            skip(Agent::Codex, Some("before-command"), &outer, &outer_ws),
            None
        );

        // `runs()` handles POSIX quoted paths and Windows backslash paths uniformly.
        assert!(runs(
            "justless hook-claude before-command --global",
            Agent::Claude,
            Some("before-command"),
            true
        ));
        assert!(runs(
            r"C:\Users\dev\.cargo\bin\justless.exe hook-claude before-command --global",
            Agent::Claude,
            Some("before-command"),
            true
        ));
        assert!(!runs(
            "justless hook-claude before-command",
            Agent::Claude,
            Some("before-command"),
            true
        ));
        assert!(runs(
            "justless hook-windsurf before-read --global",
            Agent::Windsurf,
            Some("before-read"),
            true
        ));
    }

    #[test]
    fn global_hook_parity_and_hooked_at_across_all_clients() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        let ws = Workspace::for_hook(Some(&root), None).unwrap();

        // Hookless clients always report `hooked_at == false` without touching disk.
        for agent in [Agent::Cline, Agent::Roo, Agent::Kilo] {
            assert!(!hooked_at(agent, &root), "{agent:?}");
        }

        // Every client in `CLIENTS` produces valid `--global` hooks via `merge_hooks`,
        // recognized by `handlers(..., true)` and distinct from project hooks.
        let global_dir = tempfile::tempdir().unwrap();
        for agent in CLIENTS {
            let file_name = match agent {
                Agent::Claude | Agent::Gemini => "settings.json",
                Agent::OpenCode => "justless.js",
                _ => "hooks.json",
            };
            let path = global_dir
                .path()
                .join(format!("{}-{file_name}", name(agent)));
            let contents = agents::merge_hooks(&path, agent, SUFFIX)
                .unwrap()
                .unwrap_or_else(|| panic!("expected global hooks for {agent:?}"));
            if agent == Agent::OpenCode {
                assert!(contents.contains("const GLOBAL = true;"));
            } else {
                let parsed: Value = serde_json::from_str(&contents).unwrap();
                assert!(
                    handlers(&parsed, agent, None, true) > 0,
                    "{agent:?}: {contents}"
                );
                assert_eq!(
                    handlers(&parsed, agent, None, false),
                    0,
                    "{agent:?} global file must have zero non-global handlers"
                );
            }
            assert!(!hooked_at(agent, &root), "fresh repo not hooked: {agent:?}");
        }

        // Installing project hooks for all hooked clients makes `hooked_at` true
        // and causes global hooks to yield via `Skip::ProjectHooks`.
        agents::init(
            &ws,
            &[
                Agent::Claude,
                Agent::Codex,
                Agent::Agy,
                Agent::Cursor,
                Agent::Gemini,
                Agent::OpenCode,
                Agent::Windsurf,
                Agent::Copilot,
                Agent::Kiro,
            ],
            true,
        )
        .unwrap();
        for agent in [
            Agent::Claude,
            Agent::Codex,
            Agent::Agy,
            Agent::Cursor,
            Agent::Gemini,
            Agent::OpenCode,
            Agent::Windsurf,
            Agent::Copilot,
            Agent::Kiro,
        ] {
            assert!(hooked_at(agent, &root), "expected hooked_at for {agent:?}");
        }
        for agent in CLIENTS {
            assert_eq!(
                skip(agent, None, &root, &ws),
                Some(Skip::ProjectHooks),
                "{agent:?} project hooks must take precedence over global hooks"
            );
        }

        // `global_hooks = false` opts out cleanly before checking project hooks.
        fs::write(root.join(".justless.toml"), "global_hooks = false\n").unwrap();
        for agent in CLIENTS {
            assert_eq!(
                skip(agent, None, &root, &ws),
                Some(Skip::OptedOut),
                "{agent:?} must honor global_hooks = false"
            );
        }
    }

    #[test]
    fn global_hooks_are_idempotent_and_noop_on_unmarked_unreadable_and_outside_dirs() {
        // 1. Idempotent global hook merge across all 7 global clients: writing once then
        //    calling `merge_hooks(..., " --global")` again returns `Ok(None)`.
        let global_dir = tempfile::tempdir().unwrap();
        for agent in CLIENTS {
            let file_name = match agent {
                Agent::Claude | Agent::Gemini => "settings.json",
                Agent::OpenCode => "justless.js",
                _ => "hooks.json",
            };
            let path = global_dir
                .path()
                .join(format!("idem-{}-{file_name}", name(agent)));
            let first = agents::merge_hooks(&path, agent, SUFFIX)
                .unwrap()
                .unwrap_or_else(|| panic!("expected initial global hooks for {agent:?}"));
            fs::write(&path, &first).unwrap();
            assert_eq!(
                agents::merge_hooks(&path, agent, SUFFIX).unwrap(),
                None,
                "second global merge must be a no-op for {agent:?}"
            );
        }

        // 2. Unmarked folder, unreadable `.justless.toml`, and outside root all return
        //    the expected `Skip` reason so `run_hook` answers with the client's no-op.
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();

        let unmarked = base.join("scratch");
        fs::create_dir_all(&unmarked).unwrap();
        let unmarked_ws = Workspace {
            state: unmarked.join(".justless"),
            origin: unmarked.clone(),
            cwd: unmarked.clone(),
            root: unmarked.clone(),
        };
        for agent in CLIENTS {
            assert_eq!(
                skip(agent, Some("before-command"), &unmarked, &unmarked_ws),
                Some(Skip::Unmarked),
                "{agent:?} must skip unmarked dir"
            );
        }

        let broken = base.join("broken-toml");
        fs::create_dir_all(broken.join(".git")).unwrap();
        fs::write(broken.join(".justless.toml"), "context_budget = [invalid\n").unwrap();
        let broken_ws = Workspace::for_hook(Some(&broken), None).unwrap();
        for agent in CLIENTS {
            assert_eq!(
                skip(agent, Some("before-command"), &broken, &broken_ws),
                Some(Skip::Unreadable),
                "{agent:?} must skip unreadable .justless.toml"
            );
        }

        // Outside root (temp dir root itself) always skips with `Skip::Outside`.
        let temp_root = std::env::temp_dir()
            .canonicalize()
            .unwrap_or_else(|_| std::env::temp_dir());
        let outside_ws = Workspace {
            state: temp_root.join(".justless"),
            origin: temp_root.clone(),
            cwd: temp_root.clone(),
            root: temp_root.clone(),
        };
        for agent in CLIENTS {
            assert_eq!(
                skip(agent, None, &temp_root, &outside_ws),
                Some(Skip::Outside),
                "{agent:?} must skip outside root"
            );
        }
    }
}
