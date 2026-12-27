//! `justless doctor` checks the binary, each agent's hooks and instructions, MCP
//! entries and `.justless/` against what this version of Justless writes, and prints
//! a fix for each problem. It only reads: it never opens the index, takes a lock or
//! creates `.justless/`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use clap::{Arg, ArgMatches, Command};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use justless_core::workspace::{
    PROJECT_MARKERS, Rule, Settings, Workspace, check_command_rule, check_exclusion,
    user_filters_path,
};
use justless_hooks::agents::{self, AGENTS, Agent};
use justless_hooks::claude_permissions;
use justless_hooks::mcp::Client;
use justless_state::history::{human_bytes, now_ms, utc_date};

pub fn command() -> Command<'static> {
    Command::new("doctor")
        .about("Check this project's Justless setup and print a fix for each problem")
        .arg(Arg::new("json").long("json").help("Print a JSON report"))
        .arg(Arg::new("fix").long("fix").help(
            "Run the `justless init` fixes for this project's problems, then check again. \
             Commands and edits by hand are listed, never run",
        ))
}

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Built-in redaction rules version, matching `justless_core::redact::RULES_VERSION`.
const REDACT_RULES_VERSION: &str = "8";
/// The Git commit this binary was built from, or empty outside Git. See `build.rs`.
pub const REVISION: &str = env!("JUSTLESS_REVISION");
/// Run records read for evidence that hooks route commands, newest first.
const SCANNED_RUNS: usize = 500;
/// Run directories measured for the archive size.
const MEASURED_RUNS: usize = 20_000;
/// Recent window (days) scanned in `.justless/proxy/requests-*.jsonl`.
const PROXY_RECENT_DAYS: u64 = 7;
/// Maximum bytes scanned from the tail of a recent monthly proxy ledger.
const PROXY_SCAN_BYTES: u64 = 8 << 20;
/// Maximum recent monthly proxy ledgers scanned (7 days spans at most 2 months).
const PROXY_MAX_FILES: usize = 2;
/// Maximum user filter TOML file size read by `doctor` (matching `filters_cli`).
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum `.justless.toml` size read by `doctor` (matching `Workspace::settings`).
const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;
/// Maximum small state JSON (`record.json`, `activity.json`) read by `doctor`.
const MAX_STATE_JSON_BYTES: u64 = 4 * 1024 * 1024;
/// Upper bounds matching `Workspace::settings` in `justless_core::workspace`.
const MAX_CONTEXT_BUDGET: usize = 64 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_ADAPTIVE_CAP_BYTES: usize = 256 * 1024 * 1024;
const MAX_READ_OUTLINE_LINES: u64 = 10_000_000;
/// Maximum observation `.json` files spot-checked for JSON boundary corruption.
const SCANNED_OBSERVATIONS: usize = 256;
/// Binary header constants matching `justless_graph::index::binary` (`JLIX` + u64
/// checksum + u32 format version + u32 cache schema version + u64 fast section len).
const INDEX_BIN_MAGIC: &[u8; 4] = b"JLIX";
const INDEX_BIN_FORMAT_VERSION: u32 = 4;
const INDEX_BIN_HEADER_BYTES: usize = 28;
/// Lookup store header constants matching `justless_graph::lookup::store`
/// (`JLM1` + u32 lookup version + u32 index schema version + three u64 segment
/// generations + u32 file count; minimum valid manifest also holds u32 run count).
const LOOKUP_MANIFEST_MAGIC: &[u8; 4] = b"JLM1";
use justless_graph::lookup::LOOKUP_VERSION;
const LOOKUP_MANIFEST_HEADER_BYTES: usize = 40;
const LOOKUP_MANIFEST_MIN_BYTES: u64 = 44;
/// Lookup segment header constants matching `justless_graph::lookup::segment`
/// (`JLS1` + u32 lookup version + 3×u32 counts + 6×u64 section offsets + 5×u64 sums).
const LOOKUP_SEGMENT_MAGIC: &[u8; 4] = b"JLS1";
const LOOKUP_SEGMENT_HEADER_BYTES: usize = 108;
const LOOKUP_SEGMENT_ROW_BYTES: u64 = 38;
const LOOKUP_SEGMENT_ENTRY_BYTES: u64 = 22;
/// Prefix bytes read from legacy `.justless/index.json` to inspect its schema version.
const INDEX_JSON_HEADER_SCAN: u64 = 512;
/// Directories in `.justless/` that Justless creates files in.
const STATE_DIRECTORIES: &[&str] = &[
    "",
    "runs",
    "observations",
    "tool-uses",
    "proxy",
    "baselines",
    "sessions",
    "seen",
    "lookup",
    "agy-reads",
    "cursor-reads",
    "gemini-reads",
    "windsurf-reads",
    "kiro-reads",
];
/// The lock files `lock_state` opens in `.justless/`.
const LOCK_FILES: &[&str] = &[
    "activity.lock",
    "capture.lock",
    "edit.lock",
    "index.lock",
    "lookup.lock",
    "setup.lock",
    "proxy/ledger.lock",
    "proxy/conversations.lock",
];
/// Executable suffixes tried for a program name on PATH.
const SUFFIXES: &[&str] = if cfg!(windows) {
    &[".exe", ".cmd", ".bat"]
} else {
    &[""]
};

pub fn run(workspace: &Workspace, matches: &ArgMatches, explicit_root: bool) -> Result<i32> {
    let here = std::env::current_dir()
        .and_then(|directory| directory.canonicalize())
        .ok();
    let doctor = Doctor {
        workspace,
        explicit_root,
        at_root: here.as_deref() == Some(workspace.root.as_path()),
    };
    let report = doctor.report(here.as_deref());
    let json = matches.is_present("json");
    if !matches.is_present("fix") {
        if json {
            println!("{}", serde_json::to_string_pretty(&doctor.json(&report))?);
        } else {
            print!("{}", doctor.text(&report));
        }
        return Ok(i32::from(report.count(Status::Fail) > 0));
    }
    let (applied, skipped) = doctor.repair(&report);
    let after = doctor.report(here.as_deref());
    if json {
        let mut value = doctor.json(&after);
        value["applied"] = applied.iter().map(Applied::json).collect();
        value["skipped"] = skipped.iter().map(Skipped::json).collect();
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        let mut out = String::new();
        for applied in &applied {
            let _ = writeln!(out, "Applied: {}", applied.command);
            if !applied.files.is_empty() {
                let _ = writeln!(out, "  updated {}", applied.files.join(", "));
            }
        }
        for skipped in &skipped {
            let _ = writeln!(out, "Not applied: {} ({})", skipped.fix, skipped.reason);
        }
        if applied.is_empty() && skipped.is_empty() {
            out.push_str("Nothing to fix.\n");
        }
        out.push('\n');
        out.push_str(&doctor.text(&after));
        print!("{out}");
    }
    Ok(i32::from(after.count(Status::Fail) > 0))
}

/// A fix `doctor --fix` ran: the `init` command it stands for, and the files it
/// wrote, relative to the root.
struct Applied {
    command: String,
    agents: Vec<&'static str>,
    hooks: bool,
    files: Vec<String>,
}

impl Applied {
    fn json(&self) -> Value {
        json!({
            "command": self.command,
            "agents": self.agents,
            "hooks": self.hooks,
            "files": self.files,
        })
    }
}

/// A fix `doctor --fix` left for the user, and why.
struct Skipped {
    fix: String,
    manual: bool,
    reason: String,
}

impl Skipped {
    fn json(&self) -> Value {
        let key = if self.manual { "manual" } else { "command" };
        json!({ key: self.fix, "reason": self.reason })
    }
}

/// The user's own client configuration folders, which `doctor --fix` never
/// writes in: `~/.claude`, `~/.codex` and `~/.gemini`, the folders
/// `CLAUDE_CONFIG_DIR`, `CODEX_HOME` and `GEMINI_CLI_HOME` name instead, the one
/// `GEMINI_CONFIG_DIR` names, where an earlier `init --global` wrote Gemini CLI's
/// hooks, and the folder of each client `init --global` sets up, such as `~/.cursor`.
fn user_config_dirs() -> Vec<PathBuf> {
    let variable = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let mut dirs = Vec::new();
    if let Some(home) = variable(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
        let home = PathBuf::from(home);
        dirs.extend([".claude", ".codex", ".gemini", ".kiro"].map(|folder| home.join(folder)));
    }
    dirs.extend(
        [
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "GEMINI_CONFIG_DIR",
            "KIRO_HOME",
        ]
        .iter()
        .filter_map(|name| variable(name).map(PathBuf::from)),
    );
    if let Some(gemini) = variable("GEMINI_CLI_HOME") {
        dirs.push(PathBuf::from(gemini).join(".gemini"));
    }
    dirs.extend(
        justless_hooks::global::CLIENTS
            .into_iter()
            .filter_map(justless_hooks::global::config_dir),
    );
    dirs
}

/// Whether `path`, or the nearest folder above it that exists, is in one of
/// `dirs`, as written or after links are resolved.
fn inside_any(path: &Path, dirs: &[PathBuf]) -> bool {
    let resolved = justless_core::workspace::existing_dir(path);
    dirs.iter().any(|dir| {
        path.starts_with(dir)
            || dir.canonicalize().is_ok_and(|dir| {
                resolved
                    .as_ref()
                    .is_some_and(|resolved| resolved.starts_with(&dir))
            })
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Ok,
    Info,
    Warn,
    Fail,
}

impl Status {
    fn symbol(self) -> &'static str {
        match self {
            Self::Ok => "✓",
            Self::Info => "·",
            Self::Warn => "!",
            Self::Fail => "✗",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

enum Fix {
    /// `justless init` for these agents, with or without `--hooks`, which doctor
    /// has planned as `init` plans it and found to run.
    Init {
        agents: Vec<&'static str>,
        hooks: bool,
    },
    /// A shell command to run from the directory doctor ran in.
    Command(String),
    /// An edit to make by hand.
    Manual(String),
}

struct Check {
    status: Status,
    message: String,
    fix: Option<Fix>,
}

impl Check {
    fn new(status: Status, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            fix: None,
        }
    }

    fn ok(message: impl Into<String>) -> Self {
        Self::new(Status::Ok, message)
    }

    fn info(message: impl Into<String>) -> Self {
        Self::new(Status::Info, message)
    }

    fn warn(message: impl Into<String>) -> Self {
        Self::new(Status::Warn, message)
    }

    fn fail(message: impl Into<String>) -> Self {
        Self::new(Status::Fail, message)
    }

    fn fix(mut self, fix: Fix) -> Self {
        self.fix = Some(fix);
        self
    }

    fn cmd_fix(self, command: impl Into<String>) -> Self {
        self.fix(Fix::Command(command.into()))
    }

    fn manual_fix(self, text: impl Into<String>) -> Self {
        self.fix(Fix::Manual(text.into()))
    }
}

struct Section {
    id: String,
    title: String,
    checks: Vec<Check>,
}

impl Section {
    fn new(id: &str, title: &str) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            checks: Vec::new(),
        }
    }

    fn push(&mut self, check: Check) {
        self.checks.push(check);
    }

    fn push_missing_clis(&mut self, missing: &[&str]) {
        if !missing.is_empty() {
            self.push(Check::info(format!(
                "Not found on PATH: {}",
                missing.join(", ")
            )));
        }
    }

    fn worst(&self) -> Option<Status> {
        self.checks.iter().map(|check| check.status).max()
    }
}

fn agent_has_hooks(name: &str) -> bool {
    Agent::parse(name).is_ok_and(Agent::has_hooks)
}

fn any_agent_hooks(names: &[&str]) -> bool {
    names.iter().any(|name| agent_has_hooks(name))
}

struct Report {
    /// Whether the directory is a project that doctor checked.
    project: bool,
    /// The project root, or the directory checked outside a project.
    place: PathBuf,
    /// Whether `JUSTLESS_DISABLE` currently disables every client hook.
    hooks_disabled: bool,
    /// Active `exclude_commands` from `.justless.toml`, when valid.
    exclude_commands: Vec<String>,
    sections: Vec<Section>,
    agents: Vec<Value>,
    facts: Option<Facts>,
}

impl Report {
    fn checks(&self) -> impl Iterator<Item = &Check> {
        self.sections.iter().flat_map(|section| &section.checks)
    }

    fn count(&self, status: Status) -> usize {
        self.checks().filter(|check| check.status == status).count()
    }
}

/// How doctor names and finds each agent.
struct Profile {
    name: &'static str,
    agent: Agent,
    label: &'static str,
    /// Commands `install.sh` detects the client by.
    programs: &'static [&'static str],
    /// What a user may still have to do before the client runs project hooks.
    trust: &'static str,
}

const PROFILE_META: &[(&str, &str, &[&str], &str)] = &[
    ("claude", "Claude Code", &["claude"], ""),
    (
        "codex",
        "Codex",
        &["codex"],
        " In Codex, review and trust the project hooks with /hooks first.",
    ),
    // The Cursor CLI's `agent` command is too generic to detect.
    (
        "cursor",
        "Cursor",
        &["cursor", "cursor-agent"],
        " Cursor runs project hooks only in a trusted workspace.",
    ),
    (
        "gemini",
        "Gemini CLI",
        &["gemini"],
        " Gemini CLI asks before it runs a new or changed project hook.",
    ),
    ("copilot", "GitHub Copilot CLI", &["copilot"], ""),
    ("opencode", "OpenCode", &["opencode"], ""),
    ("agy", "Antigravity CLI", &["agy"], ""),
    ("windsurf", "Windsurf", &["windsurf"], ""),
    ("cline", "Cline", &[], ""),
    ("roo", "Roo Code", &[], ""),
    ("kiro", "Kiro", &["kiro", "kiro-cli"], ""),
    ("kilo", "Kilo Code", &["kilo"], ""),
];

fn profiles() -> Vec<Profile> {
    AGENTS
        .iter()
        .map(|&(name, agent)| {
            let &(_, label, programs, trust) = PROFILE_META
                .iter()
                .find(|(key, ..)| *key == name)
                .expect("known agent");
            Profile {
                name,
                agent,
                label,
                programs,
                trust,
            }
        })
        .collect()
}

impl Profile {
    /// The client's CLI line, such as `Claude Code: /usr/local/bin/claude`.
    fn found(&self, cli: &Path) -> String {
        format!("{}: {}", self.label, cli.display())
    }
}

/// What doctor found in one agent's hook file.
struct Hooks {
    /// The file has Justless entries, or a problem doctor reports.
    hooked: bool,
    /// Its handlers call justless by a path, which `init` does not recognize.
    by_path: bool,
    checks: Vec<Check>,
}

impl Hooks {
    fn none() -> Self {
        Self {
            hooked: false,
            by_path: false,
            checks: Vec::new(),
        }
    }

    fn problem(check: Check) -> Self {
        Self {
            hooked: true,
            by_path: false,
            checks: vec![check],
        }
    }
}

/// One agent's hooks and instructions.
struct AgentAudit<'p> {
    profile: &'p Profile,
    cli: Option<PathBuf>,
    /// The hook file has Justless entries, or a problem doctor reports, or the
    /// global hooks serve this project.
    hooked: bool,
    /// The user-level file whose global hooks serve this project, when the
    /// project's own hook file has none.
    global: Option<PathBuf>,
    /// The agent's own instructions file has a Justless section.
    instructed: bool,
    checks: Vec<Check>,
}

struct Doctor<'a> {
    workspace: &'a Workspace,
    explicit_root: bool,
    /// The shell that runs a fix command is at the project root.
    at_root: bool,
}

