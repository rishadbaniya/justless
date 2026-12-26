//! Hook kill switches and `justless rewrite`.
//!
//! - `JUSTLESS_DISABLE=1` makes every `hook-…` handler answer with its client's
//!   no-op, so a session runs as if no hooks were installed, without removing them.
//! - `exclude_commands` in `.justless.toml` lists commands every command hook and
//!   the post-run hook leave alone.
//! - `justless rewrite "COMMAND"` asks the real command hook what it would do with
//!   a command, and why, without running it or recording anything.

use std::io::Read;
use std::ops::Range;

use anyhow::Result;
use clap::{Arg, ArgMatches, Command};
use regex::Regex;
use serde_json::{Value, json};

use crate::agents::{self, Agent};
use crate::claude_permissions::{self, Answer, Sources, Verdict};
use justless_core::workspace::Workspace;

/// The environment variable that turns every hook into a no-op.
pub const DISABLE: &str = "JUSTLESS_DISABLE";

/// Whether `JUSTLESS_DISABLE` is set to anything but an empty value or `0`.
pub fn disabled() -> bool {
    std::env::var_os(DISABLE).is_some_and(|value| !value.is_empty() && value != "0")
}

/// What a client's hook prints when it leaves a call alone, or `None` to print
/// nothing: Claude Code reads `PreCompact` output as summary instructions.
pub fn noop(agent: Agent, mode: &str) -> Option<&'static str> {
    match (agent, mode) {
        (Agent::Claude, "before-compact") => None,
        (Agent::Agy, "before-command" | "before-read" | "before-edit") => {
            Some(r#"{"decision":"allow"}"#)
        }
        _ => Some("{}"),
    }
}

/// Answer a hook call with the no-op, after reading the client's input so it
/// never writes to a closed pipe.
pub fn pass(agent: Agent, mode: &str) {
    let _ = std::io::copy(
        &mut std::io::stdin().take(8 * 1024 * 1024),
        &mut std::io::sink(),
    );
    if let Some(answer) = noop(agent, mode) {
        println!("{answer}");
    }
}

/// The project's `exclude_commands`.
#[derive(Default)]
pub struct Exclusions(Vec<String>);

impl Exclusions {
    /// The project's `exclude_commands`, or why `.justless.toml` fails to load.
    /// `justless run` refuses to start while it does, so a hook that gets the
    /// error leaves every command as written rather than route it into a run
    /// that stops before the command starts.
    pub fn of(workspace: &Workspace) -> Result<Self> {
        Ok(Self(workspace.settings()?.exclude_commands))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The entry that matches one command: its text, or the words after any
    /// `NAME=value` assignments, start with the entry's words, or match the
    /// entry's expression. Words are compared after shell quote removal and
    /// joined by single spaces, so `cargo  test` and `'cargo' test` match
    /// `cargo test`; an expression sees the text as written.
    pub fn matching(&self, segment: &str) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        let text = segment.trim();
        let words = justless_shell::shell_form::parse(text).and_then(|form| text.get(form.command));
        let unwrapped = words
            .and_then(crate::agents::literal_command)
            .and_then(|args| {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                justless_shell::wrappers::hook_effective(&refs)
            })
            .map(|args| args.join(" "));
        self.0
            .iter()
            .find(|entry| {
                [Some(text), words, unwrapped.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|candidate| matches(entry, candidate))
            })
            .map(String::as_str)
    }

    /// The entry that matches a line that is a single command, or that cannot be
    /// split into commands, such as a pipe.
    pub fn line(&self, command: &str) -> Option<&str> {
        let single = agents::split_compound(command).is_none_or(|segments| segments.len() < 2);
        single.then(|| self.matching(command)).flatten()
    }

    /// The entry that matches the line or any command in it.
    pub fn any(&self, command: &str) -> Option<&str> {
        self.matching(command).or_else(|| {
            agents::split_compound(command)?
                .into_iter()
                .find_map(|range| self.matching(&command[range]))
        })
    }

    /// The entry that matches the command of `line` whose words are at `words`.
    pub fn within(&self, line: &str, words: &Range<usize>) -> Option<&str> {
        let segment = agents::split_script(line)
            .and_then(|segments| {
                segments
                    .into_iter()
                    .find(|range| range.start <= words.start && words.end <= range.end)
            })
            .unwrap_or_else(|| words.clone());
        self.matching(&line[segment])
            .or_else(|| self.matching(&line[words.clone()]))
    }
}