impl Doctor<'_> {
    fn report(&self, here: Option<&Path>) -> Report {
        self.report_with(here, justless_hooks::rewrite::disabled())
    }

    fn report_with(&self, here: Option<&Path>, hooks_disabled: bool) -> Report {
        let root = &self.workspace.root;
        let profiles = profiles();
        let clis: Vec<Option<PathBuf>> = profiles
            .iter()
            .map(|profile| {
                profile
                    .programs
                    .iter()
                    .find_map(|program| on_path(program).into_iter().next())
            })
            .collect();
        let mut sections = vec![self.binary(hooks_disabled)];
        let home = std::env::home_dir().and_then(|home| home.canonicalize().ok());
        let at_home = !self.explicit_root
            && (home.as_deref() == Some(root.as_path()) || root.parent().is_none());
        if at_home {
            return self.outside(sections, &profiles, &clis, true, hooks_disabled);
        }
        let installed = justless_hooks::global::installed();
        let mut audits: Vec<AgentAudit> = profiles
            .iter()
            .zip(&clis)
            .map(|(profile, cli)| self.audit_agent(profile, cli.clone(), &installed))
            .collect();
        // `AGENTS.md` serves several clients. Count it as Codex setup, the `init`
        // default, only when no other client that reads it has hooks.
        let shared = audits
            .iter()
            .any(|audit| audit.hooked && audit.profile.agent.instructions_name() == "AGENTS.md");
        for audit in &mut audits {
            if audit.profile.agent == Agent::Codex && shared && !audit.hooked {
                audit.instructed = false;
            }
        }
        let mcp = self.audit_mcp();
        let set_up = audits.iter().any(|audit| audit.hooked || audit.instructed) || !mcp.is_empty();
        // The files `Workspace` finds a project root by, so a project gets the same
        // report from its root as from its subdirectories.
        let marked = [".git", ".justless", ".justless.toml"]
            .iter()
            .any(|name| fs::symlink_metadata(root.join(name)).is_ok())
            || PROJECT_MARKERS.iter().any(|name| root.join(name).is_file());
        if !self.explicit_root && !set_up && !marked && here == Some(root.as_path()) {
            return self.outside(sections, &profiles, &clis, false, hooks_disabled);
        }
        let facts = Facts::collect(&self.workspace.state);
        let mut others = Section::new("agents", if set_up { "Other agents" } else { "Agents" });
        let mut missing = Vec::new();
        let mut agents_json = Vec::new();
        // The agents the setup command names, without those whose files `init`
        // cannot read: one of them would stop the whole run.
        let found_in_project = project_detected(root, &profiles, &clis);
        let candidates = if set_up {
            Vec::new()
        } else if found_in_project.is_empty() {
            vec!["claude"]
        } else {
            found_in_project.clone()
        };
        let ready: Vec<&'static str> = candidates
            .iter()
            .copied()
            .filter(|name| self.setup_error(&[name], agent_has_hooks(name)).is_none())
            .collect();
        for audit in audits {
            let profile = audit.profile;
            let set = audit.hooked || audit.instructed;
            let mut status = None;
            if set {
                let mut section = Section::new(profile.name, profile.label);
                if !profile.programs.is_empty() {
                    section.push(match &audit.cli {
                        Some(cli) => Check::ok(format!("CLI: {}", cli.display())),
                        None => Check::warn(format!(
                            "CLI not found on PATH (looked for {}). That is fine if you start {} another way, such as from its editor.",
                            profile.programs.join(", "),
                            profile.label
                        )),
                    });
                }
                if !audit.hooked {
                    section.push(if profile.agent.has_hooks() {
                        let impact = if matches!(profile.agent, Agent::Windsurf | Agent::Kiro) {
                            "its Justless hooks are not active"
                        } else {
                            "its commands are not routed"
                        };
                        Check::warn(format!(
                            "Hooks: none in {}, so {} gets the instructions but {impact}",
                            profile.agent.hook_file().display(),
                            profile.label
                        ))
                        .fix(self.init_fix(profile.name, true))
                    } else {
                        Check::info(format!(
                            "Hooks: {} has no shell hook integration; Justless configures project rules and MCP",
                            profile.label
                        ))
                    });
                }
                section.checks.extend(audit.checks);
                // Claude Code's permission rules decide what its command hook routes.
                let rules = (profile.agent == Agent::Claude).then(|| {
                    claude_permissions::load(&claude_permissions::Sources::locate(root, root))
                });
                if audit.hooked {
                    section
                        .checks
                        .extend(routing_note(profile, &facts, rules.as_ref()));
                }
                if let Some(rules) = &rules {
                    section.checks.extend(self.claude_permission_checks(rules));
                }
                if profile.agent == Agent::Claude {
                    section.push(self.claude_statusline_check());
                }
                status = section.worst();
                sections.push(section);
            } else if let Some(cli) = &audit.cli {
                let hooks = profile.agent.has_hooks();
                others.push(if set_up {
                    Check::warn(format!(
                        "{} is on PATH ({}) but not set up here",
                        profile.label,
                        cli.display()
                    ))
                    .fix(self.init_fix(profile.name, hooks))
                } else if candidates.contains(&profile.name) && !ready.contains(&profile.name) {
                    Check::warn(format!(
                        "{}, but setup cannot write its files here, so the setup command leaves it out",
                        profile.found(cli)
                    ))
                    .fix(self.init_fix(profile.name, hooks))
                } else {
                    Check::ok(profile.found(cli))
                });
            } else if !profile.programs.is_empty() {
                missing.push(profile.label);
            }
            agents_json.push(json!({
                "agent": profile.name,
                "label": profile.label,
                "cli": audit.cli.as_ref().map(|cli| cli.display().to_string()),
                "set_up": set,
                "hooks": audit.hooked,
                "hook_file": profile
                    .agent
                    .has_hooks()
                    .then(|| profile.agent.hook_file().display().to_string()),
                "global_hook_file": audit.global.as_ref().map(|file| file.display().to_string()),
                "instructions_file": profile.agent.instructions_for(root),
                "status": status.map(Status::name),
            }));
        }
        others.push_missing_clis(&missing);
        if !set_up {
            let mut message = String::from(
                "Justless is not set up in this project: no agent hooks, instructions or MCP entries",
            );
            if found_in_project.is_empty() {
                message.push_str(
                    ". Replace claude in the fix with your agent: codex, cursor, gemini, copilot, opencode, agy, windsurf, cline, roo, kiro or kilo",
                );
            }
            let fix = match candidates.as_slice() {
                _ if !ready.is_empty() => Fix::Init {
                    agents: ready.clone(),
                    hooks: any_agent_hooks(&ready),
                },
                [only] => self.init_fix(only, agent_has_hooks(only)),
                _ => Fix::Manual(format!(
                    "Fix what stops setup for each agent above, then run `{}`",
                    self.init(&candidates, any_agent_hooks(&candidates))
                )),
            };
            others.push(Check::fail(message).fix(fix));
        }
        sections.push(others);
        sections.push(machine_section(Some(self.workspace)));
        if !mcp.is_empty() {
            let mut section = Section::new("mcp", "MCP servers");
            section.checks = mcp;
            sections.push(section);
        }
        let project_audit = audit_project_settings(&root.join(".justless.toml"));
        let exclude_commands = match &project_audit {
            ProjectSettingsAudit::Loaded {
                settings,
                settings_error: None,
                ..
            } => settings.exclude_commands.clone(),
            _ => Vec::new(),
        };
        let mut state = Section::new("state", "State (.justless/)");
        state.checks = self.state_checks_with_audits(
            &facts,
            &project_audit,
            &audit_user_filters(user_filters_path().as_deref()),
        );
        sections.push(state);
        Report {
            project: true,
            place: root.clone(),
            hooks_disabled,
            exclude_commands,
            sections,
            agents: agents_json,
            facts: Some(facts),
        }
    }

    /// The report outside a project: the binary, the agents on PATH and how to set up.
    fn outside(
        &self,
        mut sections: Vec<Section>,
        profiles: &[Profile],
        clis: &[Option<PathBuf>],
        at_home: bool,
        hooks_disabled: bool,
    ) -> Report {
        let place = if at_home {
            self.workspace.root.clone()
        } else {
            self.workspace.cwd.clone()
        };
        let mut agents = Section::new("agents", "Agents on PATH");
        let mut missing = Vec::new();
        let mut agents_json = Vec::new();
        for (profile, cli) in profiles.iter().zip(clis) {
            match cli {
                Some(cli) => agents.push(Check::ok(profile.found(cli))),
                None if !profile.programs.is_empty() => missing.push(profile.label),
                None => {}
            }
            agents_json.push(json!({
                "agent": profile.name,
                "label": profile.label,
                "cli": cli.as_ref().map(|cli| cli.display().to_string()),
                "set_up": false,
            }));
        }
        agents.push_missing_clis(&missing);
        sections.push(agents);
        let detected = detected(profiles, clis);
        let names = if detected.is_empty() {
            vec!["claude"]
        } else {
            detected
        };
        let mut project = Section::new("project", "Project");
        project.push(Check::info(if !at_home {
            format!(
                "{} has no Justless setup, and neither it nor a parent directory has .git, .justless/ or a project file such as Cargo.toml or package.json.",
                place.display()
            )
        } else if place.parent().is_none() {
            format!(
                "{} is the filesystem root, not a project. Justless sets up hooks per project.",
                place.display()
            )
        } else {
            format!(
                "{} is your home directory. Justless sets up hooks per project, and only `justless init --global` adds user-level hooks, which leave the home directory alone.",
                place.display()
            )
        }));
        project.push(Check::info(
            "Inside a project, doctor also checks each agent's hooks and instructions against what `justless init` writes, MCP entries and the .justless/ archive.",
        ));
        if at_home {
            project.push(Check::info(format!(
                "To set up a project, run this in its folder: {}",
                self.init(&names, any_agent_hooks(&names))
            )));
        } else {
            // Name only the agents whose files `init` can read here.
            let mut ready = Vec::new();
            for name in names {
                match self.setup_error(&[name], agent_has_hooks(name)) {
                    None => ready.push(name),
                    Some(error) => project.push(Check::info(format!(
                        "Setup for {name} cannot run in this folder: {error}"
                    ))),
                }
            }
            if !ready.is_empty() {
                project.push(Check::info(format!(
                    "If this folder is your project, set it up with: {}",
                    self.init(&ready, any_agent_hooks(&ready))
                )));
            }
        }
        sections.push(project);
        sections.push(machine_section(None));
        Report {
            project: false,
            place,
            hooks_disabled,
            exclude_commands: Vec::new(),
            sections,
            agents: agents_json,
            facts: None,
        }
    }

    /// `justless` with this run's `--root`, so a fix applies to the same project.
    fn justless(&self) -> String {
        if self.explicit_root {
            format!("justless --root {}", quote(&self.workspace.root))
        } else {
            "justless".into()
        }
    }

    fn init(&self, agents: &[&str], hooks: bool) -> String {
        let mut command = format!("{} init", self.justless());
        if hooks {
            command.push_str(" --hooks");
        }
        for agent in agents {
            command.push_str(" --agent ");
            command.push_str(agent);
        }
        command
    }

    fn fix_text(&self, fix: &Fix) -> String {
        match fix {
            Fix::Init { agents, hooks } => self.init(agents, *hooks),
            Fix::Command(text) | Fix::Manual(text) => text.clone(),
        }
    }

    /// Why `init` for `names` would stop before writing anything, with project
    /// paths shown relative to the root. Plans the run as `init` does.
    fn setup_error(&self, names: &[&str], hooks: bool) -> Option<String> {
        let agents: Vec<Agent> = names
            .iter()
            .filter_map(|name| Agent::parse(name).ok())
            .collect();
        let error = agents::setup_error(self.workspace, &agents, hooks)?;
        Some(self.relative(&format!("{error:#}")))
    }

    fn relative(&self, text: &str) -> String {
        text.replace(&format!("{}/", self.workspace.root.display()), "")
    }

    /// The `init` fix for one agent. When setup would stop on one of the
    /// project's files, an edit by hand that names it and then runs `init`.
    fn init_fix(&self, name: &'static str, hooks: bool) -> Fix {
        let Some(error) = self.setup_error(&[name], hooks) else {
            return Fix::Init {
                agents: vec![name],
                hooks,
            };
        };
        let init = self.init(&[name], hooks);
        // Name the hook file only when it, and not an instructions file, stops setup.
        let blocker = Agent::parse(name)
            .ok()
            .filter(|_| hooks && self.setup_error(&[name], false).is_none())
            .and_then(|agent| self.hook_blocker(agent));
        Fix::Manual(match blocker {
            Some(blocker) => format!("{blocker}, then run `{init}`"),
            None => format!("Setup stops with \"{error}\". Fix that, then run `{init}`"),
        })
    }

    /// What stops `init --hooks` from writing `agent`'s hook file, as the edit
    /// that clears it, when doctor can tell.
    fn hook_blocker(&self, agent: Agent) -> Option<String> {
        if !agent.has_hooks() {
            return None;
        }
        let root = &self.workspace.root;
        let relative = agent.hook_file();
        // Setup writes hooks only into real directories, not through links.
        let mut directory = PathBuf::new();
        for part in relative.parent()?.components() {
            directory.push(part);
            let metadata = fs::symlink_metadata(root.join(&directory)).ok()?;
            if metadata.file_type().is_symlink() {
                return Some(format!(
                    "Replace the {} link with a directory holding the same files (setup does not write through links)",
                    directory.display()
                ));
            }
            if !metadata.is_dir() {
                return Some(format!(
                    "Move the file {} aside, since setup keeps hooks in a directory there",
                    directory.display()
                ));
            }
        }
        let file = relative.display();
        let metadata = fs::symlink_metadata(root.join(&relative)).ok()?;
        if !metadata.is_file() {
            return Some(format!("Make {file} a regular file rather than a link"));
        }
        let text =
            justless_core::text::read_regular_to_string_nofollow(&root.join(&relative)).ok()?;
        if agent == Agent::OpenCode || serde_json::from_str::<Value>(&text).is_ok() {
            return None;
        }
        let commented = text.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("//") || line.starts_with("/*")
        });
        Some(if commented {
            format!("Remove the comments from {file}, which setup reads as plain JSON")
        } else {
            format!(
                "Fix the JSON in {file}, which setup reads as plain JSON without comments or trailing commas"
            )
        })
    }

    /// A project path as one shell word for a fix command.
    fn shell_path(&self, relative: &str) -> String {
        if self.at_root {
            relative.to_owned()
        } else {
            quote(&self.workspace.root.join(relative))
        }
    }

    fn binary(&self, hooks_disabled: bool) -> Section {
        let mut section = Section::new("binary", "Binary");
        let exe = std::env::current_exe().ok();
        let canonical = exe.as_ref().and_then(|exe| exe.canonicalize().ok());
        section.push(Check::ok(match &exe {
            Some(exe) => format!("justless {VERSION} at {}", exe.display()),
            None => format!("justless {VERSION}"),
        }));
        if hooks_disabled {
            section.push(
                Check::warn(format!(
                    "Hooks are currently disabled because {} is set in the environment; every client hook leaves commands and tool calls unchanged",
                    justless_hooks::rewrite::DISABLE
                ))
                .manual_fix(format!("unset {}", justless_hooks::rewrite::DISABLE)),
            );
        }
        if cfg!(windows) {
            section.push(Check::warn(
                "On Windows the command hooks pass every command through unchanged. Run commands as `justless run -- COMMAND`, or use the MCP tools.",
            ));
        }
        // Putting the directory this binary was started from first on PATH makes
        // `justless` resolve to it, whichever other copies exist.
        let directory = exe
            .as_deref()
            .and_then(Path::parent)
            .map(quote)
            .unwrap_or_else(|| "DIR".into());
        // Kept free of comments, which interactive zsh would pass to `export`.
        let use_this = format!("export PATH={directory}:\"$PATH\"");
        let found = on_path("justless");
        let same = found
            .first()
            .is_some_and(|first| same_file(first, canonical.as_deref()));
        // What the copy hooks run reports, unless it is this binary.
        let reported = found
            .first()
            .filter(|_| !same)
            .map(|first| version_of(first));
        section.push(match found.first() {
            None => Check::fail(
                "`justless` is not on PATH. Hooks and MCP entries call it by name, so they cannot start. Add the fix line to your shell profile too, so new agent sessions see it.",
            )
            .cmd_fix(use_this),
            Some(_) if same => Check::ok("`justless` on PATH is this binary"),
            Some(first) => match reported.clone().flatten() {
                Some((version, _)) if version == VERSION => Check::warn(format!(
                    "`justless` on PATH is {}, another copy of {VERSION}. Hooks run that copy. To use this one, put its directory first on PATH here and in your shell profile.",
                    first.display()
                ))
                .cmd_fix(use_this),
                Some((version, _)) => Check::fail(format!(
                    "`justless` on PATH is {} at version {version}, but this binary is {VERSION}. Hooks run {version}, and doctor checks them against what {VERSION} writes. Put this binary's directory first on PATH here and in your shell profile, or install {VERSION} over that copy.",
                    first.display()
                ))
                .cmd_fix(use_this),
                None => Check::fail(format!(
                    "`justless` on PATH ({}) did not report its version",
                    first.display()
                ))
                .cmd_fix(use_this),
            },
        });
        if found.len() > 1 {
            // Listed only: a shadowed copy may be another install's, such as one
            // that `cargo install` or a package manager owns.
            let others: Vec<String> = found[1..]
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            section.push(Check::warn(format!(
                "{} copies of justless are on PATH. Hooks run the first, {}, and the others are shadowed: {}. Remove a copy you no longer use with the tool that installed it, such as `cargo uninstall justless`.",
                found.len(),
                found[0].display(),
                others.join(", ")
            )));
        }
        if let Some(first) = found.first() {
            let revision = if same {
                Some(REVISION.to_owned()).filter(|revision| !revision.is_empty())
            } else {
                reported.flatten().and_then(|(_, revision)| revision)
            };
            section
                .checks
                .extend(self.checkout_build(first, revision.as_deref()));
        }
        section
    }

    /// In a Justless checkout, whether the `justless` that hooks run was built
    /// from its HEAD: by the revision the copy reports, or else by whether the
    /// file is older than the last commit. One `git log` reads HEAD.
    fn checkout_build(&self, copy: &Path, revision: Option<&str>) -> Option<Check> {
        let root = &self.workspace.root;
        let manifest: toml_edit::DocumentMut =
            justless_core::text::read_regular_to_string(&root.join("Cargo.toml"))
                .ok()?
                .parse()
                .ok()?;
        if manifest.get("package")?.get("name")?.as_str()? != "justless" {
            return None;
        }
        let output = Process::new("git")
            .args(["log", "-1", "--format=%H %ct"])
            .current_dir(root)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let line = String::from_utf8(output.stdout).ok()?;
        let (head, time) = line.trim().split_once(' ')?;
        let committed = time.parse::<u64>().ok()?.saturating_mul(1000);
        let short = |id: &str| id.get(..12).unwrap_or(id).to_owned();
        let problem = match revision {
            Some(revision) if revision == head => {
                return Some(Check::ok(format!(
                    "`justless` on PATH was built from this checkout's HEAD commit, {}. Uncommitted changes are not compared.",
                    short(head)
                )));
            }
            Some(revision) => format!(
                "`justless` on PATH ({}) was built from {}, but this checkout's HEAD is {}.",
                copy.display(),
                short(revision),
                short(head)
            ),
            None => {
                let modified = millis(fs::metadata(copy).ok()?.modified().ok()?);
                if modified >= committed {
                    return None;
                }
                format!(
                    "`justless` on PATH ({}) reports no build revision and was built {}, before this checkout's last commit {}.",
                    copy.display(),
                    ago(modified),
                    ago(committed)
                )
            }
        };
        let message = format!(
            "{problem} Hooks run that copy, so changes since then do not run in agent sessions."
        );
        let install = format!(
            "cargo install --path {} --locked --force",
            if self.at_root {
                ".".into()
            } else {
                quote(root)
            }
        );
        // `cargo install` replaces the copy only where Cargo installs binaries.
        let cargo_bin = std::env::var_os("CARGO_INSTALL_ROOT")
            .or_else(|| std::env::var_os("CARGO_HOME"))
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")))
            .map(|base| base.join("bin"));
        let installs_there = copy
            .parent()
            .zip(cargo_bin)
            .is_some_and(|(directory, bin)| {
                same_file(directory, bin.canonicalize().ok().as_deref())
            });
        Some(if installs_there {
            Check::warn(message).cmd_fix(install)
        } else {
            Check::warn(message).manual_fix(format!(
                "reinstall {} from this checkout with the tool that installed it, or put Cargo's bin directory first on PATH and run `{install}`",
                copy.display()
            ))
        })
    }

    fn audit_agent<'p>(
        &self,
        profile: &'p Profile,
        cli: Option<PathBuf>,
        installed: &[justless_hooks::global::Installed],
    ) -> AgentAudit<'p> {
        let hooks = self.audit_hooks(profile);
        // Global hooks count as this client's hooks where they serve the project,
        // judged as they judge each call. They write no instructions.
        let workspace = self.workspace;
        let global = installed
            .iter()
            .find(|global| global.agent == profile.agent && global.global > 0)
            .filter(|_| {
                !hooks.hooked
                    && justless_hooks::global::skip(profile.agent, None, &workspace.cwd, workspace)
                        .is_none()
            })
            .map(|global| global.file.clone());
        // Offer `init --hooks` for the instructions only where it runs and adds no
        // second copy of hooks that call justless by path. Where only the global
        // hooks serve the project, plain `init` adds the instructions, and the
        // global hooks go on serving it.
        let rerun =
            hooks.hooked && !hooks.by_path && self.setup_error(&[profile.name], true).is_none();
        let (block, instructions) = self.audit_instructions(profile, rerun);
        let hooked = hooks.hooked || global.is_some();
        // Without hooks, a section in a file only this client reads still shows setup.
        let instructed = !hooked
            && block
            && matches!(
                profile.agent,
                Agent::Claude
                    | Agent::Gemini
                    | Agent::Codex
                    | Agent::Windsurf
                    | Agent::Cline
                    | Agent::Roo
                    | Agent::Kiro
                    | Agent::Kilo
            );
        let mut checks = hooks.checks;
        if let Some(file) = &global {
            checks.push(Check::ok(format!(
                "Hooks: the global {} hooks in {} serve this project. They come from the user-level settings, so {} has none",
                profile.label,
                file.display(),
                profile.agent.hook_file().display()
            )));
        }
        if hooked || instructed {
            checks.extend(instructions);
        }
        AgentAudit {
            profile,
            cli,
            hooked,
            global,
            instructed,
            checks,
        }
    }

    /// Claude Code settings files the command hook cannot use, which stop it from
    /// rewriting any command, and allow rules, such as `Bash(justless run *)` saved
    /// by "Yes, and don't ask again" on a routed command, that let the agent run any
    /// command as `justless run -- COMMAND` without asking. The command hook does
    /// not need those: it approves a routed command when the rules allow the
    /// command itself.
    fn claude_permission_checks(&self, rules: &claude_permissions::Rules) -> Vec<Check> {
        let unusable = rules.broken().iter().map(|broken| {
            let file = self.relative(&broken.path.display().to_string());
            Check::warn(format!(
                "Permissions: cannot use Claude Code settings {file} ({}), so the command hook leaves every command as written, in every permission mode",
                broken.problem
            ))
            .manual_fix(if broken.path.is_dir() {
                format!("Make {file} readable by this user")
            } else if broken.path.is_relative() {
                // No variable locates the user settings file.
                "Set HOME, or CLAUDE_CONFIG_DIR, in the environment Claude Code and its hooks run in".into()
            } else {
                format!(
                    "Fix {file} so that it reads as a JSON object whose `permissions` lists hold strings, or remove it; `claude doctor` also names what Claude Code rejects"
                )
            })
        });
        let broad = rules.broad_justless_rules().into_iter().map(|(file, rule)| {
            let file = self.relative(&file.display().to_string());
            Check::warn(format!(
                "Permissions: {rule} in {file} lets the agent run any command without asking, as `justless run -- COMMAND`"
            ))
            .manual_fix(format!(
                "Remove {rule} from {file}, and allow the commands themselves instead, such as Bash(cargo test *); the command hook approves a routed command those rules allow"
            ))
        });
        unusable.chain(broad).collect()
    }

    /// Read-only check of Claude Code's `statusLine` setting across local,
    /// project and user settings files.
    fn claude_statusline_check(&self) -> Check {
        use justless_state::statusline::{Audit, COMMAND};
        match justless_state::statusline::audit(self.workspace) {
            Audit::Installed { label } => {
                Check::ok(format!("Status line: {label} runs `{COMMAND}`"))
            }
            Audit::Shadowed { label, shadowed } => {
                let extra = shadowed.map_or_else(String::new, |lower| {
                    format!(", shadowing `{COMMAND}` in {lower}")
                });
                Check::info(format!(
                    "Status line: {label} sets another statusLine{extra}; run `{} init --statusline` to see how to show both",
                    self.justless()
                ))
            }
            Audit::Unconfigured => Check::info(format!(
                "Status line: not configured (optional: run `{} init --statusline`)",
                self.justless()
            )),
            Audit::Unreadable { label, error } => Check::warn(format!(
                "Status line: cannot read {label} ({error}), so doctor cannot tell whether a status line is configured"
            )),
        }
    }

    /// The agent's hook file: whether it holds Justless entries, and its checks.
    fn audit_hooks(&self, profile: &Profile) -> Hooks {
        if !profile.agent.has_hooks() {
            return Hooks::none();
        }
        let relative = profile.agent.hook_file();
        let file = relative.display().to_string();
        let init_cmd = || self.init(&[profile.name], true);
        let init_fix = || self.init_fix(profile.name, true);
        let text =
            match justless_core::text::read_regular_to_string(&self.workspace.root.join(&relative))
            {
                Ok(text) => text,
                Err(error) if error.kind() == ErrorKind::NotFound => return Hooks::none(),
                Err(error) => {
                    return Hooks::problem(
                        Check::fail(format!("Hooks: cannot read {file}: {error}")).manual_fix(
                            format!("Make {file} a readable file, then run `{}`", init_cmd()),
                        ),
                    );
                }
            };
        let pending = agents::pending_hooks(self.workspace, profile.agent);
        if profile.agent == Agent::OpenCode {
            return Hooks::problem(match pending {
                Ok(None) => Check::ok(format!("Plugin: {file} is current")),
                Ok(Some(_)) => Check::fail(format!(
                    "Plugin: {file} is from another version of Justless"
                ))
                .fix(init_fix()),
                Err(error) => {
                    if !text.is_empty() && !text.starts_with("// Managed by Justless.") {
                        if let Some(blocker) = self.hook_blocker(Agent::OpenCode) {
                            Check::fail(format!(
                                "Plugin: setup cannot update {file}: {}",
                                self.relative(&format!("{error:#}"))
                            ))
                            .manual_fix(format!("{blocker}, then run `{}`", init_cmd()))
                        } else {
                            let path = self.shell_path(&file);
                            Check::fail(format!(
                                "Plugin: {file} is not managed by Justless, so setup will not replace it"
                            ))
                            .cmd_fix(format!("mv {path} {path}.bak && {}", init_cmd()))
                        }
                    } else {
                        Check::fail(format!(
                            "Plugin: setup cannot update {file}: {}",
                            self.relative(&format!("{error:#}"))
                        ))
                        .fix(init_fix())
                    }
                }
            });
        }
        let tag = format!("justless hook-{}", profile.name);
        let config: Value = match serde_json::from_str(&text) {
            Ok(config) => config,
            Err(error) if text.contains(&tag) => {
                // Setup would add a second copy of a hook that calls justless by path.
                let then = if text.contains(&format!("/{tag}")) {
                    String::new()
                } else {
                    format!(", then run `{}`", init_cmd())
                };
                return Hooks::problem(
                    Check::fail(format!("Hooks: {file} is not valid JSON ({error})")).manual_fix(
                        format!(
                            "Fix the JSON in {file}, which setup reads as plain JSON without comments or trailing commas{then}"
                        ),
                    ),
                );
            }
            Err(_) => return Hooks::none(),
        };
        let expected = agents::fresh_hooks(profile.agent)
            .ok()
            .and_then(|fresh| serde_json::from_str::<Value>(&fresh).ok())
            .and_then(|fresh| expected_hooks(&fresh));
        let Some((group, expected)) = expected else {
            return Hooks::problem(
                Check::fail(format!(
                    "Hooks: cannot work out the hooks setup writes to {file}"
                ))
                .manual_fix(
                    "Reinstall justless, since this build cannot produce its own hook file, and report a bug if a fresh install does the same",
                ),
            );
        };
        let disk = audit_config(profile.agent, &config, &group, &expected);
        if let Some(shape) = &disk.shape {
            if !text.contains(&tag) {
                return Hooks::none();
            }
            return Hooks::problem(
                Check::fail(format!("Hooks: in {file}, {shape}")).manual_fix(format!(
                    "Fix the structure of {file}, then run `{}`",
                    init_cmd()
                )),
            );
        }
        if disk.found == 0 && disk.unexpected.is_empty() {
            return Hooks::none();
        }
        let by_path = !disk.paths.is_empty();
        let mut problems = Vec::new();
        let mut notes = Vec::new();
        // Setup adds missing entries and leaves existing ones as they are, so audit
        // what it would write: a problem left there needs a fix by hand. Setup does
        // not see handlers that call justless by path, so it would copy them.
        let merged = match &pending {
            Ok(Some(contents)) if !by_path => serde_json::from_str::<Value>(contents)
                .ok()
                .map(|merged| audit_config(profile.agent, &merged, &group, &expected)),
            _ => None,
        };
        let after = merged.as_ref().unwrap_or(&disk);
        if !disk.missing.is_empty() {
            let modes = list(disk.missing.iter().map(|&index| expected[index].mode()));
            let hooks = plural_word(disk.missing.len(), "hook");
            let lacks = format!("Hooks: {file} lacks the {modes} {hooks}");
            problems.push(match &pending {
                _ if by_path => {
                    Check::fail(lacks).manual_fix(add_by_hand(&file, &group, &expected, &disk))
                }
                Ok(Some(_)) if after.missing.is_empty() => Check::fail(lacks).fix(init_fix()),
                Err(error) => Check::fail(format!(
                    "{lacks}, and setup cannot add {}: {}",
                    if disk.missing.len() == 1 {
                        "it"
                    } else {
                        "them"
                    },
                    self.relative(&format!("{error:#}"))
                ))
                .fix(init_fix()),
                _ => Check::fail(format!(
                    "{lacks}, which setup does not add over the entries it finds"
                ))
                .manual_fix(format!(
                    "Remove the Justless entries from {file}, then run `{}`",
                    init_cmd()
                )),
            });
        } else if !by_path {
            match &pending {
                Ok(Some(_)) => problems
                    .push(Check::fail(format!("Hooks: setup would update {file}")).fix(init_fix())),
                // Every hook is in place, so the hooks work, and only a later
                // `init --hooks` would stop.
                Err(error) => {
                    let then = format!("so a later `{}` can update it", init_cmd());
                    let fix = match self.hook_blocker(profile.agent) {
                        Some(blocker) => format!("{blocker}, {then}"),
                        None => format!("Fix what stops setup, {then}"),
                    };
                    notes.push(
                        Check::warn(format!(
                            "Hooks: setup cannot update {file}: {}",
                            self.relative(&format!("{error:#}"))
                        ))
                        .manual_fix(fix),
                    );
                }
                Ok(None) => {}
            }
        }
        if by_path {
            notes.push(Check::info(format!(
                "Hooks: {file} calls justless by its path, {}. Setup looks only for the bare `justless` command, so `init --hooks` would add a second copy of each hook. Update this file by hand.",
                disk.paths.join(", ")
            )));
            for path in &disk.paths {
                if let Some(program) = expand(path)
                    && !executable(&program)
                {
                    problems.push(
                        Check::fail(format!(
                            "Hooks: {file} runs {path}, which is not an executable file"
                        ))
                        .manual_fix(format!(
                            "In {file}, point the Justless hooks at an installed justless, such as {}",
                            std::env::current_exe()
                                .map_or_else(|_| "justless".into(), |exe| quote(&exe))
                        )),
                    );
                }
            }
        }
        if disk.disabled_group {
            problems.push(
                Check::warn(format!(
                    "Hooks: the \"{group}\" hook group in {file} sets \"enabled\": false, so {} will not run Justless hooks",
                    profile.label
                ))
                .manual_fix(format!(
                    "In {file}, remove \"enabled\": false from \"{group}\" (or set it to true)"
                )),
            );
        }
        problems.extend(disk.duplicates.iter().map(|(mode, event, count)| {
            Check::warn(format!(
                "Hooks: {file} defines the {mode} hook {count} times under {event}, so it may run more than once"
            ))
            .manual_fix(format!(
                "Remove the duplicate {mode} hook entries under {event} in {file}"
            ))
        }));
        problems.extend(after.drift.iter().map(|drift| drift.check(&file)));
        problems.extend(disk.unexpected.iter().map(|entry| {
            Check::warn(format!(
                "Hooks: {file} also runs {entry}, which setup does not write"
            ))
            .manual_fix(format!("Remove that hook from {file}"))
        }));
        if problems.is_empty() {
            let modes: Vec<&str> = expected.iter().map(Expected::mode).collect();
            let all = match expected.len() {
                1 => "its Justless hook".to_owned(),
                2 => "both Justless hooks".to_owned(),
                count => format!("all {count} Justless hooks"),
            };
            problems.push(Check::ok(format!(
                "Hooks: {file} has {all} ({})",
                modes.join(", ")
            )));
        }
        problems.extend(notes);
        Hooks {
            hooked: true,
            by_path,
            checks: problems,
        }
    }

    /// Whether the agent's own instructions file has a Justless section, and the
    /// check of the section the agent loads.
    fn audit_instructions(&self, profile: &Profile, hooks: bool) -> (bool, Vec<Check>) {
        let root = &self.workspace.root;
        let name = profile.agent.instructions_for(root);
        let path = root.join(name);
        let init = self.init(&[profile.name], hooks);
        // Setup skips a link that leaves the project.
        let editable =
            agents::instructions_target(root, &path).map_or(true, |target| target.is_some());
        let rewrite = || {
            if editable {
                self.init_fix(profile.name, hooks)
            } else {
                Fix::Manual(format!(
                    "{name} links outside the project, so setup skips it. Replace the link with a file, or update the Justless section in its target yourself"
                ))
            }
        };
        let text = match justless_core::text::read_regular_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return (
                    false,
                    vec![
                        Check::fail(format!("Instructions: {name} does not exist")).fix(rewrite()),
                    ],
                );
            }
            Err(error) => {
                return (
                    false,
                    vec![
                        Check::fail(format!("Instructions: cannot read {name}: {error}"))
                            .manual_fix(format!("Make {name} a readable file, then run `{init}`")),
                    ],
                );
            }
        };
        let state = block_state(&text);
        // Claude Code reads the block of the `AGENTS.md` that `CLAUDE.md` imports.
        let imported =
            profile.agent == Agent::Claude && agents::imported_instructions(root, false).is_some();
        let check = match state {
            Block::Current | Block::Stale if imported => Check::fail(format!(
                "Instructions: {name} has its own Justless block and imports AGENTS.md, which has one too, so Claude Code loads it twice"
            ))
            .fix(rewrite()),
            Block::Current => Check::ok(format!("Instructions: {name} has the current Justless block")),
            Block::Stale => {
                Check::fail(format!("Instructions: {name} has an older Justless block"))
                    .fix(rewrite())
            }
            Block::Broken(why) => Check::fail(format!("Instructions: {name} has {why}"))
                .manual_fix(format!(
                    "Remove the partial Justless section from {name}, then run `{init}`"
                )),
            Block::Absent => (profile.agent == Agent::Claude)
                .then(|| self.imported_block(name, &text))
                .flatten()
                .unwrap_or_else(|| {
                    Check::fail(format!("Instructions: {name} has no Justless block"))
                        .fix(rewrite())
                }),
        };
        (state != Block::Absent || imported, vec![check])
    }

    /// The check for a Justless section that `CLAUDE.md` brings in with an
    /// `@path` import line, which Claude Code expands when it loads the file.
    fn imported_block(&self, name: &str, text: &str) -> Option<Check> {
        let root = &self.workspace.root;
        for line in text.lines() {
            let Some(target) = line.trim().strip_prefix('@') else {
                continue;
            };
            if target.is_empty() || target.contains(char::is_whitespace) {
                continue;
            }
            let Ok(path) = root.join(target).canonicalize() else {
                continue;
            };
            if !path.starts_with(root) {
                continue;
            }
            let Ok(imported) = justless_core::text::read_regular_to_string(&path) else {
                continue;
            };
            // The client whose instructions file `init` writes there.
            let owner = match target {
                "AGENTS.md" => Some("codex"),
                "GEMINI.md" => Some("gemini"),
                _ => None,
            };
            return Some(match block_state(&imported) {
                Block::Absent => continue,
                Block::Current => Check::ok(format!(
                    "Instructions: {name} imports {target}, which has the current Justless block"
                )),
                Block::Stale => Check::fail(format!(
                    "Instructions: {name} imports {target}, which has an older Justless block"
                ))
                .fix(match owner {
                    Some(owner) => self.init_fix(owner, false),
                    None => Fix::Manual(format!(
                        "Update the Justless section in {target} to the one setup writes into AGENTS.md"
                    )),
                }),
                Block::Broken(why) => {
                    Check::fail(format!("Instructions: {name} imports {target}, which has {why}"))
                        .manual_fix(match owner {
                            Some(owner) => format!(
                                "Remove the partial Justless section from {target}, then run `{}`",
                                self.init(&[owner], false)
                            ),
                            None => format!(
                                "Replace the partial Justless section in {target} with the one setup writes into AGENTS.md"
                            ),
                        })
                }
            });
        }
        None
    }

    /// Checks for each MCP client config that lists a `justless` server.
    fn audit_mcp(&self) -> Vec<Check> {
        let mut checks = Vec::new();
        for client in Client::NAMES
            .iter()
            .filter_map(|name| Client::parse(name).ok())
        {
            let mut targets = Vec::new();
            if let Ok(path) = client.path(self.workspace) {
                let file = if client.is_global() {
                    path.display().to_string()
                } else {
                    client.file().to_owned()
                };
                targets.push((path, file));
            }
            if !client.is_global()
                && let Some(Ok(user_path)) = client.user_path()
                && !targets.iter().any(|(existing, _)| *existing == user_path)
            {
                let file = user_path.display().to_string();
                targets.push((user_path, file));
            }
            for (path, file) in targets {
                let Ok(text) = justless_core::text::read_regular_to_string(&path) else {
                    continue;
                };
                if !text.contains("justless") {
                    continue;
                }
                let label = client.label();
                let entry = match parse_mcp_entry(client, &text, label, &file) {
                    Ok(Some(entry)) => entry,
                    Ok(None) => continue,
                    Err(check) => {
                        checks.push(check);
                        continue;
                    }
                };
                let (command, args) = entry;
                let shown = std::iter::once(command.as_str())
                    .chain(args.iter().map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(" ");
                let want = strings(&client.server_entry()["args"]);
                let program = Path::new(&command);
                // `--root`, the one global option, may come before the subcommand.
                let mut rest = args.as_slice();
                while let Some(next) = match rest {
                    [flag, _, tail @ ..] if flag == "--root" => Some(tail),
                    [flag, tail @ ..] if flag.starts_with("--root=") => Some(tail),
                    _ => None,
                } {
                    rest = next;
                }
                let problem = if rest.first().map(String::as_str) != Some("mcp") {
                    Some((
                        "which does not start the MCP server",
                        "args",
                        Value::from(want),
                    ))
                } else if program.file_stem().is_none_or(|stem| stem != "justless") {
                    Some(("which is not justless", "command", json!("justless")))
                } else if program.is_absolute() && !program.is_file() {
                    Some(("and that file does not exist", "command", json!("justless")))
                } else {
                    None
                };
                checks.push(match problem {
                    Some((why, key, value)) => {
                        Check::fail(format!("{label}: {file} runs `{shown}`, {why}")).manual_fix(
                            format!("In {file}, set the justless server's {key} to {value}"),
                        )
                    }
                    None => Check::ok(format!("{label}: {file} runs `{shown}`")),
                });
            }
        }
        checks
    }

    #[cfg(test)]
    fn state_checks(&self, facts: &Facts) -> Vec<Check> {
        self.state_checks_with_user_filters(facts, user_filters_path().as_deref())
    }

    #[cfg(test)]
    fn state_checks_with_user_filters(
        &self,
        facts: &Facts,
        user_filters: Option<&Path>,
    ) -> Vec<Check> {
        let project_audit = audit_project_settings(&self.workspace.root.join(".justless.toml"));
        let user_audit = audit_user_filters(user_filters);
        self.state_checks_with_audits(facts, &project_audit, &user_audit)
    }

    fn state_checks_with_audits(
        &self,
        facts: &Facts,
        project_audit: &ProjectSettingsAudit,
        user_audit: &UserFiltersAudit,
    ) -> Vec<Check> {
        let root = &self.workspace.root;
        let state = &self.workspace.state;
        let directory = self.shell_path(".justless");
        let mut checks = Vec::new();
        let mut exists = true;
        let non_dir = |label: &str, target: &str, meta: &fs::Metadata, its: bool| {
            let kind = if meta.file_type().is_symlink() {
                "link"
            } else {
                "file"
            };
            let possessive = if its { "its " } else { "" };
            Check::fail(format!(
                "{label} is a {kind}, but Justless keeps {possessive}state in a directory there"
            ))
            .cmd_fix(format!("mv {target} {target}.bak"))
        };
        match fs::symlink_metadata(state) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                exists = false;
                checks.push(Check::info(
                    ".justless/ does not exist yet. The first routed command, query or `justless init` creates it.",
                ));
            }
            Err(error) => checks.push(
                Check::fail(format!("Cannot inspect .justless/: {error}")).manual_fix(format!(
                    "Give your user access to {} and its .justless/ directory; `ls -ld {}` shows their owners and modes",
                    root.display(),
                    self.shell_path(".")
                )),
            ),
            Ok(metadata) if !metadata.is_dir() => {
                checks.push(non_dir(".justless", &directory, &metadata, true));
            }
            Ok(metadata) => {
                let before = checks.len();
                let broken_dir = STATE_DIRECTORIES
                    .iter()
                    .filter(|name| !name.is_empty())
                    .map(|name| state.join(name))
                    .find_map(|path| match fs::symlink_metadata(&path) {
                        Ok(meta) if !meta.is_dir() => Some((path, meta)),
                        _ => None,
                    });
                if let Some((path, meta)) = broken_dir {
                    let shown = path.strip_prefix(root).unwrap_or(&path).display().to_string();
                    let target = self.shell_path(&shown);
                    checks.push(non_dir(&shown, &target, &meta, false));
                }
                // State files are replaced by a rename, so only their directories
                // need write access. Lock files are opened for reading and writing.
                let locked = STATE_DIRECTORIES
                    .iter()
                    .map(|name| (state.join(name), true))
                    .chain(LOCK_FILES.iter().map(|name| (state.join(name), false)))
                    .find(|(path, is_dir)| {
                        fs::symlink_metadata(path)
                            .is_ok_and(|meta| (!*is_dir || meta.is_dir()) && !writable(path))
                    });
                if let Some((path, directory_entry)) = locked {
                    let shown = path.strip_prefix(root).unwrap_or(&path).display();
                    let fix = if cfg!(unix) && foreign(&path, root) {
                        format!("sudo chown -R \"$(id -un)\" {directory}")
                    } else {
                        format!("chmod -R u+rwX {directory}")
                    };
                    let message = if directory_entry {
                        format!("{shown} is not writable, so runs and the index cannot be saved")
                    } else {
                        format!(
                            "{shown} cannot be opened for reading and writing, so commands that take this lock fail"
                        )
                    };
                    checks.push(Check::fail(message).cmd_fix(fix));
                }
                if shared(&metadata) {
                    checks.push(
                        Check::warn(
                            ".justless/ is readable by other users, and captured output can include secrets",
                        )
                        .cmd_fix(format!("chmod 700 {directory}")),
                    );
                }
                if !state.join(".gitignore").is_file() {
                    checks.push(
                        Check::warn(
                            ".justless/ has no .gitignore of its own, so Git can see archived output",
                        )
                        .cmd_fix(format!("printf '*\\n' > {directory}/.gitignore")),
                    );
                }
                if checks.len() == before {
                    checks.push(Check::ok(if cfg!(unix) {
                        ".justless/ is writable, private and has its own .gitignore"
                    } else {
                        ".justless/ is writable and has its own .gitignore"
                    }));
                }
            }
        }
        if exists {
            checks.push(match facts.index_bytes {
                Some(bytes) => {
                    let kind = match facts.index_format {
                        Some("index.bin") => " (index.bin)",
                        Some("index.json") => " (legacy index.json)",
                        _ => "",
                    };
                    let saved = facts
                        .index_saved
                        .map_or_else(String::new, |s| format!(", saved {}", ago(s)));
                    if facts.index_corrupt {
                        Check::warn(format!(
                            "Index: {}{kind}{saved} has a corrupt or truncated header, so the next query will rebuild it",
                            human_bytes(bytes)
                        ))
                        .cmd_fix(format!("{} index", self.justless()))
                    } else if facts.index_stale {
                        let detail = match (facts.index_format_version, facts.index_schema_version) {
                            (Some(fmt), _) if fmt != INDEX_BIN_FORMAT_VERSION => format!(
                                "uses format v{fmt} (this binary expects v{INDEX_BIN_FORMAT_VERSION})"
                            ),
                            (_, Some(ver)) => format!(
                                "uses schema v{ver} (this binary expects v{})",
                                justless_graph::index::VERSION
                            ),
                            _ => "is from another schema version".to_owned(),
                        };
                        Check::warn(format!(
                            "Index: {}{kind}{saved} {detail}, so the next query will rebuild it",
                            human_bytes(bytes)
                        ))
                        .cmd_fix(format!("{} index", self.justless()))
                    } else {
                        Check::ok(format!("Index: {}{kind}{saved}", human_bytes(bytes)))
                    }
                }
                None => Check::info(
                    "No index yet. The session-start hook or the first query builds it.",
                ),
            });
            if let Some(bytes) = facts.lookup_bytes {
                let saved = facts
                    .lookup_saved
                    .map_or_else(String::new, |s| format!(", saved {}", ago(s)));
                checks.push(if facts.lookup_corrupt {
                    Check::warn(format!(
                        "Lookup index: {}{saved} has a corrupt or missing manifest/segment, so the next lookup will rebuild it",
                        human_bytes(bytes)
                    ))
                } else if facts.lookup_stale {
                    let detail = match (
                        facts.lookup_version,
                        facts.lookup_index_version,
                        facts.lookup_stale_segment.as_ref(),
                    ) {
                        (Some(ver), _, _) if ver != LOOKUP_VERSION => format!(
                            "uses format v{ver} (this binary expects v{LOOKUP_VERSION})"
                        ),
                        (_, Some(idx), _) if idx != justless_graph::index::VERSION => format!(
                            "was built for index schema v{idx} (this binary expects v{})",
                            justless_graph::index::VERSION
                        ),
                        (_, _, Some((segment, ver))) => format!(
                            "segment {segment} uses format v{ver} (this binary expects v{LOOKUP_VERSION})"
                        ),
                        _ => "uses an outdated segment format".to_owned(),
                    };
                    Check::warn(format!(
                        "Lookup index: {}{saved} {detail}, so the next lookup will rebuild it",
                        human_bytes(bytes)
                    ))
                } else {
                    let files = facts
                        .lookup_files
                        .map_or_else(String::new, |n| format!(", {}", plural(n as usize, "file")));
                    Check::ok(format!(
                        "Lookup index: {}{files}{saved}",
                        human_bytes(bytes)
                    ))
                });
            }
            checks.push(facts.runs_check());
            if facts.corrupt_runs > 0 {
                checks.push(
                    Check::warn(format!(
                        "Runs: {} under .justless/runs/ {} corrupt, unreadable, or not a regular directory/record",
                        plural(facts.corrupt_runs, "run record"),
                        if facts.corrupt_runs == 1 { "is" } else { "are" }
                    ))
                    .manual_fix(
                        "Inspect or remove broken run-* entries under .justless/runs/",
                    ),
                );
            }
            if facts.corrupt_observations > 0 {
                checks.push(
                    Check::warn(format!(
                        "Observations: {} under .justless/observations/ {} empty, corrupt, or not a regular file",
                        plural(facts.corrupt_observations, "archived file"),
                        if facts.corrupt_observations == 1 { "is" } else { "are" }
                    ))
                    .manual_fix(
                        "Inspect or remove corrupt .json files under .justless/observations/",
                    ),
                );
            }
            if facts.activity_corrupt {
                checks.push(
                    Check::warn(
                        "Activity: .justless/activity.json is corrupt or not a regular file, so hook bypass and permission counts could not be read",
                    )
                    .manual_fix(
                        "Remove or repair .justless/activity.json; the next hook call recreates it",
                    ),
                );
            }
            let limits = match project_audit {
                ProjectSettingsAudit::Loaded {
                    settings,
                    settings_error: None,
                    ..
                } => retention(settings),
                _ => retention(&Settings::default()),
            };
            if facts.runs > 0 || facts.observations > 0 {
                checks.push(facts.archive_check(limits));
            }
            if let Some(proxy) = facts.proxy_check(&self.justless()) {
                checks.push(proxy);
            }
        }
        if let Some(shared_dir) = self.workspace.shared_worktree_state_dir() {
            let shared_bin = shared_dir.join("index.bin");
            let message = match fs::symlink_metadata(&shared_bin) {
                Ok(meta) if meta.is_file() => format!(
                    "Worktree cache: warm worktree cache seeding available from {} ({})",
                    shared_bin.display(),
                    human_bytes(meta.len())
                ),
                _ => format!(
                    "Worktree cache: linked worktree shares {} (warm worktree cache seeding available once primary builds index.bin)",
                    shared_dir.display()
                ),
            };
            checks.push(Check::info(message));
        }
        match project_audit {
            ProjectSettingsAudit::Loaded {
                settings,
                settings_error: None,
                filter_errors,
            } => {
                if filter_errors.is_empty() {
                    checks.push(Check::ok(".justless.toml is valid"));
                }
                if !settings.exclude_commands.is_empty() {
                    let count = settings.exclude_commands.len();
                    let verb = if count == 1 { "leaves" } else { "leave" };
                    checks.push(Check::info(format!(
                        "exclude_commands: {} {verb} matching commands as written ({})",
                        plural(count, "rule"),
                        format_rule_preview(&settings.exclude_commands)
                    )));
                }
                if !settings.route_commands.is_empty() {
                    let count = settings.route_commands.len();
                    let verb = if count == 1 { "routes" } else { "route" };
                    checks.push(Check::info(format!(
                        "route_commands: {} {verb} extra commands ({})",
                        plural(count, "rule"),
                        format_rule_preview(&settings.route_commands)
                    )));
                }
                if !settings.redact {
                    checks.push(Check::warn(
                        "redact = false in .justless.toml: secret redaction is disabled for captured command output",
                    ));
                }
                for (key, entries) in [
                    ("redact_allow", &settings.redact_allow),
                    ("exclude_commands", &settings.exclude_commands),
                    ("route_commands", &settings.route_commands),
                ] {
                    let dups = duplicate_entries(entries);
                    if !dups.is_empty() {
                        checks.push(
                            Check::warn(format!(
                                "{key}: {} in .justless.toml ({})",
                                plural(dups.len(), "duplicate entry"),
                                format_rule_preview(&dups)
                            ))
                            .manual_fix(format!(
                                "Remove duplicate entries from `{key}` in .justless.toml"
                            )),
                        );
                    }
                }
                for (key, patterns) in [
                    ("test.full_suite_on", &settings.test.full_suite_on),
                    ("test.ignore", &settings.test.ignore),
                ] {
                    let empty = patterns.iter().filter(|p| p.trim().is_empty()).count();
                    if empty > 0 {
                        checks.push(
                            Check::warn(format!(
                                "{key}: {} in .justless.toml (ignored by affected test selection)",
                                plural(empty, "empty glob entry")
                            ))
                            .manual_fix(format!(
                                "Remove empty entries from `{key}` in .justless.toml"
                            )),
                        );
                    }
                }
                if settings.lossless_only {
                    checks.push(Check::info(
                        "lossless_only = true (bijective views only; lossy previews & outlines disabled)",
                    ));
                }
            }
            ProjectSettingsAudit::Loaded {
                settings_error: Some(error),
                ..
            }
            | ProjectSettingsAudit::Unreadable {
                error,
                likely_filters: false,
            } => checks.push(
                Check::fail(format!(
                    ".justless.toml: {error}. Justless commands stop on this error, and the hooks leave every command as written until it is fixed."
                ))
                .manual_fix(
                    "Fix .justless.toml; the Configuration section of docs/reference.md lists its keys",
                ),
            ),
            ProjectSettingsAudit::Unreadable {
                likely_filters: true,
                ..
            }
            | ProjectSettingsAudit::Absent => {}
        }
        checks.extend(self.filter_checks(project_audit, user_audit));
        checks
    }

    fn filter_checks(&self, project: &ProjectSettingsAudit, user: &UserFiltersAudit) -> Vec<Check> {
        let mut checks = Vec::new();
        let filters_check = format!("{} filters check", self.justless());
        let rule_label = |err: &FilterRuleError| {
            if err.command.is_empty() {
                format!("rule #{}", err.index + 1)
            } else {
                format!("rule #{} (`{}`)", err.index + 1, err.command.join(" "))
            }
        };
        let manual = |path: &str| {
            format!("Fix the invalid [[filters]] rule in {path}, then run `{filters_check}`")
        };

        match project {
            ProjectSettingsAudit::Unreadable {
                error,
                likely_filters: true,
            } => {
                checks.push(
                    Check::fail(format!(
                        "Filters: .justless.toml: {error}. Justless commands stop on this error, and the hooks leave every command as written until it is fixed."
                    ))
                    .manual_fix(manual(".justless.toml")),
                );
            }
            ProjectSettingsAudit::Loaded { filter_errors, .. } => {
                for err in filter_errors {
                    checks.push(
                        Check::fail(format!(
                            "Filters: .justless.toml {}: {}. Justless commands stop on this error, and the hooks leave every command as written until it is fixed.",
                            rule_label(err),
                            err.message
                        ))
                        .manual_fix(manual(".justless.toml")),
                    );
                }
            }
            ProjectSettingsAudit::Unreadable {
                likely_filters: false,
                ..
            }
            | ProjectSettingsAudit::Absent => {}
        }

        match user {
            UserFiltersAudit::Unreadable { path, error } => {
                let shown = path.display().to_string();
                checks.push(
                    Check::fail(format!(
                        "Filters: {shown}: {error}. Justless commands stop on this error, and the hooks leave every command as written until it is fixed."
                    ))
                    .manual_fix(manual(&shown)),
                );
            }
            UserFiltersAudit::Loaded {
                path, rule_errors, ..
            } => {
                let shown = path.display().to_string();
                for err in rule_errors {
                    checks.push(
                        Check::fail(format!(
                            "Filters: {shown} {}: {}. Justless commands stop on this error, and the hooks leave every command as written until it is fixed.",
                            rule_label(err),
                            err.message
                        ))
                        .manual_fix(manual(&shown)),
                    );
                }
            }
            UserFiltersAudit::Absent => {}
        }

        if !checks.is_empty() {
            return checks;
        }

        let project_rules = match project {
            ProjectSettingsAudit::Loaded { settings, .. } => settings.filters.len(),
            _ => 0,
        };
        let (user_rules, user_path) = match user {
            UserFiltersAudit::Loaded {
                path, rule_count, ..
            } => (*rule_count, Some(path.as_path())),
            _ => (0, None),
        };
        let total = project_rules + user_rules;
        if total > 0 {
            let sources = match (project_rules > 0, user_rules > 0, user_path) {
                (true, true, Some(path)) => {
                    format!(
                        "{project_rules} in .justless.toml, {user_rules} in {}",
                        path.display()
                    )
                }
                (true, false, _) => ".justless.toml".to_owned(),
                (false, true, Some(path)) => path.display().to_string(),
                _ => unreachable!("total > 0 requires at least one source"),
            };
            checks.push(Check::ok(format!(
                "Filters: {} validated ({sources})",
                plural(total, "custom rule")
            )));
        }
        checks
    }

    fn text(&self, report: &Report) -> String {
        let mut out = String::new();
        if report.project {
            let _ = writeln!(out, "justless doctor · {}", report.place.display());
        } else {
            let _ = writeln!(
                out,
                "justless doctor · no project at {}",
                report.place.display()
            );
        }
        for section in &report.sections {
            if section.checks.is_empty() {
                continue;
            }
            let _ = writeln!(out, "\n{}", section.title);
            for check in &section.checks {
                let _ = writeln!(out, "  {} {}", check.status.symbol(), check.message);
                if let Some(fix) = &check.fix {
                    let label = if matches!(fix, Fix::Manual(_)) {
                        "by hand"
                    } else {
                        "fix"
                    };
                    let _ = writeln!(out, "    {label}: {}", self.fix_text(fix));
                }
            }
        }
        let problems = report.count(Status::Fail);
        let warnings = report.count(Status::Warn);
        out.push('\n');
        if problems == 0 {
            out.push_str("No problems found.");
            if warnings > 0 {
                let _ = write!(out, " {} above.", plural(warnings, "warning"));
            }
            out.push('\n');
        } else {
            let _ = write!(out, "{}", plural(problems, "problem"));
            if warnings > 0 {
                let _ = write!(out, " and {}", plural(warnings, "warning"));
            }
            out.push_str(if problems == 1 {
                ". To fix the problem:\n"
            } else {
                ". To fix the problems:\n"
            });
            for (manual, fix) in self.fixes(report) {
                let _ = writeln!(out, "  {}{fix}", if manual { "by hand: " } else { "" });
            }
            let _ = writeln!(out, "Then run `{} doctor` again.", self.justless());
        }
        out
    }

    /// The fix for every problem, and whether it is an edit by hand: commands
    /// first, such as one that puts `justless` on PATH, then the `init` runs
    /// combined into one command, then the edits by hand. Each `init` fix was
    /// planned on its own, so none of them depends on an edit by hand.
    fn fixes(&self, report: &Report) -> Vec<(bool, String)> {
        self.steps(report)
            .into_iter()
            .map(|step| match step {
                Fix::Init { agents, hooks } => (false, self.init(&agents, hooks)),
                Fix::Command(text) => (false, text),
                Fix::Manual(text) => (true, text),
            })
            .collect()
    }

    /// The fixes [`Doctor::fixes`] prints, in its order.
    fn steps(&self, report: &Report) -> Vec<Fix> {
        let mut hooked: Vec<&'static str> = Vec::new();
        let mut plain: Vec<&'static str> = Vec::new();
        let mut commands = Vec::new();
        let mut manual = Vec::new();
        for check in report.checks().filter(|check| check.status == Status::Fail) {
            match &check.fix {
                Some(Fix::Init { agents, hooks }) => {
                    let list = if *hooks { &mut hooked } else { &mut plain };
                    for agent in agents {
                        if !list.contains(agent) {
                            list.push(agent);
                        }
                    }
                }
                Some(Fix::Command(text)) if !commands.contains(text) => {
                    commands.push(text.clone());
                }
                Some(Fix::Manual(text)) if !manual.contains(text) => manual.push(text.clone()),
                _ => {}
            }
        }
        // `init --hooks` also writes the instructions.
        plain.retain(|agent| !hooked.contains(agent));
        let mut fixes: Vec<Fix> = commands.into_iter().map(Fix::Command).collect();
        for (agents, hooks) in [(hooked, true), (plain, false)] {
            if agents.is_empty() {
                continue;
            }
            // `init` plans every file before it writes one, so one agent's file
            // could stop the others in a combined run.
            if agents.len() == 1 || self.setup_error(&agents, hooks).is_none() {
                fixes.push(Fix::Init { agents, hooks });
            } else {
                fixes.extend(agents.iter().map(|&agent| Fix::Init {
                    agents: vec![agent],
                    hooks,
                }));
            }
        }
        fixes.extend(manual.into_iter().map(Fix::Manual));
        fixes
    }

    /// Runs the `init` fixes for the report's problems, which write only the
    /// project's own files and record each for `init --remove`. Commands are
    /// never run and edits by hand never made; neither is an `init` that would
    /// write in the user's own client settings, or one for a project that is
    /// the home folder or inside a client's settings.
    fn repair(&self, report: &Report) -> (Vec<Applied>, Vec<Skipped>) {
        let root = &self.workspace.root;
        let user_dirs = user_config_dirs();
        let mut applied = Vec::new();
        let mut skipped = Vec::new();
        for step in self.steps(report) {
            let text = self.fix_text(&step);
            let mut skip = |manual: bool, reason: String| {
                skipped.push(Skipped {
                    fix: text.clone(),
                    manual,
                    reason,
                });
            };
            let (names, hooks) = match step {
                Fix::Init { agents, hooks } => (agents, hooks),
                Fix::Command(_) => {
                    skip(false, "a command, which doctor --fix never runs".into());
                    continue;
                }
                Fix::Manual(_) => {
                    skip(true, "an edit by hand".into());
                    continue;
                }
            };
            if justless_hooks::global::outside(root) {
                skip(
                    false,
                    "the project is the home folder, the filesystem root or a client's settings folder"
                        .into(),
                );
                continue;
            }
            let Ok(agents) = names
                .iter()
                .map(|name| Agent::parse(name))
                .collect::<Result<Vec<Agent>>>()
            else {
                skip(false, "it names an agent this build cannot set up".into());
                continue;
            };
            let planned = match agents::planned_files(self.workspace, &agents, hooks) {
                Ok(planned) => planned,
                Err(error) => {
                    skip(false, self.relative(&format!("{error:#}")));
                    continue;
                }
            };
            if let Some(file) = planned.iter().find(|file| inside_any(file, &user_dirs)) {
                skip(
                    false,
                    format!(
                        "it would write {}, in your own client settings",
                        file.display()
                    ),
                );
                continue;
            }
            match agents::setup(self.workspace, &agents, hooks, false) {
                Ok(files) => applied.push(Applied {
                    command: text,
                    agents: names,
                    hooks,
                    files: files
                        .iter()
                        .map(|file| {
                            file.strip_prefix(root)
                                .unwrap_or(file)
                                .display()
                                .to_string()
                        })
                        .collect(),
                }),
                Err(error) => skip(false, self.relative(&format!("{error:#}"))),
            }
        }
        (applied, skipped)
    }

    fn json(&self, report: &Report) -> Value {
        let fix_val = |manual: bool, text: String| {
            if manual {
                json!({"manual": text})
            } else {
                json!({"command": text})
            }
        };
        let sections: Vec<Value> = report
            .sections
            .iter()
            .map(|section| {
                let checks: Vec<Value> = section
                    .checks
                    .iter()
                    .map(|check| {
                        json!({
                            "status": check.status.name(),
                            "message": check.message,
                            "fix": check.fix.as_ref().map(|fix| {
                                fix_val(matches!(fix, Fix::Manual(_)), self.fix_text(fix))
                            }),
                        })
                    })
                    .collect();
                json!({"id": section.id, "title": section.title, "checks": checks})
            })
            .collect();
        let problems = report.count(Status::Fail);
        json!({
            "version": VERSION,
            "rules_version": REDACT_RULES_VERSION,
            "binary": std::env::current_exe().ok().map(|exe| exe.display().to_string()),
            "project": report.project,
            "root": report.project.then(|| report.place.display().to_string()),
            "directory": report.place.display().to_string(),
            "healthy": problems == 0,
            "hooks_disabled": report.hooks_disabled,
            "exclude_commands": report.exclude_commands,
            "problems": problems,
            "warnings": report.count(Status::Warn),
            "sections": sections,
            "fixes": self.fixes(report).into_iter().map(|(manual, fix)| fix_val(manual, fix)).collect::<Vec<_>>(),
            "agents": report.agents,
            "state": report.facts.as_ref().map(Facts::json),
        })
    }
}

/// Parses the `justless` MCP server entry from a client's TOML or JSON config.
fn parse_mcp_entry(
    client: Client,
    text: &str,
    label: &str,
    file: &str,
) -> std::result::Result<Option<(String, Vec<String>)>, Check> {
    if client == Client::Codex {
        let document = text.parse::<toml_edit::DocumentMut>().map_err(|error| {
            Check::warn(format!(
                "{label}: {file} is not valid TOML, so doctor cannot check its justless server ({error})"
            ))
        })?;
        Ok(document
            .get("mcp_servers")
            .and_then(|servers| servers.get("justless"))
            .map(|entry| {
                let args = entry
                    .get("args")
                    .and_then(|args| args.as_array())
                    .map(|args| {
                        args.iter()
                            .filter_map(|arg| arg.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let command = entry
                    .get("command")
                    .and_then(|command| command.as_str())
                    .unwrap_or_default();
                (command.to_owned(), args)
            }))
    } else {
        let config = serde_json::from_str::<Value>(text).map_err(|_| {
            Check::warn(format!(
                "{label}: {file} is not plain JSON, perhaps because it has comments, so doctor cannot check its justless server"
            ))
        })?;
        Ok(config
            .get(client.servers_key())
            .and_then(|servers| servers.get("justless"))
            .map(|entry| {
                (
                    entry["command"].as_str().unwrap_or_default().to_owned(),
                    strings(&entry["args"]),
                )
            }))
    }
}

/// The archive limits `justless run` enforces, or `None` when this version keeps
/// every run until it is deleted by hand.
fn retention(settings: &Settings) -> Option<(usize, u64)> {
    Some((settings.max_runs, settings.max_archive_bytes))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GlobalFiltersFile {
    filters: Vec<Rule>,
}

struct FilterRuleError {
    index: usize,
    command: Vec<String>,
    message: String,
}

enum ProjectSettingsAudit {
    Absent,
    Loaded {
        settings: Box<Settings>,
        settings_error: Option<String>,
        filter_errors: Vec<FilterRuleError>,
    },
    Unreadable {
        error: String,
        likely_filters: bool,
    },
}

enum UserFiltersAudit {
    Absent,
    Loaded {
        path: PathBuf,
        rule_count: usize,
        rule_errors: Vec<FilterRuleError>,
    },
    Unreadable {
        path: PathBuf,
        error: String,
    },
}

fn validate_project_settings(settings: &Settings) -> Result<()> {
    ensure!(
        settings.context_budget >= 128,
        "context_budget must be at least 128"
    );
    ensure!(
        settings.context_budget <= MAX_CONTEXT_BUDGET,
        "context_budget must be at most {MAX_CONTEXT_BUDGET}"
    );
    ensure!(
        settings.read_outline_lines <= MAX_READ_OUTLINE_LINES,
        "read_outline_lines must be at most {MAX_READ_OUTLINE_LINES}"
    );
    ensure!(
        settings.max_output_bytes >= 512,
        "max_output_bytes must be at least 512"
    );
    ensure!(
        settings.max_output_bytes <= MAX_OUTPUT_BYTES,
        "max_output_bytes must be at most {MAX_OUTPUT_BYTES}"
    );
    ensure!(
        settings.max_file_bytes > 0,
        "max_file_bytes must be positive"
    );
    ensure!(settings.max_runs > 0, "max_runs must be positive");
    ensure!(settings.max_run_bytes > 0, "max_run_bytes must be positive");
    ensure!(
        settings
            .adaptive_cap_bytes
            .is_none_or(|cap| cap >= settings.max_output_bytes),
        "adaptive_cap_bytes must be at least max_output_bytes"
    );
    ensure!(
        settings
            .adaptive_cap_bytes
            .is_none_or(|cap| cap <= MAX_ADAPTIVE_CAP_BYTES),
        "adaptive_cap_bytes must be at most {MAX_ADAPTIVE_CAP_BYTES}"
    );
    ensure!(
        settings
            .adaptive_floor_bytes
            .is_none_or(|floor| (512..=settings.max_output_bytes).contains(&floor)),
        "adaptive_floor_bytes must be at least 512 and at most max_output_bytes"
    );
    for entry in &settings.exclude_commands {
        check_exclusion(entry)?;
    }
    for entry in &settings.route_commands {
        check_command_rule("route_commands", entry)?;
    }
    for pattern in &settings.redact_allow {
        let re = regex::bytes::Regex::new(pattern).map_err(|error| {
            anyhow::anyhow!("redact_allow: invalid pattern '{pattern}': {error}")
        })?;
        ensure!(
            !re.is_match(b""),
            "redact_allow: pattern '{pattern}' matches empty text"
        );
    }
    Ok(())
}

/// Distinct duplicate values in `entries`, in order of first repetition.
fn duplicate_entries(entries: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut dup_seen = HashSet::new();
    let mut duplicates = Vec::new();
    for entry in entries {
        if !seen.insert(entry.as_str()) && dup_seen.insert(entry.as_str()) {
            duplicates.push(entry.clone());
        }
    }
    duplicates
}

fn format_rule_preview(entries: &[String]) -> String {
    const MAX_SHOWN: usize = 5;
    let mut parts: Vec<String> = entries
        .iter()
        .take(MAX_SHOWN)
        .map(|entry| format!("`{entry}`"))
        .collect();
    if entries.len() > MAX_SHOWN {
        parts.push(format!("and {} more", entries.len() - MAX_SHOWN));
    }
    parts.join(", ")
}

fn single_line_error(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.chars().all(|c| matches!(c, '|' | '^' | '~')) {
            continue;
        }
        if !out.is_empty() {
            if out.ends_with(':') {
                out.push(' ');
            } else {
                out.push_str("; ");
            }
        }
        out.push_str(line);
    }
    out
}

fn single_line_toml_error(error: &toml_edit::de::Error) -> String {
    let raw = error.to_string();
    let header = raw.lines().next().unwrap_or_default().trim();
    let detail = single_line_error(error.message());
    if detail.is_empty() {
        header.to_owned()
    } else if header.is_empty() || header == detail || detail.contains(header) {
        detail
    } else {
        format!("{header}: {detail}")
    }
}

fn collect_filter_errors(rules: &[Rule]) -> Vec<FilterRuleError> {
    rules
        .iter()
        .enumerate()
        .filter_map(|(index, rule)| {
            rule.compile().err().map(|error| FilterRuleError {
                index,
                command: rule.command.clone(),
                message: single_line_error(&format!("{error:#}")),
            })
        })
        .collect()
}

fn audit_project_settings(path: &Path) -> ProjectSettingsAudit {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return ProjectSettingsAudit::Absent,
        Err(error) => {
            return ProjectSettingsAudit::Unreadable {
                error: format!("read .justless.toml metadata: {error}"),
                likely_filters: false,
            };
        }
    };
    if !metadata.is_file() {
        return ProjectSettingsAudit::Unreadable {
            error: ".justless.toml must be a regular file".into(),
            likely_filters: false,
        };
    }
    if metadata.len() > MAX_SETTINGS_BYTES {
        return ProjectSettingsAudit::Unreadable {
            error: format!(
                ".justless.toml exceeds {} config limit",
                human_bytes(MAX_SETTINGS_BYTES)
            ),
            likely_filters: false,
        };
    }
    let text = match justless_core::text::read_regular_to_string_nofollow(path) {
        Ok(text) => text,
        Err(error) => {
            return ProjectSettingsAudit::Unreadable {
                error: format!("read .justless.toml: {error}"),
                likely_filters: false,
            };
        }
    };
    match toml_edit::de::from_str::<Settings>(&text) {
        Ok(settings) => {
            let settings_error = validate_project_settings(&settings)
                .err()
                .map(|error| format!("{error:#}"));
            let filter_errors = collect_filter_errors(&settings.filters);
            ProjectSettingsAudit::Loaded {
                settings: Box::new(settings),
                settings_error,
                filter_errors,
            }
        }
        Err(error) => {
            let likely_filters = match text.parse::<toml_edit::DocumentMut>() {
                Ok(mut doc) => {
                    doc.remove("filters").is_some()
                        && toml_edit::de::from_str::<Settings>(&doc.to_string()).is_ok()
                }
                Err(_) => text.contains("[[filters]]"),
            };
            ProjectSettingsAudit::Unreadable {
                error: single_line_toml_error(&error),
                likely_filters,
            }
        }
    }
}

fn audit_user_filters(path: Option<&Path>) -> UserFiltersAudit {
    let Some(path) = path else {
        return UserFiltersAudit::Absent;
    };
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return UserFiltersAudit::Absent,
        Err(error) => {
            return UserFiltersAudit::Unreadable {
                path: path.to_path_buf(),
                error: format!("read metadata: {error}"),
            };
        }
    };
    if !metadata.is_file() {
        return UserFiltersAudit::Unreadable {
            path: path.to_path_buf(),
            error: "must be a regular file".into(),
        };
    }
    if metadata.len() > MAX_CONFIG_BYTES {
        return UserFiltersAudit::Unreadable {
            path: path.to_path_buf(),
            error: format!("exceeds {} config limit", human_bytes(MAX_CONFIG_BYTES)),
        };
    }
    let text = match justless_core::text::read_regular_to_string_nofollow(path) {
        Ok(text) => text,
        Err(error) => {
            return UserFiltersAudit::Unreadable {
                path: path.to_path_buf(),
                error: format!("{error}"),
            };
        }
    };
    match toml_edit::de::from_str::<GlobalFiltersFile>(&text) {
        Ok(parsed) => {
            let rule_errors = collect_filter_errors(&parsed.filters);
            UserFiltersAudit::Loaded {
                path: path.to_path_buf(),
                rule_count: parsed.filters.len(),
                rule_errors,
            }
        }
        Err(error) => UserFiltersAudit::Unreadable {
            path: path.to_path_buf(),
            error: single_line_toml_error(&error),
        },
    }
}

/// Why Claude Code routes no command in `auto` mode: the command hook leaves every
/// command as written there (see `claude_permissions::answer`). Nothing needs a
/// fix, so the note is information rather than a warning.
const AUTO_NOTE: &str = "In `auto` permission mode the command hook leaves every command as written, since auto mode refuses a call whose input a hook changed. The post-run hook compacts long successful output instead, and a command typed as `justless run -- CMD` is compacted whether it passes or fails.";

/// The note for a configured client when no hook has routed a command yet. Runs
/// do not record which client routed them, so any hook-routed run, or a command a
/// hook passed through or left, counts for every client. For Claude Code, `rules`
/// are its permission rules, which can make the command hook leave commands as
/// written, and the commands the hook left show the modes its sessions reported.
fn routing_note(
    profile: &Profile,
    facts: &Facts,
    rules: Option<&claude_permissions::Rules>,
) -> Option<Check> {
    use claude_permissions::{Answer, Verdict, answer};
    let left = profile.agent == Agent::Claude && !facts.left.is_empty();
    if matches!(
        profile.agent,
        Agent::OpenCode | Agent::Windsurf | Agent::Kiro
    ) || facts.hook_runs > 0
        || !left && (facts.passed_through > 0 || !facts.left.is_empty())
    {
        return None;
    }
    let scope = if facts.scanned < facts.runs {
        format!(" in the newest {} runs", facts.scanned)
    } else {
        " here".into()
    };
    let label = profile.label;
    let (status, advice) = match rules.map(|rules| (rules.broken().is_empty(), rules.default_mode())) {
        Some((false, _)) => (Status::Warn, "While a Claude Code settings file cannot be used, the command hook leaves every command as written; see Permissions below.".to_owned()),
        _ if left => left_advice(&facts.left, label),
        Some((true, "auto")) => (Status::Info, AUTO_NOTE.to_owned()),
        Some((true, mode)) if answer(mode, Verdict::Allow) == Answer::Leave => (Status::Warn, format!(
            "Your settings start sessions in `{mode}` permission mode, where the command hook leaves every command as written. Start a session in another mode, then run a build or test."
        )),
        Some((true, mode)) if answer(mode, Verdict::Unknown) == Answer::Leave => (Status::Warn, format!(
            "Your settings start sessions in `{mode}` permission mode, where the command hook routes only commands that allow rules cover and leaves the rest for {label} to ask about. Allow the builds and tests you run, such as Bash(cargo test *), or answer \"Yes, and don't ask again\" when {label} asks, then run one; `justless discover` counts the commands the hook left."
        )),
        _ => (Status::Warn, format!("Start a new {label} session in this project and run a build or test.")),
    };
    Some(Check::new(
        status,
        format!(
            "{label} has not routed a command through Justless{scope} yet. {advice}{}",
            profile.trust
        ),
    ))
}

/// What the commands the Claude Code command hook left say: how many, by the
/// permission mode their sessions reported, and what to do about the most common
/// mode, judged as the hook judges it. In `auto` mode there is nothing to do, so
/// the note is information there.
fn left_advice(left: &BTreeMap<String, u64>, label: &str) -> (Status, String) {
    use claude_permissions::{Answer, Verdict, answer};
    let mut modes: Vec<(&str, u64)> = left.iter().map(|(mode, &n)| (mode.as_str(), n)).collect();
    modes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let name = |mode: &str| match mode {
        "other" => "a mode Justless does not know".to_owned(),
        mode => format!("`{mode}` mode"),
    };
    let counts: Vec<String> = modes
        .iter()
        .map(|&(mode, n)| format!("{n} in {}", name(mode)))
        .collect();
    let mode = modes[0].0;
    let (status, what) = if mode == "auto" {
        (Status::Info, AUTO_NOTE.to_owned())
    } else if answer(mode, Verdict::Allow) == Answer::Leave {
        (
            Status::Warn,
            format!(
                "In {} the hook leaves every command; start a session in another mode, then run a build or test.",
                name(mode)
            ),
        )
    } else if answer(mode, Verdict::Unknown) == Answer::Leave {
        (
            Status::Warn,
            format!(
                "In {} the hook routes only commands that allow rules cover. Allow the builds and tests you run, such as Bash(cargo test *), or answer \"Yes, and don't ask again\" when {label} asks, then run one.",
                name(mode)
            ),
        )
    } else {
        (
            Status::Warn,
            format!(
                "In {} the hook leaves only commands that a deny or ask rule might match.",
                name(mode)
            ),
        )
    };
    let message = format!(
        "Its command hook left {} as written for {label} to judge: {}. {what} `justless discover` counts the commands the hook left.",
        plural(left.values().sum::<u64>() as usize, "command"),
        counts.join(", ")
    );
    (status, message)
}

/// The `--agent` names of the clients found on PATH, in setup order.
fn detected(profiles: &[Profile], clis: &[Option<PathBuf>]) -> Vec<&'static str> {
    profiles
        .iter()
        .zip(clis)
        .filter(|(_, cli)| cli.is_some())
        .map(|(profile, _)| profile.name)
        .collect()
}