/// The project's opt-in `route_commands`, which route additional commands through
/// `justless run` in non-auto-approving hook paths (never auto-approved).
#[derive(Default)]
pub struct Routes(Vec<String>);

impl Routes {
    pub fn of(workspace: &Workspace) -> Result<Self> {
        let settings = workspace.settings()?;
        let mut entries = settings.route_commands;
        // User-defined `[[filters]]` (project or ~/.config/justless/filters.toml)
        // automatically route through non-auto-approving hook paths unless excluded.
        for rule in &settings.filters {
            if !rule.command.is_empty() && rule.command.iter().all(|s| !s.is_empty()) {
                let prefix = shlex::try_join(rule.command.iter().map(String::as_str))
                    .unwrap_or_else(|_| rule.command.join(" "));
                if !prefix.starts_with('^') && !entries.contains(&prefix) {
                    entries.push(prefix);
                }
            }
        }
        Ok(Self(entries))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The entry that matches one command, refusing `justless` itself (to avoid
    /// recursive wrapping) and shell state-changing builtins even if a broad
    /// regex such as `^` is configured.
    pub fn matching(&self, segment: &str) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        let text = segment.trim();
        let words = justless_shell::shell_form::parse(text).and_then(|form| text.get(form.command));
        let raw_args = words.and_then(crate::agents::literal_command)?;
        let raw_program = raw_args
            .first()
            .and_then(|word| std::path::Path::new(word).file_name())
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let unwrapped_vec = {
            let refs: Vec<&str> = raw_args.iter().map(String::as_str).collect();
            justless_shell::wrappers::hook_effective(&refs)
        };
        let eff_program = unwrapped_vec
            .as_deref()
            .and_then(|args| args.first())
            .and_then(|word| std::path::Path::new(word).file_name())
            .and_then(|name| name.to_str())
            .unwrap_or(raw_program);
        const DISALLOWED: &[&str] = &[
            "justless", "cd", "pushd", "popd", "export", "unset", "set", "source", ".", "eval",
            "exec", "exit", "return", "alias", "unalias", "hash", "builtin", "shift", "trap",
            "umask",
        ];
        if DISALLOWED.contains(&raw_program) || DISALLOWED.contains(&eff_program) {
            return None;
        }
        let unwrapped = unwrapped_vec.map(|args| args.join(" "));
        self.0
            .iter()
            .find(|entry| {
                [Some(text), words, unwrapped.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|candidate| matches(entry, candidate))
            })
            .map(String::as_str)
    }
}

fn matches(entry: &str, text: &str) -> bool {
    if entry.starts_with('^') {
        return Regex::new(entry).is_ok_and(|pattern| pattern.is_match(text));
    }
    // An entry that ends in a blank needs another word after its own.
    let open = entry.ends_with(char::is_whitespace);
    let entry = entry.trim_start();
    let written = text
        .strip_prefix(entry)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace) || open);
    let (words, text) = (shell_words(entry), shell_words(text));
    written
        || !words.is_empty()
            && text
                .strip_prefix(&words)
                .is_some_and(|rest| rest.starts_with(' ') || rest.is_empty() && !open)
}