/// Clients found on PATH plus project-local agent directories present in `root`
/// (`.kiro/`, `.kilocode/`, `.kilo/`).
fn project_detected(
    root: &Path,
    profiles: &[Profile],
    clis: &[Option<PathBuf>],
) -> Vec<&'static str> {
    let mut found = detected(profiles, clis);
    if root.join(".kiro").is_dir() && !found.contains(&"kiro") {
        found.push("kiro");
    }
    if (root.join(".kilocode").is_dir() || root.join(".kilo").is_dir()) && !found.contains(&"kilo")
    {
        found.push("kilo");
    }
    found
}

// ---------------------------------------------------------------------------
// Hook files

/// A hook entry that setup writes.
struct Expected {
    event: String,
    /// The handler command, without a trailing `|| true`.
    command: String,
    /// The entry is the handler, rather than a group of handlers.
    flat: bool,
    entry: Map<String, Value>,
    handler: Map<String, Value>,
}

impl Expected {
    fn mode(&self) -> &str {
        self.command.rsplit(' ').next().unwrap_or_default()
    }
}

/// The command part of a handler before any `||`.
fn head(command: &str) -> &str {
    command.split("||").next().unwrap_or_default().trim()
}

/// Command strings stored directly under `"command"` or `"bash"` in a hook JSON object.
fn direct_commands(object: &Value) -> impl Iterator<Item = &str> {
    ["command", "bash"]
        .into_iter()
        .filter_map(|key| object.get(key)?.as_str())
}

/// The hooks in a fresh hook file, under its one object-valued key.
fn expected_hooks(fresh: &Value) -> Option<(String, Vec<Expected>)> {
    let (group, events) = fresh
        .as_object()?
        .iter()
        .find(|(_, value)| value.is_object())?;
    let mut expected = Vec::new();
    for (event, entries) in events.as_object()? {
        for entry in entries.as_array()? {
            let entry = entry.as_object()?;
            let mut push = |handler: &Map<String, Value>, flat: bool| -> Option<()> {
                let command = handler
                    .get("command")
                    .or_else(|| flat.then(|| handler.get("bash")).flatten())?;
                expected.push(Expected {
                    event: event.clone(),
                    command: head(command.as_str()?).to_owned(),
                    flat,
                    entry: entry.clone(),
                    handler: handler.clone(),
                });
                Some(())
            };
            match entry.get("hooks").and_then(Value::as_array) {
                Some(handlers) => {
                    for handler in handlers {
                        push(handler.as_object()?, false)?;
                    }
                }
                None => push(entry, true)?,
            }
        }
    }
    Some((group.clone(), expected))
}

/// A handler command with a path-qualified first word naming `justless`, such as
/// `/opt/bin/justless hook-claude before-command`, written with the bare command
/// as setup writes it, and that path.
fn unqualified(command: &str) -> (Cow<'_, str>, Option<String>) {
    let text = command.trim_start();
    let (word, rest) = match text.chars().next() {
        Some(quote @ ('\'' | '"')) => match text[1..].find(quote) {
            Some(end) => (&text[1..=end], &text[end + 2..]),
            None => return (command.into(), None),
        },
        _ => {
            let end = text.find(char::is_whitespace).unwrap_or(text.len());
            (&text[..end], &text[end..])
        }
    };
    let named = Path::new(word)
        .file_name()
        .is_some_and(|name| name == "justless" || name == "justless.exe");
    if word.contains('/') && named {
        (format!("justless{rest}").into(), Some(word.to_owned()))
    } else {
        (command.into(), None)
    }
}

#[derive(Default)]
struct Audit {
    /// Expected hooks present in the file.
    found: usize,
    /// Indexes of expected hooks the file lacks.
    missing: Vec<usize>,
    /// Expected hooks defined more than once in the same event array: `(mode, event, count)`.
    duplicates: Vec<(String, String, usize)>,
    /// Antigravity hook group explicitly sets `"enabled": false`.
    disabled_group: bool,
    drift: Vec<Drift>,
    /// Justless handlers that setup does not write, such as another client's.
    unexpected: Vec<String>,
    /// Why the file's structure cannot hold hooks.
    shape: Option<String>,
    /// The paths that present handlers call justless by, instead of `justless`.
    paths: Vec<String>,
}

/// A field of a present hook that differs from what setup writes.
struct Drift {
    mode: String,
    command: String,
    key: String,
    have: Option<Value>,
    want: Option<Value>,
    severe: bool,
}

impl Drift {
    fn check(&self, file: &str) -> Check {
        let have = match &self.have {
            Some(value) => format!("has {} {value}", self.key),
            None => format!("has no {}", self.key),
        };
        let want = self
            .want
            .as_ref()
            .map_or_else(|| "none".to_owned(), Value::to_string);
        let fix = match &self.want {
            Some(value) => format!(
                "In {file}, set \"{}\": {value} on the hook that runs `{}`",
                self.key, self.command
            ),
            None => format!(
                "In {file}, remove \"{}\" from the hook that runs `{}`",
                self.key, self.command
            ),
        };
        let still = if self.key == "matcher" && !self.severe {
            ". Both select the events the hook handles"
        } else {
            ""
        };
        Check::new(
            if self.severe {
                Status::Fail
            } else {
                Status::Warn
            },
            format!(
                "Hooks: the {} hook in {file} {have}, and setup writes {want}{still}",
                self.mode
            ),
        )
        .fix(Fix::Manual(fix))
    }
}

fn audit_config(agent: Agent, config: &Value, group: &str, expected: &[Expected]) -> Audit {
    let mut audit = Audit::default();
    let Some(object) = config.as_object() else {
        audit.shape = Some("the file must contain a JSON object".into());
        return audit;
    };
    let empty = Map::new();
    let hooks = match object.get(group) {
        None => &empty,
        Some(Value::Object(hooks)) => hooks,
        Some(_) => {
            audit.shape = Some(format!("\"{group}\" must contain an object"));
            return audit;
        }
    };
    if agent == Agent::Agy && hooks.get("enabled") == Some(&Value::Bool(false)) {
        audit.disabled_group = true;
    }
    for (index, hook) in expected.iter().enumerate() {
        let matches: Vec<(&Value, &Value)> = hooks
            .get(&hook.event)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(|entry| {
                handlers_for(agent, entry, hook)
                    .into_iter()
                    .map(move |handler| (entry, handler))
            })
            .collect();
        match matches.first().copied() {
            Some((entry, handler)) => {
                audit.found += 1;
                if matches.len() > 1 {
                    audit.duplicates.push((
                        hook.mode().to_owned(),
                        hook.event.clone(),
                        matches.len(),
                    ));
                }
                for &(_, matched) in &matches {
                    for text in direct_commands(matched) {
                        if let (_, Some(path)) = unqualified(text)
                            && !audit.paths.contains(&path)
                        {
                            audit.paths.push(path);
                        }
                    }
                }
                compare(hook, entry, handler, &mut audit.drift);
            }
            None => audit.missing.push(index),
        }
    }
    for (event, entries) in hooks {
        for entry in entries.as_array().into_iter().flatten() {
            for command in commands(entry) {
                let bare = unqualified(command).0;
                let short = head(&bare);
                if short.starts_with("justless hook-")
                    && !expected
                        .iter()
                        .any(|hook| hook.event == *event && hook.command == short)
                {
                    audit.unexpected.push(format!("`{command}` under {event}"));
                }
            }
        }
    }
    audit
}

/// The handler commands of a hook entry, flat or grouped.
fn commands(entry: &Value) -> Vec<&str> {
    let mut found: Vec<&str> = direct_commands(entry).collect();
    found.extend(
        entry
            .get("hooks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|handler| handler.get("command")?.as_str()),
    );
    found
}

/// All handlers in `entry` that setup would count as `hook`, matched the way setup
/// matches it, so doctor and setup agree on what is missing and detect duplicates.
/// A handler that calls justless by path also counts, although setup would not see it.
fn handlers_for<'v>(agent: Agent, entry: &'v Value, hook: &Expected) -> Vec<&'v Value> {
    let loose = agent.loose_hook_commands();
    let runs = |value: &Value| {
        value.as_str().is_some_and(|text| {
            let text = unqualified(text).0;
            if loose {
                head(&text) == hook.command
            } else {
                text == hook.command
            }
        })
    };
    let mut found = Vec::new();
    if (hook.flat || loose) && (runs(&entry["command"]) || runs(&entry["bash"])) {
        found.push(entry);
    }
    if (!hook.flat || loose)
        && let Some(handlers) = entry.get("hooks").and_then(Value::as_array)
    {
        found.extend(handlers.iter().filter(|handler| runs(&handler["command"])));
    }
    found
}

fn compare(hook: &Expected, entry: &Value, handler: &Value, drift: &mut Vec<Drift>) {
    let mut differ = |key: &str, have: Option<&Value>, want: Option<&Value>, severe: bool| {
        drift.push(Drift {
            mode: hook.mode().to_owned(),
            command: hook.command.clone(),
            key: key.to_owned(),
            have: have.cloned(),
            want: want.cloned(),
            severe,
        });
    };
    // The matcher decides which tool calls reach the hook. One that still selects
    // every call setup's matcher selects is a warning: the handler checks the tool.
    let (have, want) = (entry.get("matcher"), hook.entry.get("matcher"));
    if have != want {
        differ("matcher", have, want, !selects(have, want));
    }
    for (key, want) in &hook.handler {
        if key == "matcher" {
            continue;
        }
        let have = handler.get(key);
        let severe = match key.as_str() {
            "type" => true,
            // A command that lost its `|| true` can fail a client's tool call. A
            // path to justless in place of the bare command is reported elsewhere.
            "command" | "bash" => {
                let text = have.and_then(Value::as_str);
                if text.is_some_and(|text| unqualified(text).0 == want.as_str().unwrap_or("")) {
                    continue;
                }
                want.as_str().is_some_and(|text| text.contains("||"))
                    && !text.is_some_and(|text| text.contains("||"))
            }
            _ => false,
        };
        if have != Some(want) {
            differ(key, have, Some(want), severe);
        }
    }
}

/// Whether a hook matcher selects every name that the matcher setup writes
/// selects. A missing, empty or `*` matcher selects everything. Only a matcher
/// that setup writes as an anchored pattern, such as `^Bash$` or
/// `^(Grep|Glob)$`, is read as one, so for a client such as Cursor, which may
/// compare matchers as plain names, any other matcher counts as a change.
fn selects(have: Option<&Value>, want: Option<&Value>) -> bool {
    let have = match have {
        None => return true,
        Some(Value::String(have)) if have.is_empty() || have == "*" => return true,
        Some(Value::String(have)) => have,
        Some(_) => return false,
    };
    let Some(names) = want
        .and_then(Value::as_str)
        .and_then(|want| want.strip_prefix('^')?.strip_suffix('$'))
    else {
        return false;
    };
    let names = names
        .strip_prefix('(')
        .and_then(|names| names.strip_suffix(')'))
        .unwrap_or(names);
    // Claude Code compares a matcher of letters, digits, `_` and `|` as a list of
    // names, and tests any other as a regular expression. Either reading counts.
    let listed = have
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '|');
    let pattern = regex::Regex::new(have).ok();
    names.split('|').all(|name| {
        (listed && have.split('|').any(|item| item == name))
            || pattern
                .as_ref()
                .is_some_and(|pattern| pattern.is_match(name))
    })
}

/// The edit that adds missing hooks to a file whose others call justless by
/// path, since `init --hooks` would also add a second copy of those.
fn add_by_hand(file: &str, group: &str, expected: &[Expected], disk: &Audit) -> String {
    let program = disk.paths.first().map_or_else(
        || "justless".to_owned(),
        |path| shlex::try_quote(path).map_or_else(|_| path.clone(), |quoted| quoted.into_owned()),
    );
    let entries: Vec<String> = disk
        .missing
        .iter()
        .map(|&index| {
            let hook = &expected[index];
            let mut entry = Value::Object(hook.entry.clone());
            qualify(&mut entry, &program);
            format!("under \"{group}\".\"{}\" add {entry}", hook.event)
        })
        .collect();
    format!(
        "In {file}, {}. Setup looks only for the bare `justless` command, so `init --hooks` would add a second copy of the others",
        entries.join("; ")
    )
}

/// Points the handler commands in a hook entry at `program`.
fn qualify(value: &mut Value, program: &str) {
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if let ("command" | "bash", Value::String(text)) = (key.as_str(), &mut *item)
                    && let Some(rest) = text.strip_prefix("justless ")
                {
                    *text = format!("{program} {rest}");
                } else {
                    qualify(item, program);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| qualify(item, program)),
        _ => {}
    }
}

/// The file a hook's path to justless names, when doctor can tell without a shell.
fn expand(path: &str) -> Option<PathBuf> {
    if Path::new(path).is_absolute() {
        return Some(PathBuf::from(path));
    }
    let home = std::env::home_dir()?;
    ["~/", "$HOME/", "${HOME}/"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix))
        .map(|rest| home.join(rest))
}

// ---------------------------------------------------------------------------
// Instructions

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    Current,
    Stale,
    Absent,
    Broken(&'static str),
}

/// The Justless section of an instructions file, judged as setup judges it.
fn block_state(text: &str) -> Block {
    let (start, end, template) = agents::instruction_block();
    match (text.split_once(start), text.split_once(end)) {
        (None, None) => Block::Absent,
        (Some((prefix, rest)), Some(_)) => {
            let Some((body, suffix)) = rest.split_once(end) else {
                return Block::Broken("a Justless end marker before its start marker");
            };
            if prefix.contains(end) || suffix.contains(end) || rest.contains(start) {
                Block::Broken("duplicate Justless markers")
            } else if format!("{start}{body}{end}") == template {
                Block::Current
            } else {
                Block::Stale
            }
        }
        _ => Block::Broken("an incomplete Justless section, with only one of its markers"),
    }
}

// ---------------------------------------------------------------------------
// State

#[derive(Default)]
struct Facts {
    runs: usize,
    /// Run records read, newest first, up to `SCANNED_RUNS`.
    scanned: usize,
    hook_runs: usize,
    last_run: Option<u64>,
    last_hook_run: Option<(u64, String)>,
    run_bytes: u64,
    /// Runs whose files were measured, up to `MEASURED_RUNS`.
    measured: usize,
    corrupt_runs: usize,
    observations: usize,
    observation_bytes: u64,
    last_observation: Option<u64>,
    corrupt_observations: usize,
    activity_corrupt: bool,
    index_bytes: Option<u64>,
    index_saved: Option<u64>,
    index_format: Option<&'static str>,
    index_format_version: Option<u32>,
    index_schema_version: Option<u32>,
    index_stale: bool,
    index_corrupt: bool,
    lookup_bytes: Option<u64>,
    lookup_saved: Option<u64>,
    lookup_version: Option<u32>,
    lookup_index_version: Option<u32>,
    lookup_files: Option<u32>,
    lookup_stale_segment: Option<(String, u32)>,
    lookup_stale: bool,
    lookup_corrupt: bool,
    /// Commands the hooks saw and passed through unchanged.
    passed_through: u64,
    /// Commands the Claude Code command hook left as written for the permission
    /// rules, by the permission mode the session reported.
    left: BTreeMap<String, u64>,
    /// Recent proxy ledger activity from the last `PROXY_RECENT_DAYS` days.
    proxy_requests: u64,
    proxy_prefix_drifts: u64,
    proxy_drift_causes: BTreeMap<(String, String), u64>,
    proxy_refusals: u64,
    proxy_refused_models: BTreeSet<String>,
}

#[derive(Deserialize)]
struct RunFacts {
    #[serde(default)]
    completed_ms: u64,
    #[serde(default)]
    hook: bool,
    #[serde(default)]
    label: String,
    #[serde(default)]
    family: String,
}

#[derive(Default, Deserialize)]
struct Activity {
    #[serde(default)]
    bypasses: BTreeMap<String, u64>,
    #[serde(default)]
    permission_leaves: BTreeMap<String, u64>,
}

impl Facts {
    fn collect(state: &Path) -> Self {
        let mut facts = Self::default();
        let mut runs: Vec<(u64, PathBuf)> = Vec::new();
        for entry in fs::read_dir(state.join("runs"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if !entry.file_name().to_string_lossy().starts_with("run-") {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                facts.corrupt_runs += 1;
                continue;
            };
            if !kind.is_dir() {
                facts.corrupt_runs += 1;
                continue;
            }
            let directory = entry.path();
            let modified = fs::symlink_metadata(directory.join("record.json"))
                .or_else(|_| entry.metadata())
                .and_then(|metadata| metadata.modified())
                .map_or(0, millis);
            runs.push((modified, directory));
        }
        runs.sort_unstable_by(|a, b| b.cmp(a));
        facts.runs = runs.len();
        let mut seen = HashSet::new();
        for (position, (modified, directory)) in runs.iter().enumerate() {
            if position < SCANNED_RUNS {
                facts.scanned += 1;
                let record_path = directory.join("record.json");
                match fs::symlink_metadata(&record_path) {
                    Ok(meta) if meta.is_file() => {
                        let record =
                            read_regular_bytes_nofollow(&record_path, MAX_STATE_JSON_BYTES)
                                .and_then(|bytes| serde_json::from_slice::<RunFacts>(&bytes).ok());
                        if let Some(record) = record {
                            let when = if record.completed_ms > 0 {
                                record.completed_ms
                            } else {
                                *modified
                            };
                            facts.last_run = facts.last_run.max(Some(when));
                            if record.hook {
                                facts.hook_runs += 1;
                                if facts
                                    .last_hook_run
                                    .as_ref()
                                    .is_none_or(|(last, _)| when > *last)
                                {
                                    let label = if record.label.is_empty() {
                                        record.family
                                    } else {
                                        record.label
                                    };
                                    facts.last_hook_run = Some((when, label));
                                }
                            }
                        } else {
                            facts.corrupt_runs += 1;
                        }
                    }
                    Ok(_) => {
                        facts.corrupt_runs += 1;
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(_) => {
                        facts.corrupt_runs += 1;
                    }
                }
            }
            if position < MEASURED_RUNS {
                facts.measured += 1;
                for file in fs::read_dir(directory).into_iter().flatten().flatten() {
                    if let Ok(metadata) = file.metadata()
                        && metadata.is_file()
                        && seen.insert(identity(&metadata, &file.path()))
                    {
                        facts.run_bytes += metadata.len();
                    }
                }
            }
        }
        let mut obs_checked = 0usize;
        for file in fs::read_dir(state.join("observations"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = file.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                facts.corrupt_observations += 1;
                continue;
            };
            if !metadata.is_file() || metadata.len() == 0 {
                facts.corrupt_observations += 1;
                continue;
            }
            if obs_checked < SCANNED_OBSERVATIONS {
                obs_checked += 1;
                if !observation_looks_valid_json(&path, metadata.len()) {
                    facts.corrupt_observations += 1;
                    continue;
                }
            }
            facts.observations += 1;
            facts.observation_bytes += metadata.len();
            let modified = metadata.modified().map_or(0, millis);
            facts.last_observation = facts.last_observation.max(Some(modified));
        }
        for name in ["index.bin", "index.json"] {
            let path = state.join(name);
            if let Ok(metadata) = fs::symlink_metadata(&path) {
                facts.index_bytes = Some(metadata.len());
                facts.index_saved = metadata.modified().ok().map(millis);
                facts.index_format = Some(name);
                if metadata.is_file() {
                    facts.inspect_index(&path, name, metadata.len());
                } else {
                    facts.index_corrupt = true;
                }
                break;
            }
        }
        facts.inspect_lookup(state);
        let activity_path = state.join("activity.json");
        let activity = match fs::symlink_metadata(&activity_path) {
            Ok(meta) if meta.is_file() => {
                match read_regular_bytes_nofollow(&activity_path, MAX_STATE_JSON_BYTES)
                    .and_then(|bytes| serde_json::from_slice::<Activity>(&bytes).ok())
                {
                    Some(activity) => activity,
                    None => {
                        facts.activity_corrupt = true;
                        Activity::default()
                    }
                }
            }
            Ok(_) => {
                facts.activity_corrupt = true;
                Activity::default()
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Activity::default(),
            Err(_) => {
                facts.activity_corrupt = true;
                Activity::default()
            }
        };
        facts.passed_through = activity.bypasses.values().sum();
        facts.left = activity.permission_leaves;
        facts.collect_proxy(state);
        facts
    }

    /// Read-only header inspection for `.justless/index.bin` (28 bytes) or
    /// legacy `.justless/index.json` (first 512 bytes). Never follows symlinks,
    /// never blocks on FIFOs, never takes locks, and never rebuilds the index.
    fn inspect_index(&mut self, path: &Path, name: &str, file_len: u64) {
        let Ok(file) = justless_core::text::open_regular_nofollow(path) else {
            return;
        };
        if name == "index.bin" {
            let mut hdr = Vec::with_capacity(INDEX_BIN_HEADER_BYTES);
            if file
                .take(INDEX_BIN_HEADER_BYTES as u64)
                .read_to_end(&mut hdr)
                .is_err()
                || hdr.len() < INDEX_BIN_HEADER_BYTES
                || &hdr[0..4] != INDEX_BIN_MAGIC
            {
                self.index_corrupt = true;
                return;
            }
            let format_version = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
            let schema_version = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
            let fast_len = u64::from_le_bytes(hdr[20..28].try_into().unwrap());
            self.index_format_version = Some(format_version);
            self.index_schema_version = Some(schema_version);
            if (INDEX_BIN_HEADER_BYTES as u64).saturating_add(fast_len) > file_len {
                self.index_corrupt = true;
            } else if format_version != INDEX_BIN_FORMAT_VERSION
                || schema_version != justless_graph::index::VERSION
            {
                self.index_stale = true;
            }
            return;
        }
        let mut head = Vec::new();
        if file
            .take(INDEX_JSON_HEADER_SCAN)
            .read_to_end(&mut head)
            .is_ok()
            && let Ok(text) = std::str::from_utf8(&head)
            && let Some(version) = parse_json_u32_field(text, "version")
        {
            self.index_schema_version = Some(version);
            if version != justless_graph::index::VERSION {
                self.index_stale = true;
            }
        }
    }

    /// Read-only header inspection for `.justless/lookup/manifest.bin` (40 bytes)
    /// and each referenced segment header (108 bytes). Never follows symlinks,
    /// never blocks on FIFOs, never takes `lookup.lock`, and never rebuilds or
    /// creates `.justless/`.
    fn inspect_lookup(&mut self, state: &Path) {
        let lookup_dir = state.join("lookup");
        let Ok(dir_meta) = fs::symlink_metadata(&lookup_dir) else {
            return;
        };
        if !dir_meta.is_dir() {
            return;
        }
        let manifest_path = lookup_dir.join("manifest.bin");
        let manifest_meta = match fs::symlink_metadata(&manifest_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // Missing manifest alongside leftover `.seg` files indicates an incomplete or
                // corrupt lookup store.
                let mut orphan_bytes = 0u64;
                let mut found_orphan = false;
                for entry in fs::read_dir(&lookup_dir).into_iter().flatten().flatten() {
                    if entry.path().extension().is_some_and(|ext| ext == "seg") {
                        found_orphan = true;
                        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                            orphan_bytes = orphan_bytes.saturating_add(meta.len());
                        }
                    }
                }
                if found_orphan {
                    self.lookup_bytes = Some(orphan_bytes);
                    self.lookup_corrupt = true;
                }
                return;
            }
            Err(_) => {
                self.lookup_bytes = Some(0);
                self.lookup_corrupt = true;
                return;
            }
        };
        self.lookup_saved = manifest_meta.modified().ok().map(millis);
        if !manifest_meta.is_file() {
            self.lookup_bytes = Some(manifest_meta.len());
            self.lookup_corrupt = true;
            return;
        }
        let mut total_bytes = manifest_meta.len();
        self.lookup_bytes = Some(total_bytes);
        let Ok(file) = justless_core::text::open_regular_nofollow(&manifest_path) else {
            self.lookup_corrupt = true;
            return;
        };
        let mut hdr = Vec::with_capacity(LOOKUP_MANIFEST_HEADER_BYTES);
        if file
            .take(LOOKUP_MANIFEST_HEADER_BYTES as u64)
            .read_to_end(&mut hdr)
            .is_err()
            || hdr.len() < LOOKUP_MANIFEST_HEADER_BYTES
            || manifest_meta.len() < LOOKUP_MANIFEST_MIN_BYTES
            || &hdr[0..4] != LOOKUP_MANIFEST_MAGIC
        {
            self.lookup_corrupt = true;
            return;
        }
        let lookup_ver = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let index_ver = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let base_gen = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
        let delta_gen = u64::from_le_bytes(hdr[20..28].try_into().unwrap());
        let logs_gen = u64::from_le_bytes(hdr[28..36].try_into().unwrap());
        let file_count = u32::from_le_bytes(hdr[36..40].try_into().unwrap());
        self.lookup_version = Some(lookup_ver);
        self.lookup_index_version = Some(index_ver);
        self.lookup_files = Some(file_count);
        if lookup_ver != LOOKUP_VERSION || index_ver != justless_graph::index::VERSION {
            self.lookup_stale = true;
        }
        for (kind, generation) in [("base", base_gen), ("delta", delta_gen), ("logs", logs_gen)] {
            if generation == 0 {
                continue;
            }
            let seg_path = lookup_dir.join(format!("{kind}-{generation}.seg"));
            let Ok(seg_meta) = fs::symlink_metadata(&seg_path) else {
                self.lookup_corrupt = true;
                continue;
            };
            if !seg_meta.is_file() {
                self.lookup_corrupt = true;
                continue;
            }
            total_bytes = total_bytes.saturating_add(seg_meta.len());
            let Ok(seg_file) = justless_core::text::open_regular_nofollow(&seg_path) else {
                self.lookup_corrupt = true;
                continue;
            };
            let mut seg_hdr = Vec::with_capacity(LOOKUP_SEGMENT_HEADER_BYTES);
            if seg_file
                .take(LOOKUP_SEGMENT_HEADER_BYTES as u64)
                .read_to_end(&mut seg_hdr)
                .is_err()
                || seg_hdr.len() < LOOKUP_SEGMENT_HEADER_BYTES
                || &seg_hdr[0..4] != LOOKUP_SEGMENT_MAGIC
            {
                self.lookup_corrupt = true;
                continue;
            }
            let seg_ver = u32::from_le_bytes(seg_hdr[4..8].try_into().unwrap());
            if seg_ver != LOOKUP_VERSION {
                self.lookup_stale = true;
                if self.lookup_stale_segment.is_none() {
                    self.lookup_stale_segment = Some((format!("{kind}-{generation}.seg"), seg_ver));
                }
                continue;
            }
            let files = u32::from_le_bytes(seg_hdr[8..12].try_into().unwrap());
            let chunks = u32::from_le_bytes(seg_hdr[12..16].try_into().unwrap());
            let terms = u32::from_le_bytes(seg_hdr[16..20].try_into().unwrap());
            let offsets: [u64; 6] = std::array::from_fn(|slot| {
                let start = 20 + 8 * slot;
                u64::from_le_bytes(seg_hdr[start..start + 8].try_into().unwrap())
            });
            let bad_offsets = offsets[0] != LOOKUP_SEGMENT_HEADER_BYTES as u64
                || !offsets.windows(2).all(|pair| pair[0] <= pair[1])
                || offsets[5] != seg_meta.len();
            let bad_sections = !bad_offsets
                && ((offsets[2] - offsets[1]) != u64::from(chunks) * LOOKUP_SEGMENT_ROW_BYTES
                    || (offsets[3] - offsets[2]) != u64::from(terms) * LOOKUP_SEGMENT_ENTRY_BYTES
                    || u64::from(files) > (offsets[1] - offsets[0]));
            if bad_offsets || bad_sections {
                self.lookup_corrupt = true;
            }
        }
        self.lookup_bytes = Some(total_bytes);
    }

    /// Bounded read-only scan of recent `.justless/proxy/requests-*.jsonl` files
    /// for prompt-cache prefix drifts and clearing refusals. Never acquires locks
    /// or creates files.
    fn collect_proxy(&mut self, state: &Path) {
        #[derive(Deserialize)]
        struct ProxyDrift {
            #[serde(default)]
            section: String,
            #[serde(default)]
            reason: String,
        }
        #[derive(Deserialize)]
        struct ProxyRecord<'a> {
            #[serde(default)]
            ts: u64,
            #[serde(default, borrow)]
            mode: Cow<'a, str>,
            #[serde(default, borrow)]
            model: Option<Cow<'a, str>>,
            #[serde(default)]
            prefix_drift: Option<ProxyDrift>,
        }
        let proxy_dir = state.join("proxy");
        let Ok(listing) = fs::read_dir(&proxy_dir) else {
            return;
        };
        let since_ms = now_ms().saturating_sub(PROXY_RECENT_DAYS * 86_400_000);
        let first_file = format!("requests-{}.jsonl", &utc_date(since_ms)[..7]);
        let mut files: Vec<String> = listing
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                (name.starts_with("requests-")
                    && name.ends_with(".jsonl")
                    && name.as_str() >= first_file.as_str())
                .then_some(name)
            })
            .collect();
        if files.is_empty() {
            return;
        }
        files.sort_unstable();
        let skip = files.len().saturating_sub(PROXY_MAX_FILES);
        let mut line_buf = Vec::new();
        for name in files.into_iter().skip(skip) {
            let Ok(mut file) = justless_core::text::open_regular(&proxy_dir.join(&name)) else {
                continue;
            };
            let len = file.metadata().map_or(0, |meta| meta.len());
            let mut skipped_partial = false;
            if len > PROXY_SCAN_BYTES {
                if file.seek(SeekFrom::Start(len - PROXY_SCAN_BYTES)).is_err() {
                    continue;
                }
                skipped_partial = true;
            }
            let mut reader = BufReader::new(file.take(PROXY_SCAN_BYTES));
            if skipped_partial {
                line_buf.clear();
                if reader.read_until(b'\n', &mut line_buf).is_err() {
                    continue;
                }
            }
            loop {
                line_buf.clear();
                match reader.read_until(b'\n', &mut line_buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let Ok(record) = serde_json::from_slice::<ProxyRecord<'_>>(&line_buf) else {
                    continue;
                };
                if record.ts < since_ms {
                    continue;
                }
                self.proxy_requests = self.proxy_requests.saturating_add(1);
                if matches!(record.mode.as_ref(), "fallback" | "refused") {
                    self.proxy_refusals = self.proxy_refusals.saturating_add(1);
                    if let Some(model) = record.model.as_deref().filter(|m| !m.is_empty()) {
                        self.proxy_refused_models.insert(model.to_owned());
                    }
                }
                if let Some(drift) = record.prefix_drift {
                    self.proxy_prefix_drifts = self.proxy_prefix_drifts.saturating_add(1);
                    *self
                        .proxy_drift_causes
                        .entry((drift.section, drift.reason))
                        .or_insert(0) += 1;
                }
            }
        }
    }

    fn proxy_check(&self, justless: &str) -> Option<Check> {
        if self.proxy_prefix_drifts == 0 && self.proxy_refusals == 0 {
            return None;
        }
        let mut parts = Vec::new();
        if self.proxy_prefix_drifts > 0 {
            let mut causes: Vec<(&(String, String), &u64)> =
                self.proxy_drift_causes.iter().collect();
            causes.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            let top: Vec<String> = causes
                .into_iter()
                .take(3)
                .filter_map(|((section, reason), count)| {
                    let label = match (section.is_empty(), reason.is_empty()) {
                        (false, false) => format!("{section} {reason}"),
                        (false, true) => section.clone(),
                        (true, false) => reason.clone(),
                        (true, true) => return None,
                    };
                    Some(format!("{label} ×{count}"))
                })
                .collect();
            let detail = if top.is_empty() {
                String::new()
            } else {
                format!(" ({})", top.join(", "))
            };
            parts.push(format!(
                "{} in the last {PROXY_RECENT_DAYS} days{detail}",
                plural(self.proxy_prefix_drifts as usize, "prefix drift"),
            ));
        }
        if self.proxy_refusals > 0 {
            let models = if self.proxy_refused_models.is_empty() {
                String::new()
            } else {
                let names: Vec<&str> = self
                    .proxy_refused_models
                    .iter()
                    .take(3)
                    .map(String::as_str)
                    .collect();
                format!(" ({})", names.join(", "))
            };
            parts.push(format!(
                "{} in the last {PROXY_RECENT_DAYS} days{models}",
                plural(self.proxy_refusals as usize, "clearing refusal"),
            ));
        }
        Some(Check::warn(format!(
            "Proxy: {} — run `{justless} stats` for details.",
            parts.join("; ")
        )))
    }

    fn runs_check(&self) -> Check {
        if self.runs == 0 {
            let mut message = String::from("No captured runs yet.");
            if self.passed_through > 0 {
                let _ = write!(
                    message,
                    " Hooks passed {} through unchanged.",
                    plural(self.passed_through as usize, "command")
                );
            }
            return Check::info(message);
        }
        let mut message = format!("Runs: {} captured", self.runs);
        if self.scanned < self.runs {
            let _ = write!(
                message,
                "; {} of the newest {} routed by hooks",
                self.hook_runs, self.scanned
            );
        } else {
            let _ = write!(message, ", {} routed by hooks", self.hook_runs);
        }
        match &self.last_hook_run {
            Some((when, label)) => {
                let _ = write!(message, ", the last {} ({label})", ago(*when));
            }
            None => {
                if let Some(when) = self.last_run {
                    let _ = write!(message, "; last run {}", ago(when));
                }
            }
        }
        if self.passed_through > 0 {
            let _ = write!(
                message,
                ". Hooks passed {} through unchanged",
                plural(self.passed_through as usize, "other command")
            );
        }
        Check::ok(message)
    }

    fn archive_check(&self, limits: Option<(usize, u64)>) -> Check {
        let at_least = if self.measured < self.runs {
            "at least "
        } else {
            ""
        };
        let observations = if self.observations > 0 {
            format!(
                ", and {} in {}",
                human_bytes(self.observation_bytes),
                plural(self.observations, "retired tool result")
            )
        } else {
            String::new()
        };
        match limits {
            None => Check::info(format!(
                "Archive: {at_least}{} of run output{observations}. Justless deletes none of it; remove old run directories under .justless/runs/ to reclaim space.",
                human_bytes(self.run_bytes)
            )),
            Some((max_runs, max_bytes)) => {
                let over_runs = self.runs > max_runs || self.run_bytes > max_bytes;
                let over_obs = self.observation_bytes > max_bytes;
                let over = over_runs || over_obs;
                let note = match (over_runs, over_obs) {
                    (true, true) => {
                        ". The next run removes the oldest runs over the limit; .justless/observations/ also exceeds max_archive_bytes — remove old files under .justless/observations/ to reclaim space."
                    }
                    (true, false) => ". The next run removes the oldest runs over the limit.",
                    (false, true) => {
                        ". .justless/observations/ exceeds max_archive_bytes; remove old files under .justless/observations/ to reclaim space."
                    }
                    (false, false) => "",
                };
                Check::new(
                    if over { Status::Warn } else { Status::Ok },
                    format!(
                        "Archive: {} of max_runs {max_runs}, {at_least}{} of max_archive_bytes {}{observations}{note}",
                        plural(self.runs, "run"),
                        human_bytes(self.run_bytes),
                        human_bytes(max_bytes),
                    ),
                )
            }
        }
    }

    fn json(&self) -> Value {
        json!({
            "runs": self.runs,
            "runs_scanned": self.scanned,
            "hook_routed_runs": self.hook_runs,
            "last_run_ms": self.last_run,
            "last_hook_routed_run_ms": self.last_hook_run.as_ref().map(|(when, _)| when),
            "last_hook_routed_label": self.last_hook_run.as_ref().map(|(_, label)| label),
            "hook_pass_through": self.passed_through,
            "hook_left_by_permissions": self.left,
            "run_bytes": self.run_bytes,
            "runs_measured": self.measured,
            "corrupt_runs": self.corrupt_runs,
            "observations": self.observations,
            "observation_bytes": self.observation_bytes,
            "last_observation_ms": self.last_observation,
            "corrupt_observations": self.corrupt_observations,
            "activity_corrupt": self.activity_corrupt,
            "index_bytes": self.index_bytes,
            "index_saved_ms": self.index_saved,
            "index_format": self.index_format,
            "index_format_version": self.index_format_version,
            "index_schema_version": self.index_schema_version,
            "expected_index_schema_version": justless_graph::index::VERSION,
            "index_stale": self.index_stale,
            "index_corrupt": self.index_corrupt,
            "lookup_bytes": self.lookup_bytes,
            "lookup_saved_ms": self.lookup_saved,
            "lookup_version": self.lookup_version,
            "expected_lookup_version": LOOKUP_VERSION,
            "lookup_index_version": self.lookup_index_version,
            "lookup_files": self.lookup_files,
            "lookup_stale_segment": self
                .lookup_stale_segment
                .as_ref()
                .map(|(segment, version)| json!({"segment": segment, "version": version})),
            "lookup_stale": self.lookup_stale,
            "lookup_corrupt": self.lookup_corrupt,
            "proxy_requests": self.proxy_requests,
            "proxy_prefix_drifts": self.proxy_prefix_drifts,
            "proxy_refusals": self.proxy_refusals,
        })
    }
}