/// The shell words of `text` without quotes, joined by single spaces, or its
/// blank-separated words when the shell would not split it, as with an
/// unclosed quote.
fn shell_words(text: &str) -> String {
    match shlex::split(text) {
        Some(words) => words.join(" "),
        None => text.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

// ---------------------------------------------------------------------------
// `justless rewrite`

const AGENTS: [&str; 6] = ["claude", "codex", "agy", "cursor", "gemini", "copilot"];
const MODES: [&str; 6] = [
    "default",
    "acceptEdits",
    "plan",
    "auto",
    "dontAsk",
    "bypassPermissions",
];

pub fn command() -> Command<'static> {
    Command::new("rewrite")
        .about(
            "Show what an agent's command hook would do with a shell command, without running it",
        )
        .arg(Arg::new("command").required(true).value_name("COMMAND"))
        .arg(
            Arg::new("agent")
                .long("agent")
                .takes_value(true)
                .default_value("claude")
                .possible_values(AGENTS)
                .help("The client whose hook to ask"),
        )
        .arg(
            Arg::new("mode")
                .long("mode")
                .takes_value(true)
                .default_value("default")
                .possible_values(MODES)
                .help("Claude Code's permission mode"),
        )
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<()> {
    let command = matches.value_of("command").unwrap();
    let name = matches.value_of("agent").unwrap();
    let agent = Agent::parse(name)?;
    let mode = matches.value_of("mode").unwrap();
    let report = explain(workspace, agent, mode, command);
    print!("{report}");
    Ok(())
}

/// The hook input each client sends for a shell command run in `cwd`.
fn input(workspace: &Workspace, agent: Agent, mode: &str, command: &str) -> Value {
    let cwd = workspace.cwd.display().to_string();
    match agent {
        Agent::Claude => json!({
            "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": cwd,
            "permission_mode": mode, "tool_input": {"command": command},
        }),
        Agent::Codex => json!({
            "hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": cwd,
            "tool_input": {"command": command},
        }),
        Agent::Agy => json!({
            "cwd": cwd,
            "workspacePaths": [workspace.root.display().to_string()],
            "toolCall": {"name": "run_command", "args": {"CommandLine": command}},
        }),
        Agent::Cursor => json!({
            "tool_name": "Shell", "cwd": cwd,
            "tool_input": {"command": command, "working_directory": cwd},
        }),
        Agent::Gemini => json!({
            "hook_event_name": "BeforeTool", "tool_name": "run_shell_command", "cwd": cwd,
            "tool_input": {"command": command},
        }),
        _ => json!({"toolName": "bash", "cwd": cwd, "toolArgs": {"command": command}}),
    }
}

/// The command a hook's answer runs instead, if it rewrites one.
fn rewritten(agent: Agent, answer: &Value) -> Option<String> {
    let command = match agent {
        Agent::Claude | Agent::Codex => &answer["hookSpecificOutput"]["updatedInput"]["command"],
        Agent::Agy => &answer["overwrite"]["CommandLine"],
        Agent::Cursor => &answer["updated_input"]["command"],
        Agent::Gemini => &answer["hookSpecificOutput"]["tool_input"]["command"],
        _ => &answer["modifiedArgs"]["command"],
    };
    command.as_str().map(str::to_owned)
}

fn label(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "Claude Code",
        Agent::Codex => "Codex",
        Agent::Agy => "Antigravity CLI",
        Agent::Cursor => "Cursor",
        Agent::Gemini => "Gemini CLI",
        Agent::Copilot => "GitHub Copilot CLI",
        Agent::OpenCode => "OpenCode",
        Agent::Windsurf => "Windsurf",
        Agent::Cline => "Cline",
        Agent::Roo => "Roo Code",
        Agent::Kiro => "Kiro",
        Agent::Kilo => "Kilo Code",
    }
}

/// Ask the hook without letting it record a pass-through.
fn ask(workspace: &Workspace, agent: Agent, input: &Value) -> Option<Value> {
    justless_core::text::set_previewing(true);
    let answer = agents::preview_command(workspace, agent, input);
    justless_core::text::set_previewing(false);
    answer
}

/// What the hook does with `command`, and why, as printed lines.
pub fn explain(workspace: &Workspace, agent: Agent, mode: &str, command: &str) -> String {
    let client = label(agent);
    let mut lines = Vec::new();
    let claude = agent == Agent::Claude;
    let heading = if claude {
        format!("{client} hook, {mode} mode")
    } else {
        format!("{client} hook")
    };
    let (exclusions, unloadable) = match Exclusions::of(workspace) {
        Ok(exclusions) => (exclusions, None),
        Err(error) => (Exclusions::default(), Some(format!("{error:#}"))),
    };
    let answer = if disabled() || cfg!(windows) {
        None
    } else {
        ask(workspace, agent, &input(workspace, agent, mode, command))
    };
    let new = answer.as_ref().and_then(|answer| rewritten(agent, answer));
    // Whether Claude Code's permission rules decided the answer.
    let mut judged = new.is_some();
    match &new {
        Some(new) if new != command => {
            lines.push(format!("{heading}: rewritten"));
            lines.push(format!("  {new}"));
            let runs = new.matches(" run --hook").count();
            let commands = if runs == 1 {
                "it runs a supported command".to_owned()
            } else {
                format!("it runs {runs} supported commands")
            };
            lines.push(if new.contains(" read --") && runs > 0 {
                format!("Why: {commands} through `justless run`, which archives the full output and prints a compact preview, and each file read becomes `justless read`, which prints an outline or the exact lines.")
            } else if new.contains(" read --") {
                "Why: a file read becomes `justless read`, which prints an outline or the exact lines with a revision to expand.".into()
            } else if runs == 0 {
                "Why: the hook names the session, so a symbol read again prints only what changed.".into()
            } else if new.contains(" run --hook --window") {
                if new.contains("| tail") || new.contains("|tail") {
                    format!(
                        "Why: {commands} through `justless run`, which archives the full output and prints a compact preview, and the `tail` after it keeps the end of that preview."
                    )
                } else {
                    format!(
                        "Why: {commands} through `justless run`, which archives the full output and prints a compact preview, and the `head` after it keeps the start of that preview."
                    )
                }
            } else {
                format!(
                    "Why: {commands} through `justless run`, which archives the full output and prints a compact preview."
                )
            });
        }
        Some(_) => {
            lines.push(format!("{heading}: unchanged"));
            lines.push("Why: the hook answers without changing the command.".into());
        }
        None => {
            lines.push(format!("{heading}: unchanged"));
            let (why, rules) = left_alone(
                workspace,
                agent,
                mode,
                command,
                &exclusions,
                unloadable.as_deref(),
            );
            lines.push(format!("Why: {why}"));
            judged = rules;
        }
    }
    // A list's own exclusions; a whole excluded line is the reason above.
    let list_segments = agents::split_for_agent(agent, command);
    if exclusions.line(command).is_none()
        && let Some(segments) = list_segments
    {
        for range in segments {
            if let Some(entry) = exclusions.matching(&command[range.clone()]) {
                lines.push(format!(
                    "Excluded: `{}` matches `{entry}` in exclude_commands, so it stays as written.",
                    &command[range]
                ));
            }
        }
    }
    if claude && judged {
        lines.push(permission(workspace, mode, command, answer.as_ref()));
    } else if new.is_some() {
        match agent {
            Agent::Agy
                if answer
                    .as_ref()
                    .and_then(|a| a["decision"].as_str())
                    == Some("ask") =>
            {
                lines.push(
                    "Permission: the hook asks Antigravity CLI to confirm the rewrite (respecting Always Allow)."
                        .into(),
                )
            }
            Agent::Cursor
                if answer
                    .as_ref()
                    .and_then(|a| a["permission"].as_str())
                    == Some("ask") =>
            {
                lines.push(
                    "Permission: the hook asks Cursor to confirm the rewrite.".into(),
                )
            }
            Agent::Codex | Agent::Cursor | Agent::Agy => lines.push(format!(
                "Permission: the hook allows the rewrite, and {client} runs it without asking."
            )),
            Agent::Gemini => lines.push(
                "Permission: Gemini CLI checks the rewritten command with its own policy.".into(),
            ),
            _ => lines
                .push("Permission: the hook makes no decision; Copilot applies its own.".into()),
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// Why a hook leaves `command` as written, and whether Claude Code's permission
/// rules are the reason. `unloadable` is why `.justless.toml` fails to load.
fn left_alone(
    workspace: &Workspace,
    agent: Agent,
    mode: &str,
    command: &str,
    exclusions: &Exclusions,
    unloadable: Option<&str>,
) -> (String, bool) {
    let claude = agent == Agent::Claude;
    if disabled() {
        return (
            format!("{DISABLE} is set, so every hook leaves commands alone."),
            false,
        );
    }
    if cfg!(windows) {
        return (
            "command hooks pass every command through on Windows.".into(),
            false,
        );
    }
    if let Some(error) = unloadable {
        return (
            format!(
                ".justless.toml fails to load ({error}), and Justless commands stop on that error, so every hook leaves commands as written until it is fixed."
            ),
            false,
        );
    }
    if claude && mode == "plan" {
        return (
            "Claude Code runs no commands in plan mode, so the hook leaves them alone.".into(),
            false,
        );
    }
    if let Some(entry) = exclusions.line(command) {
        return (
            format!("it matches `{entry}` in exclude_commands in .justless.toml."),
            false,
        );
    }
    let read = crate::shellread::parse(command);
    let listed = read.as_ref().map_or(command, |read| read.unpiped(command));
    if claude && crate::batch::Batch::parse_list(listed).is_some_and(|batch| batch.reads_only()) {
        return (
            "a list of reads runs as written, and the after-bash hook compacts its output.".into(),
            false,
        );
    }
    if read.is_some() {
        let why = if claude {
            "a file read runs as written, and the after-bash hook outlines its output."
        } else {
            "the file read prints the file as it is now or fits whole, such as one counted from the end or a small file."
        };
        return (why.into(), false);
    }
    if claude {
        // The rules leave a command the hook would otherwise route.
        let mut free = input(workspace, agent, mode, command);
        free["permission_mode"] = Value::Null;
        if ask(workspace, agent, &free).is_some() {
            let why = if mode == "auto" {
                "The hook leaves every command as written in auto mode (see below)."
            } else {
                "Claude Code's permission rules leave it to be judged as written (see below)."
            };
            return (why.into(), true);
        }
    }
    let segments = agents::split_for_agent(agent, command).unwrap_or_default();
    if !matches!(agent, Agent::Claude | Agent::Gemini | Agent::Agy) && segments.len() > 1 {
        let routable = segments.iter().any(|range| {
            ask(
                workspace,
                agent,
                &input(workspace, agent, mode, &command[range.clone()]),
            )
            .is_some()
        });
        if routable {
            return (
                format!(
                    "{} runs a rewritten list without asking again, so its hook rewrites a list only when every command in it is supported and none is excluded.",
                    label(agent)
                ),
                false,
            );
        }
    }
    // A hook whose answer allows the rewrite takes fewer commands than Gemini
    // CLI's, which leaves the decision to the client.
    if matches!(agent, Agent::Codex | Agent::Cursor | Agent::Agy)
        && ask(
            workspace,
            Agent::Gemini,
            &input(workspace, Agent::Gemini, mode, command),
        )
        .is_some()
    {
        return (
            format!(
                "{} runs a rewritten command without asking, so its hook leaves one with an option or assignment it does not approve, such as an option that runs another program, a build target other than a conventional one, or a path outside the working tree.",
                label(agent)
            ),
            false,
        );
    }
    let after = match claude {
        // A list of reads that mixes in other pieces, such as `echo ----`.
        true if crate::postroute::read_list(listed).is_some() => {
            " As a list of reads, it runs as written, and the after-bash hook compacts its output."
        }
        true => " The after-bash hook may still compact its output after it runs.",
        false => "",
    };
    (
        format!(
            "no command in it is one the hook routes: a supported build, test, lint, diff or search command without pipes, redirections, expansions or a `cd` out of the workspace.{after}"
        ),
        false,
    )
}

/// Claude Code's permission verdict for `command` and what the hook does with it.
fn permission(workspace: &Workspace, mode: &str, command: &str, answer: Option<&Value>) -> String {
    let segments: Vec<&str> = agents::split_compound(command)
        .map(|ranges| ranges.into_iter().map(|range| &command[range]).collect())
        .unwrap_or_else(|| vec![command]);
    let verdict = claude_permissions::load(&Sources::for_hook(&workspace.root)).verdict(&segments);
    let rules = match verdict {
        Verdict::Deny => "a deny rule may match it",
        Verdict::Ask => "an ask rule may match it",
        Verdict::Allow => "allow rules cover every command in it",
        Verdict::Unknown => "no rule allows it",
    };
    let approved =
        answer.is_some_and(|answer| answer["hookSpecificOutput"]["permissionDecision"] == "allow");
    let outcome = match claude_permissions::answer(mode, verdict) {
        Answer::Leave if mode == "auto" && matches!(verdict, Verdict::Allow | Verdict::Unknown) => {
            "but the hook leaves every command as written there, since auto mode refuses a call whose input a hook changed; the after-bash hook compacts long successful output"
        }
        _ if answer.is_none() => "so Claude Code judges the command as written",
        Answer::Approve if approved => "so the hook allows the rewrite without a prompt",
        Answer::Leave => "so the hook leaves it for Claude Code to judge as written",
        _ => "so Claude Code judges the rewritten command itself",
    };
    format!("Permission: {rules} in {mode} mode, {outcome}.")
}