#[cfg(unix)]
mod platform {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    /// A key that is the same for every hard link to one file.
    pub(super) fn identity(metadata: &fs::Metadata, _: &Path) -> (u64, u64, PathBuf) {
        (metadata.dev(), metadata.ino(), PathBuf::new())
    }

    /// Whether a directory grants any access to other users.
    pub(super) fn shared(metadata: &fs::Metadata) -> bool {
        metadata.permissions().mode() & 0o077 != 0
    }

    /// Whether `path` belongs to another user than the project root does.
    pub(super) fn foreign(path: &Path, root: &Path) -> bool {
        matches!((fs::metadata(path), fs::metadata(root)), (Ok(p), Ok(r)) if p.uid() != r.uid())
    }

    pub(super) fn executable(path: &Path) -> bool {
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
}

#[cfg(not(unix))]
mod platform {
    use std::fs;
    use std::path::{Path, PathBuf};

    pub(super) fn identity(_: &fs::Metadata, path: &Path) -> (u64, u64, PathBuf) {
        (0, 0, path.to_path_buf())
    }

    pub(super) fn shared(_: &fs::Metadata) -> bool {
        false
    }

    pub(super) fn foreign(_: &Path, _: &Path) -> bool {
        false
    }

    pub(super) fn executable(path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

use platform::{executable, foreign, identity, shared};

/// Whether this user can create files in a directory, or open a file for
/// reading and writing.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn writable(path: &Path) -> bool {
    use rustix::fs::{Access, access};
    let mode = if path.is_dir() {
        Access::WRITE_OK | Access::EXEC_OK
    } else {
        Access::READ_OK | Access::WRITE_OK
    };
    access(path, mode).is_ok()
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn writable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|metadata| !metadata.permissions().readonly())
}

// ---------------------------------------------------------------------------
// Programs on PATH

/// Each executable named `program` on PATH, in PATH order, one per distinct file.
fn on_path(program: &str) -> Vec<PathBuf> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for directory in std::env::split_paths(&path).filter(|directory| directory.is_absolute()) {
        for suffix in SUFFIXES {
            let candidate = directory.join(format!("{program}{suffix}"));
            if executable(&candidate) {
                let canonical = candidate
                    .canonicalize()
                    .unwrap_or_else(|_| candidate.clone());
                if seen.insert(canonical) {
                    found.push(candidate);
                }
                break;
            }
        }
    }
    found
}

fn same_file(path: &Path, canonical: Option<&Path>) -> bool {
    canonical.is_some_and(|canonical| path.canonicalize().is_ok_and(|path| path == canonical))
}

/// The version another `justless` reports, and the build revision a current one
/// adds on the next line, waiting at most two seconds. Lines are read on a helper
/// thread, because a process it starts can keep the pipe open after it exits.
fn version_of(binary: &Path) -> Option<(String, Option<String>)> {
    let mut child = Process::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout.take(4096));
        for _ in 0..2 {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || sender.send(line).is_err() {
                break;
            }
        }
    });
    let line = receiver.recv_timeout(Duration::from_secs(2));
    // Both lines arrive in one write, so an older copy only costs this wait when
    // a child keeps the pipe open.
    let next = line
        .is_ok()
        .then(|| receiver.recv_timeout(Duration::from_millis(200)).ok())
        .flatten();
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    let line = line.ok()?;
    let version = line.trim().strip_prefix("justless ")?.trim();
    let revision = next
        .as_deref()
        .and_then(|next| next.trim().strip_prefix("revision "))
        .map(str::trim)
        .filter(|id| matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned);
    (!version.is_empty()).then(|| (version.to_owned(), revision))
}

// ---------------------------------------------------------------------------
// Formatting

fn quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    shlex::try_quote(&text).map_or_else(|_| text.to_string(), |quoted| quoted.into_owned())
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn ago(ms: u64) -> String {
    let seconds = now_ms().saturating_sub(ms) / 1000;
    match seconds {
        0..60 => format!("{seconds}s ago"),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

use justless_core::text::plural_s as plural;

fn plural_word(count: usize, noun: &str) -> String {
    if count == 1 {
        noun.to_owned()
    } else {
        format!("{noun}s")
    }
}

/// `a`, `a and b`, or `a, b and c`.
fn list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let items: Vec<&str> = items.collect();
    match items.split_last() {
        None => String::new(),
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

/// What Justless knows beyond this project: the global hooks and whether they
/// serve `project`, the project registry and the registered projects whose own
/// settings run Justless hooks. Reads only.
fn machine_section(project: Option<&Workspace>) -> Section {
    let mut section = Section::new("machine", "This machine");
    section.checks.extend(global_checks(project));
    let Some(home) = justless_core::registry::home() else {
        return section;
    };
    let file = home.join("projects.json");
    let projects = justless_core::registry::projects();
    section.push(Check::info(if projects.is_empty() {
        format!(
            "Project registry: none yet at {}. Justless lists each project there as it uses it, for `stats --all` and finding runs from another project.",
            file.display()
        )
    } else {
        format!(
            "Project registry: {} at {}",
            plural(projects.len(), "project"),
            file.display()
        )
    }));
    let hooked = hooked_projects();
    if !hooked.is_empty() {
        const SHOWN: usize = 8;
        let mut names: Vec<String> = hooked
            .iter()
            .take(SHOWN)
            .map(|(root, files)| format!("{} ({})", root.display(), files.join(", ")))
            .collect();
        if hooked.len() > SHOWN {
            names.push(format!("and {} more", hooked.len() - SHOWN));
        }
        section.push(Check::info(format!(
            "Projects with Justless hooks: {}",
            names.join("; ")
        )));
    }
    section
}

/// Bounded, non-following regular-file read that never blocks on FIFOs and
/// caps memory usage for small state JSON files (`record.json`, `activity.json`).
fn read_regular_bytes_nofollow(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let file = justless_core::text::open_regular_nofollow(path).ok()?;
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= cap).then_some(bytes)
}

/// O(1) read-only check that an archived observation `.json` file opens as a
/// regular non-symlink file and starts/ends with plausible JSON delimiters.
/// Avoids loading megabyte archives into memory while catching truncated or
/// garbage files without ever blocking on FIFOs.
fn observation_looks_valid_json(path: &Path, len: u64) -> bool {
    const EDGE: usize = 64;
    let Ok(mut file) = justless_core::text::open_regular_nofollow(path) else {
        return false;
    };
    let mut head = [0u8; EDGE];
    let head_len = match file.read(&mut head) {
        Ok(n) if n > 0 => n,
        _ => return false,
    };
    let Some(&first) = head[..head_len].iter().find(|b| !b.is_ascii_whitespace()) else {
        return false;
    };
    let tail_slice = if len <= EDGE as u64 {
        &head[..head_len]
    } else {
        let mut tail = [0u8; EDGE];
        if file.seek(SeekFrom::Start(len - EDGE as u64)).is_err() {
            return false;
        }
        let Ok(n) = file.read(&mut tail) else {
            return false;
        };
        let Some(&last) = tail[..n].iter().rev().find(|b| !b.is_ascii_whitespace()) else {
            return false;
        };
        return valid_json_delimiters(first, last);
    };
    let Some(&last) = tail_slice.iter().rev().find(|b| !b.is_ascii_whitespace()) else {
        return false;
    };
    valid_json_delimiters(first, last)
}

fn valid_json_delimiters(first: u8, last: u8) -> bool {
    match first {
        b'"' => last == b'"',
        b'{' => last == b'}',
        b'[' => last == b']',
        b't' | b'f' => last == b'e',
        b'n' => last == b'l',
        b'-' | b'0'..=b'9' => last.is_ascii_digit(),
        _ => false,
    }
}

/// Extracts a shallow unsigned integer JSON field (such as `"version": 27`)
/// from a bounded prefix without loading the whole file.
fn parse_json_u32_field(prefix: &str, key: &str) -> Option<u32> {
    let needle = format!("\"{key}\"");
    let (_, after_key) = prefix.split_once(&needle)?;
    let after_colon = after_key.trim_start().strip_prefix(':')?.trim_start();
    let digits: String = after_colon
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then(|| digits.parse().ok()).flatten()
}

/// The registered projects whose own client settings run Justless hooks, with
/// the files that do, for `doctor`. Reads only.
fn hooked_projects() -> Vec<(PathBuf, Vec<String>)> {
    let mut found = Vec::new();
    for entry in justless_core::registry::projects() {
        let files: Vec<String> = justless_hooks::agents::AGENTS
            .iter()
            .filter(|(_, agent)| agent.has_hooks())
            .map(|(_, agent)| agent.hook_file())
            .filter(|file| {
                justless_hooks::global::read_project_file(&entry.root.join(file)).is_some_and(
                    |text| {
                        text.contains("justless hook-")
                            || text.starts_with("// Managed by Justless.")
                    },
                )
            })
            .map(|file| file.display().to_string())
            .collect();
        if !files.is_empty() {
            found.push((entry.root, files));
        }
    }
    found
}

/// The global hooks `init --global` installs: present, current, duplicated by
/// other Justless hooks in the same user file, and whether they serve `project`.
fn global_checks(project: Option<&Workspace>) -> Vec<Check> {
    let installed = justless_hooks::global::installed();
    if installed.is_empty() {
        return vec![Check::info(
            "Global hooks: none. `justless init --global` adds opt-in user-level hooks for Claude Code, Codex, Antigravity CLI, Cursor, Gemini CLI, OpenCode and Windsurf that work in every project.",
        )];
    }
    let mut checks = Vec::new();
    for hooks in &installed {
        let file = hooks.file.display();
        let name = justless_hooks::global::name(hooks.agent);
        let is_opencode = hooks.agent == Agent::OpenCode;
        // Setup stops on a file it cannot read or update, so the fix starts by hand.
        if let Some(problem) = &hooks.broken {
            let fix = if is_opencode {
                if problem.contains("regular file") {
                    format!(
                        "Replace the link at {file} with a regular file or remove it, then run `justless init --global --agent {name}`"
                    )
                } else {
                    format!(
                        "Move or remove the custom plugin at {file}, then run `justless init --global --agent {name}`"
                    )
                }
            } else {
                format!(
                    "Fix what stops setup in {file}, which it reads as a regular file of plain JSON without comments or trailing commas, then run `justless init --global --agent {name}`"
                )
            };
            checks.push(
                Check::warn(format!(
                    "Global hooks for {}: setup cannot read or update {file}: {problem}",
                    hooks.label
                ))
                .manual_fix(fix),
            );
        }
        if hooks.global > 0 {
            let what = if is_opencode {
                "plugin".to_owned()
            } else {
                plural(hooks.global, "handler")
            };
            checks.push(Check::ok(format!(
                "Global hooks for {}: {what} in {file}",
                hooks.label,
            )));
        }
        if hooks.incomplete {
            let message = if is_opencode {
                format!("{file} is from another version of Justless")
            } else {
                format!(
                    "{file} lacks global {} hooks this version adds",
                    hooks.label
                )
            };
            checks.push(
                Check::warn(message).cmd_fix(format!("justless init --global --agent {name}")),
            );
        }
        if hooks.plain > 0 {
            if is_opencode {
                let check = Check::warn(format!(
                    "{file} is a project plugin rather than the global one"
                ));
                checks.push(if hooks.broken.is_some() {
                    check.manual_fix(format!(
                        "Replace {file} with a regular file or remove it, then run `justless init --global --agent {name}`"
                    ))
                } else {
                    check.cmd_fix(format!("justless init --global --agent {name}"))
                });
            } else {
                let both = if hooks.global > 0 {
                    " as well as the global ones, so a command can be handled twice"
                } else if project
                    .is_some_and(|ws| justless_hooks::global::hooked_at(hooks.agent, &ws.root))
                {
                    " while this project also has its own hooks, so a command can be handled twice"
                } else {
                    ""
                };
                checks.push(
                    Check::warn(format!(
                        "{file} runs {} without --global{both}. Such a handler serves the directory the client starts in, not the project of each call",
                        plural(hooks.plain, "Justless hook")
                    ))
                    .manual_fix(format!(
                        "Remove the `justless hook-{name}` handlers without --global from {file}, then run `justless init --global --agent {name}`"
                    )),
                );
            }
        }
        let Some(workspace) = project.filter(|_| hooks.global > 0) else {
            continue;
        };
        use justless_hooks::global::Skip;
        let label = hooks.label;
        checks.push(Check::info(
            match justless_hooks::global::skip(hooks.agent, None, &workspace.cwd, workspace) {
                Some(Skip::OptedOut) => format!(
                    "This project sets global_hooks = false, so the global {label} hooks leave it alone"
                ),
                Some(Skip::Unreadable) => format!(
                    "This project's .justless.toml fails to load, so the global {label} hooks leave it alone"
                ),
                Some(Skip::ProjectHooks) => format!(
                    "This project's own {label} hooks take precedence, so the global ones leave it alone"
                ),
                Some(Skip::Unmarked) => format!(
                    "The global {label} hooks leave this folder alone: neither it nor a parent has .git, .justless/, .justless.toml or a project file"
                ),
                Some(Skip::Outside) => format!(
                    "The global {label} hooks leave this folder alone: it is the home directory, the filesystem root, a temporary directory or a client's config directory"
                ),
                None => format!("The global {label} hooks serve this project"),
            },
        ));
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drifted_matcher_and_a_lost_guard_are_problems() {
        let fresh: Value =
            serde_json::from_str(&agents::fresh_hooks(Agent::Copilot).unwrap()).unwrap();
        let (group, expected) = expected_hooks(&fresh).unwrap();
        let mut config = fresh.clone();
        let entry = &mut config["hooks"]["preToolUse"][0];
        entry["matcher"] = json!("shell");
        entry["bash"] = json!("justless hook-copilot before-command");
        entry["timeoutSec"] = json!(30);
        let audit = audit_config(Agent::Copilot, &config, &group, &expected);
        assert!(audit.missing.is_empty());
        let severe: Vec<(&str, bool)> = audit
            .drift
            .iter()
            .map(|drift| (drift.key.as_str(), drift.severe))
            .collect();
        assert_eq!(
            severe,
            [("matcher", true), ("bash", true), ("timeoutSec", false)]
        );
    }

    #[test]
    fn instruction_blocks_are_judged_like_setup() {
        let (start, end, template) = agents::instruction_block();
        let state = |text: &str| match block_state(text) {
            Block::Absent => "absent",
            Block::Current => "current",
            Block::Stale => "stale",
            Block::Broken(_) => "broken",
        };
        assert_eq!(state("# Notes\n"), "absent");
        assert_eq!(state(&format!("# Notes\n\n{template}\n")), "current");
        assert_eq!(state(&format!("{start}\nold text\n{end}\n")), "stale");
        assert_eq!(state(&format!("{start}\nno end\n")), "broken");
        assert_eq!(state(&format!("{template}\n{template}\n")), "broken");
    }

    #[test]
    fn archive_limits_compare_runs_and_bytes() {
        let facts = Facts {
            runs: 250,
            measured: 250,
            run_bytes: 300 << 20,
            ..Facts::default()
        };
        let check = facts.archive_check(Some((200, 256 << 20)));
        assert!(check.status == Status::Warn, "{}", check.message);
        assert!(check.message.contains("250 runs of max_runs 200"));
        let check = facts.archive_check(Some((500, 1 << 30)));
        assert!(check.status == Status::Ok, "{}", check.message);
        let check = facts.archive_check(None);
        assert!(check.status == Status::Info);
        assert!(check.message.contains("Justless deletes none of it"));
    }

    /// Fails once `.justless.toml` accepts archive limits while doctor still
    /// reports that Justless keeps every run.
    #[test]
    fn retention_follows_the_archive_settings() {
        for (text, key) in [
            ("max_runs = 7", "max_runs"),
            ("max_archive_bytes = 1048576", "max_archive_bytes"),
        ] {
            if let Ok(settings) = toml_edit::de::from_str::<Settings>(text) {
                assert!(
                    retention(&settings).is_some(),
                    "Settings accepts {key}, so retention() must report the archive limits"
                );
            }
        }
    }

    #[test]
    fn a_matcher_that_still_selects_every_target_is_a_warning() {
        let want = json!("^Bash$");
        for have in ["Bash", "Bash|Read", ".*", "^Bash", "*", ""] {
            assert!(selects(Some(&json!(have)), Some(&want)), "{have}");
        }
        assert!(selects(None, Some(&want)));
        for have in ["Read", "bash", "^Shell$"] {
            assert!(!selects(Some(&json!(have)), Some(&want)), "{have}");
        }
        // Every name the setup matcher selects must still be selected.
        let want = json!("^(Grep|Glob)$");
        assert!(selects(Some(&json!("Grep|Glob")), Some(&want)));
        assert!(selects(Some(&json!("^G")), Some(&want)));
        assert!(!selects(Some(&json!("Grep")), Some(&want)));
        // A plain matcher, as Cursor and Copilot get, may be compared as a name.
        assert!(!selects(Some(&json!("^Shell$")), Some(&json!("Shell"))));
        assert!(selects(Some(&json!("*")), None));
        assert!(!selects(Some(&json!("startup")), None));
    }

    #[test]
    fn hooks_that_call_justless_by_path_are_present() {
        assert_eq!(
            unqualified("/opt/my tools/justless hook-claude after-read").1,
            None,
            "an unquoted path with a space is two words"
        );
        let (bare, path) = unqualified("'/opt/my tools/justless' hook-claude after-read");
        assert_eq!(bare, "justless hook-claude after-read");
        assert_eq!(path.as_deref(), Some("/opt/my tools/justless"));
        assert_eq!(
            unqualified("~/.cargo/bin/justless hook-copilot before-command || true").0,
            "justless hook-copilot before-command || true"
        );
        assert_eq!(unqualified("notjustless hook-claude x").1, None);

        // Every fresh hook file is understood and current, as it is or with
        // justless called by path.
        for (name, agent) in AGENTS {
            if agent == Agent::OpenCode || !agent.has_hooks() {
                continue;
            }
            let fresh = agents::fresh_hooks(agent).unwrap();
            let (group, expected) = expected_hooks(&serde_json::from_str(&fresh).unwrap()).unwrap();
            assert!(!expected.is_empty(), "{name}");
            let by_path = fresh.replace("\"justless hook-", "\"/opt/bin/justless hook-");
            for (text, paths) in [(&fresh, &[][..]), (&by_path, &["/opt/bin/justless"])] {
                let case = format!("{name} {paths:?}");
                let config: Value = serde_json::from_str(text).unwrap();
                let audit = audit_config(agent, &config, &group, &expected);
                assert_eq!(audit.found, expected.len(), "{case}");
                assert!(
                    audit.missing.is_empty() && audit.unexpected.is_empty(),
                    "{case}"
                );
                assert!(audit.drift.is_empty(), "{case}: {}", audit.drift[0].key);
                assert!(audit.shape.is_none(), "{case}");
                assert_eq!(audit.paths, paths, "{case}");
            }
        }
    }

    #[test]
    fn state_checks_flag_broken_sessions_seen_and_lookup_directories() {
        for name in ["sessions", "seen", "lookup"] {
            assert!(STATE_DIRECTORIES.contains(&name), "{name}");
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let state = root.join(".justless");
            fs::create_dir_all(&state).unwrap();
            fs::write(state.join(".gitignore"), "*\n").unwrap();
            // A regular file where Justless expects a state subdirectory must fail.
            fs::write(state.join(name), "not a directory").unwrap();
            let workspace = Workspace::discover_from(&root).unwrap();
            let doctor = Doctor {
                workspace: &workspace,
                explicit_root: false,
                at_root: true,
            };
            let checks = doctor.state_checks(&Facts::default());
            assert!(
                checks.iter().any(|check| {
                    check.status == Status::Fail
                        && check.message.contains(&format!(".justless/{name}"))
                        && check.message.contains("is a file")
                }),
                "{name}: {:?}",
                checks.iter().map(|c| &c.message).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn claude_statusline_check_is_read_only_and_covers_all_states() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = Workspace::discover_from(&root).unwrap();
        let doctor = Doctor {
            workspace: &workspace,
            explicit_root: false,
            at_root: true,
        };

        let check = doctor.claude_statusline_check();
        assert!(check.status == Status::Info, "{}", check.message);
        assert!(
            check.message.contains("not configured"),
            "{}",
            check.message
        );
        assert!(!root.join(".justless").exists());

        let claude = root.join(".claude");
        fs::create_dir_all(&claude).unwrap();
        fs::write(
            claude.join("settings.json"),
            r#"{"statusLine":{"type":"command","command":"justless statusline"}}"#,
        )
        .unwrap();
        let check = doctor.claude_statusline_check();
        assert!(check.status == Status::Ok, "{}", check.message);
        assert!(
            check.message.contains(".claude/settings.json"),
            "{}",
            check.message
        );

        fs::write(
            claude.join("settings.local.json"),
            r#"{"statusLine":{"type":"command","command":"echo other"}}"#,
        )
        .unwrap();
        let check = doctor.claude_statusline_check();
        assert!(check.status == Status::Info, "{}", check.message);
        assert!(check.message.contains("shadowing"), "{}", check.message);
        assert!(
            check.message.contains(".claude/settings.local.json"),
            "{}",
            check.message
        );

        fs::write(claude.join("settings.local.json"), "{bad json").unwrap();
        let check = doctor.claude_statusline_check();
        assert!(check.status == Status::Warn, "{}", check.message);
        assert!(check.message.contains("cannot read"), "{}", check.message);
        assert!(!root.join(".justless").exists());
    }

    #[test]
    fn doctor_audits_windsurf_cline_and_roo_read_only() {
        let (_, _, block) = agents::instruction_block();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        fs::create_dir_all(root.join(".windsurf/rules")).unwrap();
        fs::write(
            root.join(".windsurf/rules/justless.md"),
            format!("{block}\n"),
        )
        .unwrap();
        fs::create_dir_all(root.join(".clinerules")).unwrap();
        fs::write(root.join(".clinerules/justless.md"), format!("{block}\n")).unwrap();
        fs::create_dir_all(root.join(".cline")).unwrap();
        fs::write(
            root.join(".cline/mcp.json"),
            r#"{"mcpServers":{"justless":{"command":"justless","args":["mcp"]}}}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join(".roo/rules")).unwrap();
        fs::write(root.join(".roo/rules/justless.md"), format!("{block}\n")).unwrap();
        fs::write(
            root.join(".roo/mcp.json"),
            r#"{"mcpServers":{"justless":{"command":"justless","args":["mcp"]}}}"#,
        )
        .unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let doctor = Doctor {
            workspace: &ws,
            explicit_root: true,
            at_root: true,
        };
        let report = doctor.report(Some(&root));
        assert!(
            !root.join(".justless").exists(),
            "doctor must stay read-only"
        );

        for (id, rules) in [
            ("windsurf", ".windsurf/rules/justless.md"),
            ("cline", ".clinerules/justless.md"),
            ("roo", ".roo/rules/justless.md"),
        ] {
            let section = report
                .sections
                .iter()
                .find(|s| s.id == id)
                .unwrap_or_else(|| panic!("missing section {id}"));
            assert!(
                section
                    .checks
                    .iter()
                    .any(|c| c.status == Status::Ok && c.message.contains(rules)),
                "{id}: {:?}",
                section
                    .checks
                    .iter()
                    .map(|c| &c.message)
                    .collect::<Vec<_>>()
            );
            assert!(
                !section.checks.iter().any(|c| c.status == Status::Fail),
                "{id}: {:?}",
                section
                    .checks
                    .iter()
                    .map(|c| &c.message)
                    .collect::<Vec<_>>()
            );
            if id == "windsurf" {
                assert!(
                    section.checks.iter().any(|c| c.status == Status::Warn
                        && c.message.contains("Hooks: none in .windsurf/hooks.json")),
                    "windsurf without hooks.json should warn: {:?}",
                    section
                        .checks
                        .iter()
                        .map(|c| &c.message)
                        .collect::<Vec<_>>()
                );
            } else {
                assert!(
                    !section
                        .checks
                        .iter()
                        .any(|c| c.message.contains("Hooks: none in")),
                    "{id} must not warn about missing hooks"
                );
                assert!(
                    !section
                        .checks
                        .iter()
                        .any(|c| c.message.contains("CLI not found on PATH")),
                    "{id} has no standalone CLI"
                );
            }
        }
        // With `.windsurf/hooks.json` installed, doctor reports all 3 hooks cleanly and stays read-only.
        fs::write(
            root.join(".windsurf/hooks.json"),
            agents::fresh_hooks(Agent::Windsurf).unwrap(),
        )
        .unwrap();
        let report_with_hooks = doctor.report(Some(&root));
        assert!(!root.join(".justless").exists());
        let ws_section = report_with_hooks
            .sections
            .iter()
            .find(|s| s.id == "windsurf")
            .expect("windsurf section");
        assert!(
            ws_section.checks.iter().any(|c| c.status == Status::Ok
                && c.message
                    .contains("Hooks: .windsurf/hooks.json has all 3 Justless hooks")),
            "{:?}",
            ws_section
                .checks
                .iter()
                .map(|c| &c.message)
                .collect::<Vec<_>>()
        );
        let mcp = report
            .sections
            .iter()
            .find(|s| s.id == "mcp")
            .expect("mcp section");
        assert!(
            mcp.checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message.contains(".cline/mcp.json"))
        );
        assert!(
            mcp.checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message.contains(".roo/mcp.json"))
        );

        // Legacy single-file `.clinerules` is also recognized read-only.
        let legacy = tempfile::tempdir().unwrap();
        let legacy_root = legacy.path().canonicalize().unwrap();
        fs::write(legacy_root.join("package.json"), "{}\n").unwrap();
        fs::write(
            legacy_root.join(".clinerules"),
            format!("# Custom\n\n{block}\n"),
        )
        .unwrap();
        let legacy_ws = Workspace::discover_from(&legacy_root).unwrap();
        let legacy_doctor = Doctor {
            workspace: &legacy_ws,
            explicit_root: true,
            at_root: true,
        };
        let legacy_report = legacy_doctor.report(Some(&legacy_root));
        assert!(!legacy_root.join(".justless").exists());
        let cline = legacy_report
            .sections
            .iter()
            .find(|s| s.id == "cline")
            .expect("cline section for legacy .clinerules");
        assert!(cline.checks.iter().any(|c| {
            c.status == Status::Ok
                && c.message
                    .contains(".clinerules has the current Justless block")
        }));
    }

    #[test]
    fn doctor_audits_kiro_and_kilo_read_only_and_detects_project_dirs() {
        let (_, _, block) = agents::instruction_block();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        fs::create_dir_all(root.join(".kiro/steering")).unwrap();
        fs::create_dir_all(root.join(".kiro/settings")).unwrap();
        fs::write(
            root.join(".kiro/steering/justless.md"),
            format!("{block}\n"),
        )
        .unwrap();
        fs::write(
            root.join(".kiro/settings/mcp.json"),
            r#"{"mcpServers":{"justless":{"command":"justless","args":["mcp"]}}}"#,
        )
        .unwrap();
        fs::create_dir_all(root.join(".kilocode/rules")).unwrap();
        fs::write(
            root.join(".kilocode/rules/justless.md"),
            format!("{block}\n"),
        )
        .unwrap();
        fs::write(
            root.join(".kilocode/mcp.json"),
            r#"{"mcpServers":{"justless":{"command":"justless","args":["mcp"]}}}"#,
        )
        .unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let doctor = Doctor {
            workspace: &ws,
            explicit_root: true,
            at_root: true,
        };
        let report = doctor.report(Some(&root));
        assert!(!root.join(".justless").exists());

        for (id, rules) in [
            ("kiro", ".kiro/steering/justless.md"),
            ("kilo", ".kilocode/rules/justless.md"),
        ] {
            let section = report
                .sections
                .iter()
                .find(|s| s.id == id)
                .unwrap_or_else(|| panic!("missing section {id}"));
            assert!(
                section
                    .checks
                    .iter()
                    .any(|c| c.status == Status::Ok && c.message.contains(rules)),
                "{id}: {:?}",
                section
                    .checks
                    .iter()
                    .map(|c| &c.message)
                    .collect::<Vec<_>>()
            );
            assert!(!section.checks.iter().any(|c| c.status == Status::Fail));
        }
        // With `.kiro/hooks/justless.json` installed, doctor reports both Kiro hooks cleanly.
        fs::create_dir_all(root.join(".kiro/hooks")).unwrap();
        fs::write(
            root.join(".kiro/hooks/justless.json"),
            agents::fresh_hooks(Agent::Kiro).unwrap(),
        )
        .unwrap();
        let report_with_hooks = doctor.report(Some(&root));
        assert!(!root.join(".justless").exists());
        let kiro_section = report_with_hooks
            .sections
            .iter()
            .find(|s| s.id == "kiro")
            .expect("kiro section");
        assert!(
            kiro_section.checks.iter().any(|c| c.status == Status::Ok
                && c.message
                    .contains("Hooks: .kiro/hooks/justless.json has both Justless hooks")),
            "{:?}",
            kiro_section
                .checks
                .iter()
                .map(|c| &c.message)
                .collect::<Vec<_>>()
        );
        let mcp = report
            .sections
            .iter()
            .find(|s| s.id == "mcp")
            .expect("mcp section");
        assert!(
            mcp.checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message.contains(".kiro/settings/mcp.json"))
        );
        assert!(
            mcp.checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message.contains(".kilocode/mcp.json"))
        );

        // Auto-detect `.kiro/` and `.kilo/` project directories even when CLIs are absent.
        let detect_dir = tempfile::tempdir().unwrap();
        let detect_root = detect_dir.path().canonicalize().unwrap();
        fs::create_dir_all(detect_root.join(".kiro")).unwrap();
        fs::create_dir_all(detect_root.join(".kilo")).unwrap();
        let profs = profiles();
        let no_clis = vec![None; profs.len()];
        assert_eq!(
            project_detected(&detect_root, &profs, &no_clis),
            vec!["kiro", "kilo"]
        );
    }

    #[test]
    fn state_checks_report_index_bin_worktree_seed_and_lossless_only_read_only() {
        // 1. `.justless/index.bin` size and format beat the small `index.json` stub;
        //    legacy `index.json`-only workspaces are labeled explicitly.
        let bin_dir = tempfile::tempdir().unwrap();
        let bin_root = bin_dir.path().canonicalize().unwrap();
        let bin_state = bin_root.join(".justless");
        fs::create_dir_all(&bin_state).unwrap();
        fs::write(bin_state.join(".gitignore"), "*\n").unwrap();
        let mut bin_payload = vec![0u8; 4096];
        bin_payload[0..4].copy_from_slice(INDEX_BIN_MAGIC);
        bin_payload[12..16].copy_from_slice(&INDEX_BIN_FORMAT_VERSION.to_le_bytes());
        bin_payload[16..20].copy_from_slice(&justless_graph::index::VERSION.to_le_bytes());
        bin_payload[20..28].copy_from_slice(&0u64.to_le_bytes());
        fs::write(bin_state.join("index.bin"), &bin_payload).unwrap();
        fs::write(
            bin_state.join("index.json"),
            "{\"cache\":\"index.bin\",\"version\":1}\n",
        )
        .unwrap();
        let bin_ws = Workspace::discover_from(&bin_root).unwrap();
        let bin_doctor = Doctor {
            workspace: &bin_ws,
            explicit_root: true,
            at_root: true,
        };
        let bin_facts = Facts::collect(&bin_ws.state);
        assert_eq!(bin_facts.index_bytes, Some(4096));
        assert_eq!(bin_facts.index_format, Some("index.bin"));
        assert_eq!(bin_facts.json()["index_format"], json!("index.bin"));
        let bin_checks = bin_doctor.state_checks(&bin_facts);
        assert!(
            bin_checks.iter().any(|c| {
                c.status == Status::Ok && c.message.starts_with("Index: 4.0 KB (index.bin)")
            }),
            "{:?}",
            bin_checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        let legacy_dir = tempfile::tempdir().unwrap();
        let legacy_root = legacy_dir.path().canonicalize().unwrap();
        let legacy_state = legacy_root.join(".justless");
        fs::create_dir_all(&legacy_state).unwrap();
        fs::write(legacy_state.join(".gitignore"), "*\n").unwrap();
        fs::write(legacy_state.join("index.json"), vec![b' '; 2048]).unwrap();
        let legacy_ws = Workspace::discover_from(&legacy_root).unwrap();
        let legacy_doctor = Doctor {
            workspace: &legacy_ws,
            explicit_root: true,
            at_root: true,
        };
        let legacy_facts = Facts::collect(&legacy_ws.state);
        assert_eq!(legacy_facts.index_bytes, Some(2048));
        assert_eq!(legacy_facts.index_format, Some("index.json"));
        let legacy_checks = legacy_doctor.state_checks(&legacy_facts);
        assert!(
            legacy_checks.iter().any(|c| {
                c.status == Status::Ok && c.message.starts_with("Index: 2.0 KB (legacy index.json)")
            }),
            "{:?}",
            legacy_checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        // 2. Linked Git worktree + `lossless_only = true`: doctor notes warm worktree
        //    cache seeding and `lossless_only` while remaining 100% read-only.
        let wt_base = tempfile::tempdir().unwrap();
        let base = wt_base.path().canonicalize().unwrap();
        let primary = base.join("primary");
        let worktree = base.join("linked-wt");
        let git_common = primary.join(".git");
        let wt_gitdir = git_common.join("worktrees/linked-wt");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(primary.join(".justless")).unwrap();
        fs::write(primary.join(".justless/index.bin"), vec![b'W'; 8192]).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt_gitdir.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
        fs::write(worktree.join(".justless.toml"), "lossless_only = true\n").unwrap();

        let entries_before: Vec<PathBuf> = fs::read_dir(&worktree)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        let wt_ws = Workspace::discover_from(&worktree).unwrap();
        assert_eq!(
            wt_ws.shared_worktree_state_dir(),
            Some(primary.join(".justless"))
        );
        let wt_doctor = Doctor {
            workspace: &wt_ws,
            explicit_root: true,
            at_root: true,
        };
        let report = wt_doctor.report(Some(&worktree));
        let state_section = report
            .sections
            .iter()
            .find(|s| s.id == "state")
            .expect("state section");
        assert!(
            state_section.checks.iter().any(|c| {
                c.status == Status::Info
                    && c.message.contains("warm worktree cache seeding available")
                    && c.message.contains("8.0 KB")
            }),
            "{:?}",
            state_section
                .checks
                .iter()
                .map(|c| &c.message)
                .collect::<Vec<_>>()
        );
        assert!(
            state_section.checks.iter().any(|c| {
                c.status == Status::Info
                    && c.message
                        == "lossless_only = true (bijective views only; lossy previews & outlines disabled)"
            }),
            "{:?}",
            state_section
                .checks
                .iter()
                .map(|c| &c.message)
                .collect::<Vec<_>>()
        );
        // Strictly read-only: zero files or `.justless/` directory created.
        assert!(!worktree.join(".justless").exists());
        let entries_after: Vec<PathBuf> = fs::read_dir(&worktree)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries_before, entries_after);
    }

    #[test]
    fn state_checks_cover_tool_uses_proxy_locks_observations_cap_and_proxy_warnings() {
        // 1. `tool-uses` and `proxy` are checked as state directories.
        for name in ["tool-uses", "proxy"] {
            assert!(STATE_DIRECTORIES.contains(&name), "{name}");
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let state = root.join(".justless");
            fs::create_dir_all(&state).unwrap();
            fs::write(state.join(".gitignore"), "*\n").unwrap();
            fs::write(state.join(name), "not a dir").unwrap();
            let ws = Workspace::discover_from(&root).unwrap();
            let doctor = Doctor {
                workspace: &ws,
                explicit_root: false,
                at_root: true,
            };
            let checks = doctor.state_checks(&Facts::default());
            assert!(
                checks.iter().any(|c| {
                    c.status == Status::Fail
                        && c.message.contains(&format!(".justless/{name}"))
                        && c.message.contains("is a file")
                }),
                "{name}: {:?}",
                checks.iter().map(|c| &c.message).collect::<Vec<_>>()
            );
        }

        // 2. Proxy lock files are listed in `LOCK_FILES`.
        assert!(LOCK_FILES.contains(&"proxy/ledger.lock"));
        assert!(LOCK_FILES.contains(&"proxy/conversations.lock"));

        // 3. `.justless/observations/` exceeding `max_archive_bytes` warns even
        //    when runs are under the limit.
        let obs_facts = Facts {
            runs: 2,
            measured: 2,
            run_bytes: 1_000,
            observations: 3,
            observation_bytes: 512 << 20,
            ..Facts::default()
        };
        let obs_check = obs_facts.archive_check(Some((500, 256 << 20)));
        assert!(obs_check.status == Status::Warn, "{}", obs_check.message);
        assert!(
            obs_check
                .message
                .contains(".justless/observations/ exceeds max_archive_bytes"),
            "{}",
            obs_check.message
        );

        // 4. Recent proxy `prefix_drifts` and refusals surface as warnings without
        //    creating locks or modifying `.justless/proxy/`.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = root.join(".justless");
        let proxy = state.join("proxy");
        fs::create_dir_all(&proxy).unwrap();
        fs::write(state.join(".gitignore"), "*\n").unwrap();
        let now = now_ms();
        let month = &utc_date(now)[..7];
        let old_ts = now.saturating_sub(30 * 86_400_000);
        let ledger = [
            json!({
                "ts": old_ts,
                "mode": "fallback",
                "model": "claude-old",
                "prefix_drift": {"section": "system", "reason": "changed"},
            })
            .to_string(),
            json!({
                "ts": now.saturating_sub(1_000),
                "mode": "cleared",
                "model": "claude-opus-4-6",
                "prefix_drift": {"section": "tools", "reason": "reordered"},
            })
            .to_string(),
            json!({
                "ts": now.saturating_sub(500),
                "mode": "fallback",
                "model": "claude-opus-4-6",
            })
            .to_string(),
            "{bad-json".to_owned(),
        ]
        .join("\n")
            + "\n";
        fs::write(proxy.join(format!("requests-{month}.jsonl")), ledger).unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let doctor = Doctor {
            workspace: &ws,
            explicit_root: false,
            at_root: true,
        };
        let facts = Facts::collect(&ws.state);
        assert_eq!(facts.proxy_requests, 2);
        assert_eq!(facts.proxy_prefix_drifts, 1);
        assert_eq!(facts.proxy_refusals, 1);
        assert_eq!(facts.json()["proxy_prefix_drifts"], json!(1));
        assert_eq!(facts.json()["proxy_refusals"], json!(1));

        let checks = doctor.state_checks(&facts);
        assert!(
            checks.iter().any(|c| {
                c.status == Status::Warn
                    && c.message.contains("1 prefix drift")
                    && c.message.contains("tools reordered ×1")
                    && c.message.contains("1 clearing refusal")
                    && c.message.contains("claude-opus-4-6")
            }),
            "{:?}",
            checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );
        // Strictly read-only: no lock files created.
        assert!(!proxy.join("ledger.lock").exists());
        assert!(!proxy.join("conversations.lock").exists());

        // A named pipe in `.justless/proxy/` must never block `doctor`, and an
        // unwritable `proxy/ledger.lock` is flagged without acquiring the lock.
        #[cfg(unix)]
        {
            let fifo = proxy.join("requests-2099-12.jsonl");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            let with_fifo = Facts::collect(&ws.state);
            assert_eq!(with_fifo.proxy_prefix_drifts, 1);
            assert_eq!(with_fifo.proxy_refusals, 1);

            if unsafe { libc::geteuid() } != 0 {
                use std::os::unix::fs::PermissionsExt;
                let lock = proxy.join("ledger.lock");
                fs::write(&lock, "").unwrap();
                fs::set_permissions(&lock, fs::Permissions::from_mode(0o444)).unwrap();
                let lock_checks = doctor.state_checks(&with_fifo);
                assert!(
                    lock_checks.iter().any(|c| {
                        c.status == Status::Fail
                            && c.message.contains(".justless/proxy/ledger.lock")
                            && c.message
                                .contains("cannot be opened for reading and writing")
                    }),
                    "{:?}",
                    lock_checks.iter().map(|c| &c.message).collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn custom_filters_audit_is_silent_when_absent_validates_rules_and_flags_errors_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let user_filters = base.join("config/justless/filters.toml");

        let ws = Workspace::discover_from(&root).unwrap();
        let doctor = Doctor {
            workspace: &ws,
            explicit_root: false,
            at_root: true,
        };

        // 1. Absent `.justless.toml` and absent user `filters.toml`: silent and read-only.
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), Some(&user_filters));
        assert!(
            !checks.iter().any(|c| c.message.contains("Filters:")),
            "{:?}",
            checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );
        assert!(!root.join(".justless").exists());

        // `.justless.toml` without `[[filters]]` stays noise-free.
        fs::write(root.join(".justless.toml"), "context_budget = 3000\n").unwrap();
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), Some(&user_filters));
        assert!(
            checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message == ".justless.toml is valid")
        );
        assert!(!checks.iter().any(|c| c.message.contains("Filters:")));
        assert!(!root.join(".justless").exists());

        // 2. Valid `[[filters]]` in `.justless.toml` only.
        fs::write(
            root.join(".justless.toml"),
            "[[filters]]\ncommand = [\"make\"]\nomit = \"^Entering directory\"\n",
        )
        .unwrap();
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), Some(&user_filters));
        assert!(
            checks.iter().any(|c| c.status == Status::Ok
                && c.message == "Filters: 1 custom rule validated (.justless.toml)"),
            "{:?}",
            checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );
        assert!(!root.join(".justless").exists());

        // 3. Valid `[[filters]]` in both `.justless.toml` and user `filters.toml`.
        fs::create_dir_all(user_filters.parent().unwrap()).unwrap();
        fs::write(
            &user_filters,
            concat!(
                "[[filters]]\ncommand = [\"gradle\"]\nomit = \"^> Task\"\n\n",
                "[[filters]]\ncommand = [\"mvn\"]\nomit = '^\\[INFO\\] Downloading'\n",
            ),
        )
        .unwrap();
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), Some(&user_filters));
        let expected_both = format!(
            "Filters: 3 custom rules validated (1 in .justless.toml, 2 in {})",
            user_filters.display()
        );
        assert!(
            checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message == expected_both),
            "{:?}",
            checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        // 4. Valid user `filters.toml` only (no `.justless.toml`).
        fs::remove_file(root.join(".justless.toml")).unwrap();
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), Some(&user_filters));
        let expected_user = format!(
            "Filters: 2 custom rules validated ({})",
            user_filters.display()
        );
        assert!(
            checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message == expected_user),
            "{:?}",
            checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        // 5. Invalid regex in `.justless.toml` surfaces a manual `Filters:` failure,
        //    omits `.justless.toml is valid`, and writes nothing.
        fs::write(
            root.join(".justless.toml"),
            "[[filters]]\ncommand = [\"make\"]\nomit = \"[unclosed\"\n",
        )
        .unwrap();
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), None);
        assert!(
            !checks
                .iter()
                .any(|c| c.message == ".justless.toml is valid"),
            "{:?}",
            checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );
        let bad_proj = checks
            .iter()
            .find(|c| c.status == Status::Fail && c.message.contains("Filters: .justless.toml"))
            .expect("expected project filter failure");
        assert!(
            bad_proj.message.contains("rule #1 (`make`)"),
            "{}",
            bad_proj.message
        );
        assert!(
            bad_proj.message.contains("invalid filters.omit regex"),
            "{}",
            bad_proj.message
        );
        assert!(
            !bad_proj.message.contains('\n'),
            "doctor check messages must stay single-line: {:?}",
            bad_proj.message
        );
        assert!(
            matches!(
                &bad_proj.fix,
                Some(Fix::Manual(text))
                    if text.contains(".justless.toml") && text.contains("justless filters check")
            ),
            "{:?}",
            bad_proj.fix.as_ref().map(|f| doctor.fix_text(f))
        );
        assert!(!root.join(".justless").exists());

        // Invalid `[[filters]]` field in `.justless.toml` is isolated as a `Filters:` error.
        fs::write(
            root.join(".justless.toml"),
            "context_budget = 3000\n[[filters]]\ncommand = [\"make\"]\nbogus_key = true\n",
        )
        .unwrap();
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), None);
        assert!(
            checks.iter().any(|c| c.status == Status::Fail
                && c.message.starts_with("Filters: .justless.toml:")
                && c.message.contains("bogus_key")
                && matches!(&c.fix, Some(Fix::Manual(m)) if m.contains("justless filters check"))),
            "{:?}",
            checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        // 6. Valid `.justless.toml` + invalid user `filters.toml`: blames `filters.toml`
        //    accurately without falsely blaming `.justless.toml`, and `doctor --fix`
        //    leaves the manual fix untouched.
        fs::write(root.join(".justless.toml"), "context_budget = 3000\n").unwrap();
        fs::write(
            &user_filters,
            "[[filters]]\ncommand = [\"gradle\"]\nomit = \".*\"\n",
        )
        .unwrap();
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), Some(&user_filters));
        assert!(
            checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message == ".justless.toml is valid")
        );
        let bad_user = checks
            .iter()
            .find(|c| {
                c.status == Status::Fail && c.message.contains(&user_filters.display().to_string())
            })
            .expect("expected user filter failure");
        assert!(
            bad_user.message.contains("must not match empty text"),
            "{}",
            bad_user.message
        );
        assert!(
            matches!(
                &bad_user.fix,
                Some(Fix::Manual(text))
                    if text.contains(&user_filters.display().to_string())
                        && text.contains("justless filters check")
            ),
            "{:?}",
            bad_user.fix.as_ref().map(|f| doctor.fix_text(f))
        );

        // Build a synthetic report carrying the failed filter check to confirm
        // `--json` and `--fix` treat it strictly as a manual fix.
        let mut state_section = Section::new("state", "State (.justless/)");
        state_section.checks = checks;
        let report = Report {
            project: true,
            place: root.clone(),
            hooks_disabled: false,
            exclude_commands: Vec::new(),
            sections: vec![state_section],
            agents: Vec::new(),
            facts: Some(Facts::default()),
        };
        let json_report = doctor.json(&report);
        assert_eq!(json_report["healthy"], json!(false));
        assert_eq!(json_report["problems"], json!(1));
        assert!(
            json_report["fixes"][0]["manual"]
                .as_str()
                .is_some_and(|m| m.contains("justless filters check")),
            "{json_report:#}"
        );
        let (applied, skipped) = doctor.repair(&report);
        assert!(applied.is_empty());
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].manual);
        assert!(skipped[0].fix.contains("justless filters check"));
        assert!(!root.join(".justless").exists());

        // Broken TOML in user `filters.toml`.
        fs::write(&user_filters, "[[filters]]\ncommand = [\"oops\"\n").unwrap();
        let checks = doctor.state_checks_with_user_filters(&Facts::default(), Some(&user_filters));
        assert!(
            checks.iter().any(|c| c.status == Status::Fail
                && c.message
                    .starts_with(&format!("Filters: {}:", user_filters.display()))),
            "{:?}",
            checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        // Symlink and named pipe in user `filters.toml` are rejected without blocking.
        #[cfg(unix)]
        {
            fs::remove_file(&user_filters).unwrap();
            let fifo_ok = std::process::Command::new("mkfifo")
                .arg(&user_filters)
                .status()
                .unwrap()
                .success();
            assert!(fifo_ok);
            let checks =
                doctor.state_checks_with_user_filters(&Facts::default(), Some(&user_filters));
            assert!(
                checks
                    .iter()
                    .any(|c| c.status == Status::Fail
                        && c.message.contains("must be a regular file")),
                "{:?}",
                checks.iter().map(|c| &c.message).collect::<Vec<_>>()
            );
        }
        assert!(!root.join(".justless").exists());
    }

    #[test]
    fn justless_disable_warns_with_manual_unset_and_stays_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        fs::write(
            root.join(".justless.toml"),
            "exclude_commands = [\"cargo bench\", \"^git log\"]\nroute_commands = [\"python3\"]\n",
        )
        .unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let doctor = Doctor {
            workspace: &ws,
            explicit_root: true,
            at_root: true,
        };
        let report = doctor.report_with(Some(&root), true);
        // Strictly read-only: never creates `.justless/`.
        assert!(!root.join(".justless").exists());

        let text = doctor.text(&report);
        assert!(
            text.contains("JUSTLESS_DISABLE is set in the environment"),
            "{text}"
        );
        assert!(text.contains("by hand: unset JUSTLESS_DISABLE"), "{text}");
        assert!(
            text.contains("exclude_commands: 2 rules leave matching commands as written (`cargo bench`, `^git log`)"),
            "{text}"
        );
        assert!(
            text.contains("route_commands: 1 rule routes extra commands (`python3`)"),
            "{text}"
        );

        let json_report = doctor.json(&report);
        assert_eq!(json_report["hooks_disabled"], json!(true));
        assert_eq!(
            json_report["exclude_commands"],
            json!(["cargo bench", "^git log"])
        );

        // When not disabled, the warning is absent and `hooks_disabled` is false.
        let enabled_report = doctor.report_with(Some(&root), false);
        assert!(!doctor.text(&enabled_report).contains("JUSTLESS_DISABLE"));
        assert_eq!(doctor.json(&enabled_report)["hooks_disabled"], json!(false));
        assert!(!root.join(".justless").exists());
    }

    #[test]
    fn index_bin_schema_staleness_and_corruption_detected_read_only() {
        // 1. Real `Index::open` builds a current `index.bin` that doctor validates cleanly.
        let real_dir = tempfile::tempdir().unwrap();
        let real_root = real_dir.path().canonicalize().unwrap();
        fs::write(real_root.join("Cargo.toml"), "[package]\nname = \"idx\"\n").unwrap();
        fs::create_dir_all(real_root.join("src")).unwrap();
        fs::write(real_root.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
        let real_ws = Workspace::discover_from(&real_root).unwrap();
        let _ = justless_graph::index::Index::open(&real_ws).unwrap();

        let real_facts = Facts::collect(&real_ws.state);
        assert_eq!(real_facts.index_format, Some("index.bin"));
        assert_eq!(
            real_facts.index_format_version,
            Some(INDEX_BIN_FORMAT_VERSION)
        );
        assert_eq!(
            real_facts.index_schema_version,
            Some(justless_graph::index::VERSION)
        );
        assert!(!real_facts.index_stale);
        assert!(!real_facts.index_corrupt);
        let real_json = real_facts.json();
        assert_eq!(real_json["index_stale"], json!(false));
        assert_eq!(real_json["index_corrupt"], json!(false));
        assert_eq!(
            real_json["expected_index_schema_version"],
            json!(justless_graph::index::VERSION)
        );

        let doctor = Doctor {
            workspace: &real_ws,
            explicit_root: false,
            at_root: true,
        };
        let ok_checks = doctor.state_checks(&real_facts);
        assert!(
            ok_checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message.contains("(index.bin)")),
            "{:?}",
            ok_checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        // 2. Stale schema version in `index.bin` warns with `fix: justless index` without rewriting.
        let bin_path = real_ws.state.join("index.bin");
        let stale_schema = justless_graph::index::VERSION.wrapping_sub(1);
        let mut stale_hdr = vec![0u8; 64];
        stale_hdr[0..4].copy_from_slice(INDEX_BIN_MAGIC);
        stale_hdr[12..16].copy_from_slice(&INDEX_BIN_FORMAT_VERSION.to_le_bytes());
        stale_hdr[16..20].copy_from_slice(&stale_schema.to_le_bytes());
        stale_hdr[20..28].copy_from_slice(&0u64.to_le_bytes());
        fs::write(&bin_path, &stale_hdr).unwrap();
        let stale_facts = Facts::collect(&real_ws.state);
        assert!(stale_facts.index_stale);
        assert!(!stale_facts.index_corrupt);
        assert_eq!(stale_facts.index_schema_version, Some(stale_schema));
        let stale_checks = doctor.state_checks(&stale_facts);
        assert!(
            stale_checks.iter().any(|c| {
                c.status == Status::Warn
                    && c.message.contains(&format!("uses schema v{stale_schema}"))
                    && matches!(&c.fix, Some(Fix::Command(cmd)) if cmd == "justless index")
            }),
            "{:?}",
            stale_checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );
        // Verify read-only: bytes untouched.
        assert_eq!(fs::read(&bin_path).unwrap(), stale_hdr);

        // 3. Stale format version warns cleanly.
        let mut old_fmt = stale_hdr.clone();
        old_fmt[12..16].copy_from_slice(&(INDEX_BIN_FORMAT_VERSION - 1).to_le_bytes());
        old_fmt[16..20].copy_from_slice(&justless_graph::index::VERSION.to_le_bytes());
        fs::write(&bin_path, &old_fmt).unwrap();
        let fmt_facts = Facts::collect(&real_ws.state);
        assert!(fmt_facts.index_stale);
        let fmt_checks = doctor.state_checks(&fmt_facts);
        assert!(
            fmt_checks
                .iter()
                .any(|c| c.status == Status::Warn && c.message.contains("uses format v3")),
            "{:?}",
            fmt_checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        // 4. Corrupt / truncated `index.bin` warns cleanly.
        fs::write(&bin_path, b"NOPE").unwrap();
        let corrupt_facts = Facts::collect(&real_ws.state);
        assert!(corrupt_facts.index_corrupt);
        let corrupt_checks = doctor.state_checks(&corrupt_facts);
        assert!(
            corrupt_checks.iter().any(|c| c.status == Status::Warn
                && c.message.contains("corrupt or truncated header")
                && matches!(&c.fix, Some(Fix::Command(cmd)) if cmd == "justless index")),
            "{:?}",
            corrupt_checks
                .iter()
                .map(|c| &c.message)
                .collect::<Vec<_>>()
        );

        // 5. Invalid `redact_allow` and `redact = false` in `.justless.toml`.
        fs::write(real_root.join(".justless.toml"), "redact_allow = [\"[\"]\n").unwrap();
        let bad_redact = doctor.state_checks(&real_facts);
        assert!(
            bad_redact
                .iter()
                .any(|c| c.status == Status::Fail
                    && c.message.contains("redact_allow: invalid pattern")),
            "{:?}",
            bad_redact.iter().map(|c| &c.message).collect::<Vec<_>>()
        );
        fs::write(real_root.join(".justless.toml"), "redact = false\n").unwrap();
        let no_redact = doctor.state_checks(&real_facts);
        assert!(
            no_redact
                .iter()
                .any(|c| c.status == Status::Warn && c.message.contains("redact = false")),
            "{:?}",
            no_redact.iter().map(|c| &c.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn doctor_detects_duplicate_hooks_disabled_agy_group_and_init_remove_round_trip() {
        // 1. Duplicate Claude hook entries are flagged with a manual fix.
        let fresh_claude: Value =
            serde_json::from_str(&agents::fresh_hooks(Agent::Claude).unwrap()).unwrap();
        let (group, expected) = expected_hooks(&fresh_claude).unwrap();
        let mut dup_claude = fresh_claude.clone();
        let pre = dup_claude["hooks"]["PreToolUse"].as_array_mut().unwrap();
        let copy = pre[0].clone();
        pre.push(copy);
        let dup_audit = audit_config(Agent::Claude, &dup_claude, &group, &expected);
        assert_eq!(
            dup_audit.duplicates,
            vec![("before-command".to_owned(), "PreToolUse".to_owned(), 2)]
        );

        // 2. Antigravity hook group with `"enabled": false` is flagged.
        let mut agy_cfg: Value =
            serde_json::from_str(&agents::fresh_hooks(Agent::Agy).unwrap()).unwrap();
        let (agy_group, agy_expected) = expected_hooks(&agy_cfg).unwrap();
        agy_cfg["justless"]["enabled"] = json!(false);
        let agy_audit = audit_config(Agent::Agy, &agy_cfg, &agy_group, &agy_expected);
        assert!(agy_audit.disabled_group);

        // 3. Full round-trip: `init --hooks` (every agent) -> `doctor` (0 agent/hook/instruction
        //    problems) -> `init --remove --purge` (zero leftover files).
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        let ws = Workspace::discover_from(&root).unwrap();
        let all_agents: Vec<Agent> = AGENTS.iter().map(|&(_, agent)| agent).collect();
        agents::init(&ws, &all_agents, true).unwrap();

        let doctor = Doctor {
            workspace: &ws,
            explicit_root: true,
            at_root: true,
        };
        let report = doctor.report_with(Some(&root), false);
        for section in &report.sections {
            if section.id == "binary" {
                continue;
            }
            let fails: Vec<&str> = section
                .checks
                .iter()
                .filter(|c| c.status == Status::Fail)
                .map(|c| c.message.as_str())
                .collect();
            assert!(
                fails.is_empty(),
                "section {} reported unexpected failures: {fails:?}",
                section.id
            );
        }

        // Remove everything with `--purge` and verify zero leftover files.
        let remove_matches = clap::Command::new("init")
            .arg(
                clap::Arg::new("agent")
                    .long("agent")
                    .takes_value(true)
                    .multiple_occurrences(true),
            )
            .arg(clap::Arg::new("root").long("root").takes_value(true))
            .arg(clap::Arg::new("dry-run").long("dry-run"))
            .arg(clap::Arg::new("purge").long("purge"))
            .try_get_matches_from(["init", "--purge"])
            .unwrap();
        justless_hooks::uninstall::run(&ws, &remove_matches).unwrap();
        let remaining: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["package.json"]);
    }

    #[test]
    fn lookup_store_health_version_freshness_and_rules_version_read_only() {
        // 1. Fresh project: `doctor --json` exposes `"rules_version"` matching the
        //    live redactor fingerprint prefix and never creates `.justless/`.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"lkp\"\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn compute_shipping_fee(cents: u64) -> u64 { cents + 500 }\n",
        )
        .unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let live_fp = justless_core::redact::for_run(&ws)
            .unwrap()
            .expect("default settings enable redaction")
            .fingerprint();
        let live_rules_version = live_fp
            .strip_prefix('r')
            .and_then(|rest| rest.split_once('-'))
            .map(|(ver, _)| ver)
            .expect("fingerprint formatted as r<VERSION>-<hex>");
        assert_eq!(live_rules_version, REDACT_RULES_VERSION);

        let doctor = Doctor {
            workspace: &ws,
            explicit_root: false,
            at_root: true,
        };
        let fresh_report = doctor.report_with(Some(&root), false);
        assert!(
            !root.join(".justless").exists(),
            "doctor must never create .justless/"
        );
        let fresh_json = doctor.json(&fresh_report);
        assert_eq!(fresh_json["rules_version"], json!(REDACT_RULES_VERSION));
        assert_eq!(fresh_json["state"]["lookup_bytes"], Value::Null);
        assert_eq!(fresh_json["state"]["lookup_stale"], json!(false));
        assert_eq!(fresh_json["state"]["lookup_corrupt"], json!(false));
        assert_eq!(
            fresh_json["state"]["expected_lookup_version"],
            json!(LOOKUP_VERSION)
        );
        assert!(LOCK_FILES.contains(&"lookup.lock"));

        // 2. Build a real `.justless/lookup/` store via `lookup::rank`; doctor
        //    validates its manifest and segment headers cleanly and stays read-only.
        let _ = justless_graph::lookup::rank(
            &ws,
            "compute_shipping_fee",
            &justless_graph::lookup::Options {
                limit: 5,
                logs: false,
            },
        )
        .unwrap();
        let manifest_path = ws.state.join("lookup/manifest.bin");
        assert!(manifest_path.is_file(), "expected lookup manifest.bin");
        let original_manifest = fs::read(&manifest_path).unwrap();

        let healthy = Facts::collect(&ws.state);
        assert!(healthy.lookup_bytes.is_some_and(|b| b > 0));
        assert_eq!(healthy.lookup_version, Some(LOOKUP_VERSION));
        assert_eq!(
            healthy.lookup_index_version,
            Some(justless_graph::index::VERSION)
        );
        assert!(healthy.lookup_files.is_some_and(|n| n >= 1));
        assert!(!healthy.lookup_stale);
        assert!(!healthy.lookup_corrupt);
        let ok_checks = doctor.state_checks(&healthy);
        assert!(
            ok_checks
                .iter()
                .any(|c| c.status == Status::Ok && c.message.starts_with("Lookup index:")),
            "{:?}",
            ok_checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );

        // 3. Stale lookup format version in `manifest.bin` warns without modifying bytes.
        let mut stale_fmt = original_manifest.clone();
        let old_lookup = LOOKUP_VERSION.wrapping_sub(1);
        stale_fmt[4..8].copy_from_slice(&old_lookup.to_le_bytes());
        fs::write(&manifest_path, &stale_fmt).unwrap();
        let stale_fmt_facts = Facts::collect(&ws.state);
        assert!(stale_fmt_facts.lookup_stale);
        assert!(!stale_fmt_facts.lookup_corrupt);
        assert_eq!(stale_fmt_facts.lookup_version, Some(old_lookup));
        let stale_fmt_checks = doctor.state_checks(&stale_fmt_facts);
        assert!(
            stale_fmt_checks.iter().any(|c| {
                c.status == Status::Warn
                    && c.message.starts_with("Lookup index:")
                    && c.message.contains(&format!("uses format v{old_lookup}"))
            }),
            "{:?}",
            stale_fmt_checks
                .iter()
                .map(|c| &c.message)
                .collect::<Vec<_>>()
        );
        assert_eq!(fs::read(&manifest_path).unwrap(), stale_fmt);

        // 4. Stale index schema version in `manifest.bin` warns without modifying bytes.
        let mut stale_idx = original_manifest.clone();
        let old_idx = justless_graph::index::VERSION.wrapping_sub(1);
        stale_idx[8..12].copy_from_slice(&old_idx.to_le_bytes());
        fs::write(&manifest_path, &stale_idx).unwrap();
        let stale_idx_facts = Facts::collect(&ws.state);
        assert!(stale_idx_facts.lookup_stale);
        assert!(!stale_idx_facts.lookup_corrupt);
        assert_eq!(stale_idx_facts.lookup_index_version, Some(old_idx));
        let stale_idx_checks = doctor.state_checks(&stale_idx_facts);
        assert!(
            stale_idx_checks.iter().any(|c| {
                c.status == Status::Warn
                    && c.message
                        .contains(&format!("built for index schema v{old_idx}"))
            }),
            "{:?}",
            stale_idx_checks
                .iter()
                .map(|c| &c.message)
                .collect::<Vec<_>>()
        );
        assert_eq!(fs::read(&manifest_path).unwrap(), stale_idx);

        // 5. Missing/corrupt referenced segment marks `lookup_corrupt` cleanly.
        fs::write(&manifest_path, &original_manifest).unwrap();
        let base_gen = u64::from_le_bytes(original_manifest[12..20].try_into().unwrap());
        assert!(base_gen > 0, "expected non-zero base segment generation");
        let base_seg = ws.state.join(format!("lookup/base-{base_gen}.seg"));
        let original_seg = fs::read(&base_seg).unwrap();
        fs::write(&base_seg, b"BADSEG").unwrap();
        let bad_seg_facts = Facts::collect(&ws.state);
        assert!(bad_seg_facts.lookup_corrupt);
        let bad_seg_checks = doctor.state_checks(&bad_seg_facts);
        assert!(
            bad_seg_checks.iter().any(|c| {
                c.status == Status::Warn
                    && c.message.contains("corrupt or missing manifest/segment")
            }),
            "{:?}",
            bad_seg_checks
                .iter()
                .map(|c| &c.message)
                .collect::<Vec<_>>()
        );
        fs::write(&base_seg, &original_seg).unwrap();

        // 6. Truncated/corrupt `manifest.bin` warns without rewriting.
        fs::write(&manifest_path, b"BAD!").unwrap();
        let corrupt_facts = Facts::collect(&ws.state);
        assert!(corrupt_facts.lookup_corrupt);
        assert_eq!(fs::read(&manifest_path).unwrap(), b"BAD!");

        // 7. FIFO and symlink at `manifest.bin` are flagged corrupt without blocking.
        #[cfg(unix)]
        {
            fs::remove_file(&manifest_path).unwrap();
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&manifest_path)
                    .status()
                    .unwrap()
                    .success()
            );
            let fifo_facts = Facts::collect(&ws.state);
            assert!(fifo_facts.lookup_corrupt);

            fs::remove_file(&manifest_path).unwrap();
            std::os::unix::fs::symlink(&base_seg, &manifest_path).unwrap();
            let link_facts = Facts::collect(&ws.state);
            assert!(link_facts.lookup_corrupt);
        }
    }

    #[test]
    fn settings_upper_bounds_duplicates_and_empty_test_globs_stay_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        let ws = Workspace::discover_from(&root).unwrap();
        let doctor = Doctor {
            workspace: &ws,
            explicit_root: true,
            at_root: true,
        };

        // 1. Numeric upper bounds matching `Workspace::settings` fail cleanly without writing `.justless/`.
        for (toml, expected) in [
            (
                format!("context_budget = {}\n", MAX_CONTEXT_BUDGET + 1),
                "context_budget must be at most",
            ),
            (
                format!("read_outline_lines = {}\n", MAX_READ_OUTLINE_LINES + 1),
                "read_outline_lines must be at most",
            ),
            (
                format!("max_output_bytes = {}\n", MAX_OUTPUT_BYTES + 1),
                "max_output_bytes must be at most",
            ),
            (
                format!("adaptive_cap_bytes = {}\n", MAX_ADAPTIVE_CAP_BYTES + 1),
                "adaptive_cap_bytes must be at most",
            ),
        ] {
            fs::write(root.join(".justless.toml"), &toml).unwrap();
            let checks = doctor.state_checks(&Facts::default());
            assert!(
                checks
                    .iter()
                    .any(|c| c.status == Status::Fail && c.message.contains(expected)),
                "{toml}: {:?}",
                checks.iter().map(|c| &c.message).collect::<Vec<_>>()
            );
            assert!(!root.join(".justless").exists());
        }

        // 2. Duplicate `redact_allow`, `exclude_commands`, `route_commands` and empty `[test]` globs warn cleanly.
        fs::write(
            root.join(".justless.toml"),
            concat!(
                "redact_allow = [\"^DEMO_[0-9]+$\", \"^DEMO_[0-9]+$\"]\n",
                "exclude_commands = [\"cargo bench\", \"cargo bench\"]\n",
                "route_commands = [\"python3\", \"python3\"]\n",
                "[test]\n",
                "full_suite_on = [\"Cargo.lock\", \"   \"]\n",
                "ignore = [\"\"]\n",
            ),
        )
        .unwrap();
        let checks = doctor.state_checks(&Facts::default());
        for needle in [
            "redact_allow: 1 duplicate entry",
            "exclude_commands: 1 duplicate entry",
            "route_commands: 1 duplicate entry",
            "test.full_suite_on: 1 empty glob entry",
            "test.ignore: 1 empty glob entry",
        ] {
            assert!(
                checks
                    .iter()
                    .any(|c| c.status == Status::Warn && c.message.contains(needle)),
                "missing warning {needle:?} in {:?}",
                checks.iter().map(|c| &c.message).collect::<Vec<_>>()
            );
        }
        assert!(!root.join(".justless").exists());
    }

    #[test]
    fn lookup_segment_version_mismatch_section_corruption_and_orphan_segments_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"lkp_seg\"\n").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn estimate_tax(amount: u64) -> u64 { amount / 10 }\n",
        )
        .unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let _ = justless_graph::lookup::rank(
            &ws,
            "estimate_tax",
            &justless_graph::lookup::Options {
                limit: 5,
                logs: false,
            },
        )
        .unwrap();
        let doctor = Doctor {
            workspace: &ws,
            explicit_root: false,
            at_root: true,
        };
        let manifest_path = ws.state.join("lookup/manifest.bin");
        let original_manifest = fs::read(&manifest_path).unwrap();
        let base_gen = u64::from_le_bytes(original_manifest[12..20].try_into().unwrap());
        let base_name = format!("base-{base_gen}.seg");
        let base_seg = ws.state.join("lookup").join(&base_name);
        let original_seg = fs::read(&base_seg).unwrap();

        // 1. Manifest version is current, but referenced segment has an older `LOOKUP_VERSION`.
        let mut stale_seg = original_seg.clone();
        let old_ver = LOOKUP_VERSION.wrapping_sub(1);
        stale_seg[4..8].copy_from_slice(&old_ver.to_le_bytes());
        fs::write(&base_seg, &stale_seg).unwrap();
        let stale_facts = Facts::collect(&ws.state);
        assert!(stale_facts.lookup_stale);
        assert!(!stale_facts.lookup_corrupt);
        assert_eq!(
            stale_facts.lookup_stale_segment,
            Some((base_name.clone(), old_ver))
        );
        assert_eq!(
            stale_facts.json()["lookup_stale_segment"],
            json!({"segment": base_name, "version": old_ver})
        );
        let stale_checks = doctor.state_checks(&stale_facts);
        assert!(
            stale_checks.iter().any(|c| {
                c.status == Status::Warn
                    && c.message
                        .contains(&format!("segment {base_name} uses format v{old_ver}"))
            }),
            "{:?}",
            stale_checks.iter().map(|c| &c.message).collect::<Vec<_>>()
        );
        assert_eq!(fs::read(&base_seg).unwrap(), stale_seg);

        // 2. Segment header section-size mismatch (`chunks` disagrees with `offsets[2] - offsets[1]`).
        let mut bad_sections = original_seg.clone();
        let orig_chunks = u32::from_le_bytes(bad_sections[12..16].try_into().unwrap());
        bad_sections[12..16].copy_from_slice(&(orig_chunks.wrapping_add(5)).to_le_bytes());
        fs::write(&base_seg, &bad_sections).unwrap();
        let bad_facts = Facts::collect(&ws.state);
        assert!(bad_facts.lookup_corrupt);
        assert_eq!(fs::read(&base_seg).unwrap(), bad_sections);

        // 3. Orphan `.seg` file when `manifest.bin` is missing is flagged corrupt read-only.
        fs::write(&base_seg, &original_seg).unwrap();
        fs::remove_file(&manifest_path).unwrap();
        let orphan_facts = Facts::collect(&ws.state);
        assert!(orphan_facts.lookup_corrupt);
        assert_eq!(orphan_facts.lookup_bytes, Some(original_seg.len() as u64));
        assert!(!manifest_path.exists());
    }

    #[test]
    fn corrupt_runs_observations_activity_and_index_anomalies_detected_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = root.join(".justless");
        fs::create_dir_all(state.join("runs/run-good")).unwrap();
        fs::create_dir_all(state.join("runs/run-inflight")).unwrap();
        fs::create_dir_all(state.join("runs/run-bad")).unwrap();
        fs::create_dir_all(state.join("observations")).unwrap();
        fs::write(state.join(".gitignore"), "*\n").unwrap();

        fs::write(
            state.join("runs/run-good/record.json"),
            r#"{"completed_ms":1000,"hook":true,"label":"cargo test"}"#,
        )
        .unwrap();
        // Corrupt `record.json` and stray non-dir `run-stray` file.
        fs::write(state.join("runs/run-bad/record.json"), "{broken").unwrap();
        fs::write(state.join("runs/run-stray"), "not-a-dir").unwrap();

        // Observations: one valid, one 0-byte empty, one truncated JSON.
        fs::write(state.join("observations/valid.json"), "\"archived ok\"").unwrap();
        fs::write(state.join("observations/empty.json"), "").unwrap();
        fs::write(
            state.join("observations/truncated.json"),
            "{\"unclosed\": 1",
        )
        .unwrap();

        // Corrupt `activity.json` and broken `agy-reads` file.
        fs::write(state.join("activity.json"), "{bad-activity").unwrap();
        fs::write(state.join("agy-reads"), "not-a-dir").unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let doctor = Doctor {
            workspace: &ws,
            explicit_root: false,
            at_root: true,
        };
        let facts = Facts::collect(&ws.state);
        assert_eq!(facts.runs, 3);
        assert_eq!(facts.corrupt_runs, 2); // `run-bad/record.json` + `run-stray`; `run-inflight` is NOT flagged!
        assert_eq!(facts.observations, 1);
        assert_eq!(facts.corrupt_observations, 2);
        assert!(facts.activity_corrupt);

        let fjson = facts.json();
        assert_eq!(fjson["corrupt_runs"], json!(2));
        assert_eq!(fjson["corrupt_observations"], json!(2));
        assert_eq!(fjson["activity_corrupt"], json!(true));

        let checks = doctor.state_checks(&facts);
        for needle in [
            ".justless/agy-reads is a file",
            "Runs: 2 run records under .justless/runs/ are corrupt",
            "Observations: 2 archived files under .justless/observations/ are empty, corrupt",
            "Activity: .justless/activity.json is corrupt",
        ] {
            assert!(
                checks.iter().any(|c| c.message.contains(needle)),
                "missing {needle:?} in {:?}",
                checks.iter().map(|c| &c.message).collect::<Vec<_>>()
            );
        }

        // Verify strictly read-only: no lock files created and corrupt files untouched.
        for lock in LOCK_FILES {
            assert!(!state.join(lock).exists(), "doctor must not create {lock}");
        }
        assert_eq!(
            fs::read_to_string(state.join("activity.json")).unwrap(),
            "{bad-activity"
        );

        // Symlinked `index.bin` and FIFO observation/activity never block and are flagged corrupt.
        #[cfg(unix)]
        {
            let target = root.join("dummy");
            fs::write(&target, "x").unwrap();
            std::os::unix::fs::symlink(&target, state.join("index.bin")).unwrap();
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(state.join("observations/fifo.json"))
                    .status()
                    .unwrap()
                    .success()
            );
            let unix_facts = Facts::collect(&ws.state);
            assert!(unix_facts.index_corrupt);
            assert_eq!(unix_facts.corrupt_observations, 3);
        }
    }
}
