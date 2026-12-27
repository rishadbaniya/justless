mod doctor;

use justless_affected::testrun;
use justless_analytics::{discover, filters_cli, learn, stats};
use justless_core::{cli_args, redact, text, workspace};
use justless_graph::{context, find, impact, index, lookup, map, pack, review};
use justless_hooks::{agents, global, mcp, rewrite, shellread, uninstall};
#[cfg(feature = "proxy")]
use justless_proxy::proxy;
use justless_source::{move_file, source};
use justless_state::{adaptive, capture, exec, history, observations, seen, statusline};

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Result, ensure};
use clap::{Arg, ArgGroup, ArgMatches, Command};

use crate::cli_args::{base_arg, budget, context_budget, number, read_num};
use crate::index::Index;
use crate::text::Stream;
use crate::workspace::Workspace;

/// The session whose earlier views `context --symbol`, `context --at` and
/// `pack` compare with. The Claude Code hook adds it.
fn seen_session() -> Arg<'static> {
    Arg::new("session")
        .long("session")
        .takes_value(true)
        .value_name("NAME")
        .help("Print only what changed since this session saw a symbol")
}

fn seen_fresh() -> Arg<'static> {
    Arg::new("fresh")
        .long("fresh")
        .help("Print whole symbols, even ones this session saw")
}

fn id() -> Arg<'static> {
    Arg::new("run-id")
        .required(true)
        .value_name("RUN_ID")
        .help("Captured run ID (e.g. run-Ab12)")
}

fn streams() -> Arg<'static> {
    Arg::new("stream")
        .long("stream")
        .takes_value(true)
        .possible_values(["both", "stdout", "stderr"])
        .default_value("both")
        .help("Output stream to inspect")
}

/// `--version` adds the Git revision of the build on a second line, which
/// `doctor` compares with a checkout. `-V` and the first line stay the version.
const LONG_VERSION: &str = if doctor::REVISION.is_empty() {
    env!("CARGO_PKG_VERSION")
} else {
    concat!(
        env!("CARGO_PKG_VERSION"),
        "\nrevision ",
        env!("JUSTLESS_REVISION")
    )
};

fn cli() -> Command<'static> {
    Command::new("justless")
        .about("Compact command output and retrieve source-backed context")
        .version(env!("CARGO_PKG_VERSION"))
        .long_version(LONG_VERSION)
        .subcommand_required(true)
        .arg_required_else_help(true)
        .arg(
            Arg::new("root")
                .long("root")
                .value_name("DIR")
                .global(true)
                .multiple_occurrences(true)
                .allow_invalid_utf8(true)
                .help("Override repository root"),
        )
        .subcommand(
            Command::new("run")
                .about("Run a noninteractive command and retain its full output")
                .arg(
                    Arg::new("session")
                        .long("session")
                        .takes_value(true)
                        .help("Scope repeat comparisons to this session"),
                )
                .arg(
                    Arg::new("subagent")
                        .long("subagent")
                        .takes_value(true)
                        .requires("session")
                        .hide(true)
                        .help("Compare only with this subagent's runs within the session, which stays the session's"),
                )
                .arg(
                    Arg::new("fresh")
                        .long("fresh")
                        .help("Show a fresh preview without comparing a previous run"),
                )
                .arg(
                    Arg::new("max-bytes")
                        .long("max-bytes")
                        .value_name("N")
                        .help("Maximum preview bytes per stream (default 4096, adapted per command family; see `stats`)"),
                )
                .arg(
                    Arg::new("raw")
                        .long("raw")
                        .help("Run with inherited streams and skip capture"),
                )
                .arg(
                    Arg::new("hook")
                        .long("hook")
                        .hide(true)
                        .help("Routed by an agent hook: print a footer only when it adds information"),
                )
                .arg(
                    Arg::new("window")
                        .long("window")
                        .hide(true)
                        .help("A filter after the command shows only part of the preview: compare no runs with this one"),
                )
                .arg(
                    Arg::new("merge")
                        .long("merge")
                        .hide(true)
                        .help("Archive stderr with stdout in the order written, for a command run with 2>&1"),
                )
                .arg(
                    Arg::new("command")
                        .required(true)
                        .multiple_values(true)
                        .allow_invalid_utf8(true)
                        .last(true)
                        .value_name("COMMAND [ARGS]"),
                ),
        )
        .subcommand(
            Command::new("log")
                .about("Replay original output or a specific line range")
                .arg(id())
                .arg(streams())
                .arg(number("from", "1", "First output line, inclusive"))
                .arg(
                    Arg::new("to")
                        .long("to")
                        .value_name("N")
                        .help("Last output line, inclusive"),
                )
                .arg(redact::unredacted()),
        )
        .subcommand(
            Command::new("search")
                .about("Search a captured run")
                .arg(id())
                .arg(
                    Arg::new("text")
                        .required(true)
                        .value_name("TEXT")
                        .help("Text to search for in archived output"),
                )
                .arg(streams())
                .arg(number("limit", "20", "Maximum matching lines"))
                .arg(redact::unredacted()),
        )
        .subcommand(
            Command::new("pack")
                .about("Gather source, relationships and run evidence for a task")
                .arg(
                    Arg::new("task")
                        .required(true)
                        .value_name("TASK")
                        .help("Task description or question to gather context for"),
                )
                .arg(seen_session())
                .arg(seen_fresh())
                .arg(budget()),
        )
        .subcommand(
            Command::new("history")
                .about("List captured runs or search all their logs")
                .arg(
                    Arg::new("text")
                        .value_name("TEXT")
                        .help("Optional text to search across all archived run logs"),
                )
                .arg(
                    Arg::new("oldest")
                        .long("oldest")
                        .help("List oldest runs or matching lines first"),
                )
                .arg(number("limit", "12", "Maximum runs or matching lines"))
                .arg(budget()),
        )
        .subcommand(
            Command::new("resume")
                .about("Show recent runs, inspected source and stale evidence")
                .arg(budget()),
        )
        .subcommand(
            Command::new("stats")
                .about("Show output savings by day and command, recoveries and hook coverage")
                .arg(number("days", "7", "Days in the timeline; with --all, count runs that finished in them"))
                .arg(Arg::new("json").long("json").help("Print a JSON report"))
                .arg(
                    Arg::new("sessions")
                        .long("sessions")
                        .conflicts_with("all")
                        .help("Add the token usage Claude Code recorded for this workspace's sessions"),
                )
                .arg(
                    Arg::new("all")
                        .long("all")
                        .help("One total across every project Justless has worked in, by repository"),
                )
                .arg(
                    Arg::new("include-temp")
                        .long("include-temp")
                        .requires("all")
                        .help("With --all, also count projects in temporary folders"),
                ),
        )
        .subcommand(
            Command::new("discover")
                .about("Find shell commands agents ran here without Justless, from local agent session transcripts (Claude Code, Codex, Antigravity CLI, Gemini CLI, OpenCode, Cursor, Cline, Roo Code)")
                .arg(number("days", "30", "Days of transcripts to scan"))
                .arg(Arg::new("json").long("json").help("Print a JSON report"))
                .arg(
                    Arg::new("plan")
                        .long("plan")
                        .help("Rank unrouted command families by output and mark what compacts now"),
                )
                .arg(
                    Arg::new("all")
                        .long("all")
                        .help("Rank every project agents worked in on this machine by unrouted output; not with --root"),
                )
                .arg(
                    Arg::new("include-temp")
                        .long("include-temp")
                        .requires("all")
                        .help("With --all, also count projects in temporary folders"),
                ),
        )
        .subcommand(learn::command())
        .subcommand(Command::new("index").about("Refresh the incremental repository index"))
        .subcommand(
            Command::new("query")
                .about("Find a symbol, its references, callers, or tests")
                .arg(
                    Arg::new("symbol")
                        .required(true)
                        .value_name("SYMBOL")
                        .help("Symbol name to inspect"),
                )
                .arg(
                    Arg::new("view")
                        .long("view")
                        .takes_value(true)
                        .default_value("all")
                        .possible_values([
                            "definition",
                            "references",
                            "callers",
                            "tests",
                            "dependencies",
                            "all",
                        ])
                        .help("Relationship view to display"),
                )
                .arg(
                    Arg::new("exclude")
                        .long("exclude")
                        .value_name("GLOB")
                        .takes_value(true)
                        .multiple_occurrences(true)
                        .help(
                            "Leave out definitions, references, callers, tests and dependencies \
                             in files matching GLOB, as `find --glob '!GLOB'` would (repeatable)",
                        ),
                )
                .arg(budget()),
        )
        .subcommand(find::command())
        .subcommand(lookup::command())
        .subcommand(
            Command::new("path")
                .about("Trace a path between indexed symbols")
                .arg(
                    Arg::new("from")
                        .required(true)
                        .value_name("FROM")
                        .help("Starting symbol name"),
                )
                .arg(
                    Arg::new("to")
                        .required(true)
                        .value_name("TO")
                        .help("Target symbol name"),
                )
                .arg(budget()),
        )
        .subcommand(
            Command::new("context")
                .about("Connect a run, changed lines, or a location to source")
                .arg(
                    Arg::new("run")
                        .long("run")
                        .value_name("RUN_ID")
                        .conflicts_with_all(&["changes", "staged", "base", "at", "symbol"])
                        .help("Connect a captured run's diagnostics to source"),
                )
                .arg(
                    Arg::new("changes")
                        .long("changes")
                        .conflicts_with_all(&["run", "at", "symbol"])
                        .help("Use current Git changes"),
                )
                .arg(
                    Arg::new("staged")
                        .long("staged")
                        .conflicts_with_all(&["run", "base", "at", "symbol"])
                        .help("Use staged changes (implies --changes)"),
                )
                .arg(
                    base_arg()
                        .conflicts_with_all(&["run", "staged", "at", "symbol"])
                        .help(
                            "Compare with the merge base of REF and HEAD: the branch's commits and the working tree (implies --changes)",
                        ),
                )
                .arg(
                    Arg::new("at")
                        .long("at")
                        .value_name("PATH:LINE[-LINE]")
                        .conflicts_with_all(&["run", "changes", "staged", "base", "symbol"])
                        .help("Inspect the enclosing symbol and links around PATH:LINE[-LINE]"),
                )
                .arg(
                    Arg::new("symbol")
                        .long("symbol")
                        .value_name("SYMBOL")
                        .conflicts_with_all(&["run", "changes", "staged", "base", "at"])
                        .help("Inspect a named symbol and its source"),
                )
                .group(
                    ArgGroup::new("input")
                        .required(true)
                        .multiple(true)
                        .args(&["run", "changes", "staged", "base", "at", "symbol"]),
                )
                .arg(seen_session())
                .arg(seen_fresh())
                .arg(budget()),
        )
        .subcommand(
            Command::new("code")
                .about("Print an exact workspace source range")
                .arg(
                    Arg::new("file")
                        .required(true)
                        .value_name("FILE")
                        .help("Workspace-relative source file path"),
                )
                .arg(number("from", "1", "First source line, inclusive"))
                .arg(
                    Arg::new("to")
                        .long("to")
                        .value_name("N")
                        .required(true)
                        .help("Last source line, inclusive"),
                )
                .arg(budget()),
        )
        .subcommand(
            Command::new("init")
                .visible_alias("init-codex")
                .about("Install project instructions and optional agent hooks")
                .arg(
                    Arg::new("agent")
                        .long("agent")
                        .takes_value(true)
                        .multiple_occurrences(true)
                        .possible_values([
                            "codex", "claude", "agy", "opencode", "cursor", "gemini", "copilot",
                            "windsurf", "cline", "roo", "kiro", "kilo",
                        ])
                        .default_value("codex")
                        .help("Agent to configure (repeat to select several)"),
                )
                .arg(
                    Arg::new("hooks")
                        .long("hooks")
                        .help("Install project-local hooks"),
                )
                .arg(
                    Arg::new("mcp")
                        .long("mcp")
                        .conflicts_with_all(&["remove", "global"])
                        .help("Also add the justless MCP server to each selected agent's config"),
                )
                .arg(
                    Arg::new("remove")
                        .long("remove")
                        .conflicts_with("hooks")
                        .help("Remove what setup and mcp --install added, for every agent unless --agent selects some"),
                )
                .arg(
                    Arg::new("dry-run")
                        .long("dry-run")
                        .help("Preview every file that would be created, updated or removed without writing anything"),
                )
                .arg(
                    Arg::new("purge")
                        .long("purge")
                        .requires("remove")
                        .help("With --remove, also delete .justless/ and its .gitignore line"),
                )
                .arg(
                    Arg::new("statusline")
                        .long("statusline")
                        .conflicts_with("remove")
                        .help("Show this session's savings in Claude Code's status line"),
                )
                .arg(
                    Arg::new("global")
                        .long("global")
                        .conflicts_with_all(&["hooks", "mcp", "statusline", "purge"])
                        .help("Install user-level Claude Code, Codex, Antigravity CLI, Cursor, Gemini CLI, OpenCode and Windsurf hooks that work in every project; with --remove, remove them"),
                ),
        )
        .subcommand(exec::command())
        .subcommand(map::command())
        .subcommand(statusline::command())
        .subcommand(affected_command())
        .subcommand(review::command())
        .subcommand(testrun::command())
        .subcommand(mcp::command())
        .subcommand(doctor::command())
        .subcommand(rewrite::command())
        .subcommand(filters_cli::command())
        .subcommand(
            Command::new("rename")
                .about("Rename a symbol across the workspace using AST-verified spans")
                .arg(
                    Arg::new("symbol")
                        .required(true)
                        .value_name("SYMBOL")
                        .help("Target symbol short name or qualified name (e.g. foo or src/a.rs::foo)"),
                )
                .arg(
                    Arg::new("new-name")
                        .required(true)
                        .value_name("NEW_NAME")
                        .help("New identifier name"),
                )
                .arg(
                    Arg::new("dry-run")
                        .long("dry-run")
                        .help("Preview planned replacements without modifying any files"),
                )
                .arg(
                    Arg::new("file")
                        .long("file")
                        .value_name("PATH")
                        .takes_value(true)
                        .multiple_occurrences(true)
                        .help("Limit rename to matching workspace files or directories (repeatable)"),
                )
                .arg(
                    Arg::new("json")
                        .long("json")
                        .help("Print a machine-readable JSON plan or report"),
                ),
        )
        .subcommand(move_file::command())
        .subcommands(source_commands())
        .subcommands(observations::commands())
        .subcommands(proxy_commands())
        .subcommand(
            Command::new("drain")
                .hide(true)
                .about("Store a background process's late output in a run archive")
                .arg(Arg::new("room").required(true)),
        )
        .subcommands(
            ["hook-codex", "hook-claude", "hook-agy", "hook-opencode"].map(|name| {
                let modes: &[&str] = match name {
                    "hook-agy" => &[
                        "session-start",
                        "before-command",
                        "before-read",
                        "before-edit",
                        "after-read",
                        "after-search",
                        "after-bash",
                        "after-edit",
                        "post-invocation",
                        "after-compact",
                        "before-compact",
                    ],
                    "hook-opencode" => &["check", "after-tool", "mask"],
                    _ => &[
                        "session-start",
                        "before-command",
                        "before-read",
                        "after-read",
                        "after-search",
                        "after-bash",
                        "after-edit",
                        "after-compact",
                        "before-compact",
                    ],
                };
                Command::new(name)
                    .hide(true)
                    .arg(
                        Arg::new("global")
                            .long("global")
                            .help("Installed by init --global: find the project from the input's cwd"),
                    )
                    .arg(Arg::new("mode").required(true).possible_values(modes))
            }),
        )
        // No value list here: an unknown mode must still reach the no-op handler.
        // Copilot and Kiro have no user-level hook file for `init --global` to write.
        .subcommands(
            [
                "hook-cursor",
                "hook-gemini",
                "hook-copilot",
                "hook-windsurf",
                "hook-kiro",
            ]
            .map(|name| {
                let command = Command::new(name).hide(true).arg(Arg::new("mode"));
                if matches!(name, "hook-copilot" | "hook-kiro") {
                    return command;
                }
                command.arg(
                    Arg::new("global")
                        .long("global")
                        .help("Installed by init --global: find the project from the input's folder"),
                )
            }),
        )
}

/// Wrap `source::commands()` so `read --help` explicitly documents `--filter`
/// (alias of `--match`) and `--kind` (`a|b` or `a,b`).
fn source_commands() -> Vec<Command<'static>> {
    source::commands()
        .into_iter()
        .map(|cmd| {
            if cmd.get_name() == "read" {
                cmd.mut_arg("match", |arg| {
                    arg.help(
                        "Keep entries matching TEXT (alias --filter; use a|b for multiple terms)",
                    )
                })
                .mut_arg("kind", |arg| {
                    arg.help("Keep entries of KIND (use a|b or a,b for multiple kinds)")
                })
            } else {
                cmd
            }
        })
        .collect()
}

/// Build the `affected` CLI subcommand so `--base <REF>` and `--staged` imply
/// `--changes` (matching `context` and `review`), while keeping `--changes`
/// valid and rejecting conflicting combinations.
fn affected_command() -> Command<'static> {
    Command::new("affected")
        .about(
            "Show what depends on a symbol, file or the current Git changes, and the tests that reach it",
        )
        .arg(
            Arg::new("target")
                .value_name("TARGET")
                .conflicts_with_all(&["changes", "staged", "base"])
                .help("Symbol name or workspace-relative file"),
        )
        .arg(
            Arg::new("changes")
                .long("changes")
                .conflicts_with("target")
                .help("Start from the symbols in current Git changes"),
        )
        .arg(
            Arg::new("staged")
                .long("staged")
                .conflicts_with_all(&["target", "base"])
                .help("Use staged changes (implies --changes)"),
        )
        .arg(
            base_arg()
                .conflicts_with_all(&["target", "staged"])
                .help(
                    "Compare with the merge base of REF and HEAD: the branch's commits and the working tree (implies --changes)",
                ),
        )
        .group(
            ArgGroup::new("input")
                .required(true)
                .multiple(true)
                .args(&["target", "changes", "staged", "base"]),
        )
        .arg(number("depth", "3", "Dependency hops to follow"))
        .arg(budget())
        .arg(
            Arg::new("json")
                .long("json")
                .help("Print the selected items as JSON"),
        )
}

fn strip_root_equals(arg: &OsString) -> Option<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        arg.as_bytes()
            .strip_prefix(b"--root=")
            .map(|rest| OsString::from_vec(rest.to_vec()))
    }
    #[cfg(not(unix))]
    {
        arg.to_str()
            .and_then(|text| text.strip_prefix("--root="))
            .map(OsString::from)
    }
}

/// The `--root` values given before the subcommand. Clap copies a global
/// argument given after the subcommand over the one given before it, so
/// `justless --root A query X --root B` would otherwise run in B without a word.
/// The scan stops at the subcommand, so arguments for a command `run` or `wrap`
/// starts are never read as Justless's own.
fn leading_roots(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut roots = Vec::new();
    let mut args = args.into_iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--root" {
            match args.next() {
                Some(value) => roots.push(value),
                None => break,
            }
        } else if let Some(value) = strip_root_equals(&arg) {
            roots.push(value);
        } else {
            break;
        }
    }
    roots
}

/// `--root` may be repeated when every copy names the same directory, as when an
/// agent adds one to a printed command that already carries it.
fn check_root_from(leading: &[OsString], matches: &ArgMatches) -> Result<()> {
    let mut roots = leading.iter().map(Path::new).chain(
        matches
            .values_of_os("root")
            .into_iter()
            .flatten()
            .map(Path::new),
    );
    let Some(first) = roots.next() else {
        return Ok(());
    };
    for other in roots {
        let same = match (first.canonicalize(), other.canonicalize()) {
            (Ok(first), Ok(other)) => first == other,
            _ => first == other,
        };
        ensure!(
            same,
            "--root names two different directories: {} and {}",
            first.display(),
            other.display()
        );
    }
    Ok(())
}

fn check_root(matches: &ArgMatches) -> Result<()> {
    check_root_from(&leading_roots(std::env::args_os()), matches)
}

fn dispatch(matches: &ArgMatches) -> Result<i32> {
    let root = matches.value_of_os("root").map(Path::new);
    // A drainer started by `run` stores a background process's late output. It
    // works on its standard streams alone, wherever it starts.
    if let Some(("drain", sub)) = matches.subcommand() {
        return capture::drain(sub.value_of_t("room")?);
    }
    // `JUSTLESS_DISABLE` turns every hook into its client's no-op.
    if let Some((name, sub)) = matches.subcommand()
        && let Some(client) = name.strip_prefix("hook-")
        && rewrite::disabled()
    {
        if matches!(client, "windsurf" | "kiro") {
            let _ = std::io::copy(
                &mut std::io::Read::take(std::io::stdin(), 8 * 1024 * 1024),
                &mut std::io::sink(),
            );
            return Ok(0);
        }
        rewrite::pass(
            agents::Agent::parse(client)?,
            sub.value_of("mode").unwrap_or_default(),
        );
        return Ok(0);
    }
    // A user-level hook finds its project from the input, not from where it runs.
    if let Some((
        name @ ("hook-claude" | "hook-codex" | "hook-agy" | "hook-cursor" | "hook-gemini"
        | "hook-opencode" | "hook-windsurf"),
        sub,
    )) = matches.subcommand()
        && sub.is_present("global")
    {
        return Ok(global::run_hook(
            agents::Agent::parse(&name[5..])?,
            sub.value_of("mode").unwrap_or_default(),
        ));
    }
    // Windsurf Cascade and Kiro use exit code 2 + stderr to block and exit 0 to allow;
    // any missing workspace, unknown mode or error fails open with exit 0.
    if let Some((name @ ("hook-windsurf" | "hook-kiro"), sub)) = matches.subcommand() {
        return Ok(agents::run_exit_hook(
            root,
            agents::Agent::parse(&name[5..])?,
            sub.value_of("mode").unwrap_or_default(),
        ));
    }
    // Cursor, Gemini CLI and Copilot block a tool call when its hook fails, so these
    // handlers answer every error, including a missing workspace, with a no-op.
    if let Some((name, sub)) = matches.subcommand()
        && let Some(agent) = agents::client(name)
    {
        agents::run_client_hook(root, agent, sub.value_of("mode").unwrap_or_default());
        return Ok(0);
    }
    // Claude Code blanks its status line when the command fails, so this one finds
    // its projects from the session JSON and always prints a line.
    if let Some(("statusline", _)) = matches.subcommand() {
        statusline::run(root);
        return Ok(0);
    }
    check_root(matches)?;
    // A Claude Code, Codex or Antigravity hook reads its input first, so a hook
    // run in a directory that was removed serves the project of the input's `cwd`.
    if let Some((name, sub)) = matches.subcommand()
        && let Some(client) = name.strip_prefix("hook-")
    {
        let agent = agents::Agent::parse(client)?;
        let mode = sub.value_of("mode").unwrap();
        let input = agents::read_input();
        // Claude Code and Codex block a tool call whose hook exits with status 2, so
        // a hook that finds no project, as from a removed folder whose input names
        // no folder that still exists, answers with the no-op. An explicit root that
        // does not exist still fails.
        let cwd = agents::hook_cwd(agent, mode, &input);
        let workspace = match Workspace::for_hook(root, cwd.as_deref()) {
            Ok(workspace) => workspace,
            Err(_) if root.is_none() => {
                if let Some(answer) = rewrite::noop(agent, mode) {
                    println!("{answer}");
                }
                return Ok(0);
            }
            Err(error) => return Err(error),
        };
        agents::answer_hook(&workspace, agent, mode, &input)?;
        return Ok(0);
    }
    // `discover --all` reads every project on the machine, so a root would be ignored.
    if let Some(("discover", sub)) = matches.subcommand()
        && sub.is_present("all")
    {
        ensure!(
            root.is_none()
                && !sub.is_present("root")
                && leading_roots(std::env::args_os()).is_empty(),
            "discover --all scans every project on this machine; drop --root, or drop --all to scan one project"
        );
        discover::discover_all(
            read_num(sub, "days", 1)? as u64,
            sub.is_present("json"),
            sub.is_present("plan"),
            sub.is_present("include-temp"),
        )?;
        return Ok(0);
    }
    // Claude Code starts MCP servers with CLAUDE_PROJECT_DIR set to its launch
    // directory. Without an explicit root the server searches upward from there, as
    // hooks and commands do from theirs. `--install` writes to the current project.
    let project = std::env::var_os("CLAUDE_PROJECT_DIR")
        .filter(
            |_| matches!(matches.subcommand(), Some(("mcp", sub)) if !sub.is_present("install")),
        )
        .map(std::path::PathBuf::from)
        .filter(|dir| dir.is_dir());
    let workspace = match (root, project) {
        (None, Some(start)) => Workspace::discover_from(&start)?,
        _ => Workspace::discover(root)?,
    };
    match matches.subcommand().expect("subcommand is required") {
        ("read", sub) if sub.is_present("shell-range") => {
            let range = sub.value_of("shell-range").unwrap();
            let files: Vec<&str> = sub.values_of("file").unwrap().collect();
            ensure!(files.len() == 1, "--shell-range applies to a single file");
            shellread::read(
                &workspace,
                files[0],
                sub.value_of("shell-object"),
                (
                    range,
                    sub.value_of("shell-numbered")
                        .map(|numbering| match numbering {
                            "cat" => shellread::Numbering::Cat,
                            _ => shellread::Numbering::Nl,
                        }),
                ),
                sub.value_of("shell-session").unwrap_or("terminal"),
            )?
        }
        (name @ ("read" | "expand" | "edit"), sub) => {
            source::run(&workspace, name, sub, matches.is_present("root"))?
        }
        ("rename", sub) => run_rename(&workspace, sub, matches.is_present("root"))?,
        ("move", sub) => move_file::run(&workspace, sub, matches.is_present("root"))?,
        (name @ ("mask" | "recall"), sub) => observations::run(&workspace, name, sub)?,
        ("mcp", sub) => mcp::run(&workspace, sub)?,
        ("doctor", sub) => return doctor::run(&workspace, sub, matches.is_present("root")),
        ("exec", sub) => return exec::run(&workspace, sub),
        ("rewrite", sub) => rewrite::run(&workspace, sub)?,
        ("filters", sub) => filters_cli::run(&workspace, sub)?,
        ("map", sub) => map::run(&workspace, sub)?,
        ("affected", sub) => impact::run(&workspace, sub)?,
        ("review", sub) => review::run(&workspace, sub)?,
        ("lookup", sub) => lookup::run(&workspace, sub)?,
        #[cfg(feature = "proxy")]
        (name @ ("proxy" | "wrap"), sub) => return proxy::run(&workspace, name, sub),
        #[cfg(not(feature = "proxy"))]
        (name @ ("proxy" | "wrap"), _) => {
            anyhow::bail!(
                "`justless {name}` requires the `proxy` Cargo feature (enabled by default)"
            )
        }
        ("test", sub) => return testrun::run(&workspace, sub),
        ("run", sub) => {
            let command: Vec<OsString> = sub
                .values_of_os("command")
                .unwrap()
                .map(OsString::from)
                .collect();
            let raw = sub.is_present("raw");
            let max_bytes = if raw {
                4096
            } else if sub.is_present("max-bytes") {
                read_num(sub, "max-bytes", 512)?
            } else {
                adaptive::preview_budget(&workspace, &command)?
            };
            let default_session =
                std::env::var("JUSTLESS_SESSION").unwrap_or_else(|_| "terminal".into());
            // A hook-routed run in a nested project lists that project for its
            // session's status line.
            if sub.is_present("hook")
                && let Some(session) = sub.value_of("session")
            {
                statusline::register(&workspace.root, session);
            }
            return capture::execute(
                &workspace,
                &command,
                max_bytes,
                raw,
                (
                    sub.value_of("session").unwrap_or(&default_session),
                    sub.value_of("subagent"),
                ),
                (sub.is_present("fresh"), sub.is_present("window")),
                sub.is_present("hook"),
                sub.is_present("merge"),
            );
        }
        ("log", sub) => {
            let (_, directory, _) =
                capture::locate_run(&workspace, sub.value_of("run-id").unwrap())?;
            if sub.is_present("unredacted") {
                redact::bypass();
                history::recall(&directory, history::Retrieval::Unredacted, None);
            }
            let to = if sub.is_present("to") {
                read_num(sub, "to", 1)?
            } else {
                usize::MAX
            };
            let printed = capture::log(
                &directory,
                Stream::select(sub.value_of("stream").unwrap()),
                read_num(sub, "from", 1)?,
                to,
            )?;
            let full = to == usize::MAX && sub.value_of("from") == Some("1");
            // The MCP server shows a long replay one page at a time and records
            // the size of the page itself.
            if std::env::var_os(mcp::PAGED_REPLAY).is_none() {
                let retrieval = if full {
                    history::Retrieval::Full
                } else {
                    history::Retrieval::Range
                };
                history::recall(&directory, retrieval, Some(printed));
            }
            if full {
                adaptive::note_replay(&directory, sub.value_of("stream").unwrap());
            }
        }
        ("search", sub) => {
            let (_, directory, run) =
                capture::locate_run(&workspace, sub.value_of("run-id").unwrap())?;
            if sub.is_present("unredacted") {
                redact::bypass();
                history::recall(&directory, history::Retrieval::Unredacted, None);
            }
            let printed = capture::search(
                &directory,
                Stream::select(sub.value_of("stream").unwrap()),
                sub.value_of("text").unwrap(),
                read_num(sub, "limit", 1)?,
                run.may_have_failed(),
            )?;
            history::recall(&directory, history::Retrieval::Search, Some(printed));
        }
        ("pack", sub) => {
            let mut memory =
                seen::Memory::open(&workspace, sub.value_of("session"), sub.is_present("fresh"));
            pack::pack(
                &workspace,
                &Index::open(&workspace)?,
                sub.value_of("task").unwrap(),
                context_budget(&workspace, sub)?,
                memory.as_mut(),
            )?;
            if let Some(memory) = memory {
                memory.save(&workspace);
            }
        }
        ("history", sub) => history::history(
            &workspace,
            sub.value_of("text"),
            sub.is_present("oldest"),
            read_num(sub, "limit", 1)?,
            context_budget(&workspace, sub)?,
        )?,
        ("resume", sub) => history::resume(&workspace, context_budget(&workspace, sub)?)?,
        ("discover", sub) => discover::discover(
            &workspace,
            read_num(sub, "days", 1)? as u64,
            sub.is_present("json"),
            sub.is_present("plan"),
        )?,
        ("learn", sub) => learn::run(&workspace, sub)?,
        ("stats", sub) if sub.is_present("all") => {
            stats::stats_all(sub, &workspace, read_num(sub, "days", 1)? as u64)?
        }
        ("stats", sub) => stats::stats(
            &workspace,
            read_num(sub, "days", 1)? as u64,
            sub.is_present("json"),
            sub.is_present("sessions"),
        )?,
        ("index", _) => {
            let index = Index::open(&workspace)?;
            let refresh = &index.refresh;
            println!(
                "{} text files · {} symbols · {} relationships · {} parsed · {} reused · {} removed",
                index.files.len(),
                index.definitions.len(),
                index.edges.len(),
                refresh.parsed,
                refresh.reused,
                refresh.removed
            );
            for (file, error) in index.errors {
                eprintln!("{file}: {error}");
            }
            for (file, reason) in &index.refresh.skipped {
                eprintln!("{file}: not indexed, {reason}");
            }
        }
        ("query", sub) => {
            let globs: Vec<&str> = sub.values_of("exclude").into_iter().flatten().collect();
            let exclude = context::Exclude::new(&workspace.root, &globs)?;
            let index = Index::open(&workspace)?;
            context::query(
                &index,
                sub.value_of("symbol").unwrap(),
                sub.value_of("view").unwrap(),
                context_budget(&workspace, sub)?,
                &exclude,
            )?;
        }
        ("find", sub) => find::run(&workspace, sub, matches.is_present("root"))?,
        ("path", sub) => context::path(
            &Index::open(&workspace)?,
            sub.value_of("from").unwrap(),
            sub.value_of("to").unwrap(),
            context_budget(&workspace, sub)?,
        )?,
        ("context", sub) if sub.is_present("run") => {
            // A run made in another project is read with that project's source.
            let id = sub.value_of("run").unwrap();
            let (owner, _, _) = capture::locate_run(&workspace, id)?;
            let workspace = owner.unwrap_or(workspace);
            let limit = context_budget(&workspace, sub)?;
            context::from_run(&workspace, &Index::open(&workspace)?, id, limit)?;
        }
        ("context", sub) => {
            let limit = context_budget(&workspace, sub)?;
            let index = Index::open(&workspace)?;
            if sub.is_present("at") || sub.is_present("symbol") {
                let mut memory = seen::Memory::open(
                    &workspace,
                    sub.value_of("session"),
                    sub.is_present("fresh"),
                );
                if let Some(location) = sub.value_of("at") {
                    context::at(&workspace, &index, location, limit, memory.as_mut())?;
                } else if let Some(name) = sub.value_of("symbol") {
                    context::symbol(&workspace, &index, name, limit, memory.as_mut())?;
                }
                if let Some(memory) = memory {
                    memory.save(&workspace);
                }
            } else {
                let since = context::Since::resolve(
                    &workspace,
                    sub.is_present("staged"),
                    sub.value_of("base"),
                )?;
                context::changed(&workspace, &index, &since, limit)?;
            }
        }
        ("code", sub) => context::code(
            &workspace,
            sub.value_of("file").unwrap(),
            read_num(sub, "from", 1)?,
            read_num(sub, "to", 1)?,
            context_budget(&workspace, sub)?,
        )?,
        ("init", sub) if sub.is_present("global") && sub.is_present("remove") => {
            global::remove(sub)?
        }
        ("init", sub) if sub.is_present("global") && sub.is_present("dry-run") => {
            init_global_dry_run(sub)?
        }
        ("init", sub) if sub.is_present("global") => global::init(sub)?,
        ("init", sub) if sub.is_present("remove") => uninstall::run(&workspace, sub)?,
        ("init", sub) if sub.is_present("dry-run") => init_dry_run(&workspace, sub)?,
        ("init", sub) => {
            let selected = sub
                .values_of("agent")
                .unwrap()
                .map(agents::Agent::parse)
                .collect::<Result<Vec<_>>>()?;
            let hooks = sub.is_present("hooks");
            let mcp = sub.is_present("mcp");
            let statusline = sub.is_present("statusline");
            let run_agents = !statusline || hooks || mcp || sub.occurrences_of("agent") > 0;
            let before = statusline::project_settings(&workspace);
            // Check MCP and status line files too before any agent setup is written.
            if mcp {
                let clients = mcp::clients_for_agents(&selected);
                if !clients.is_empty() {
                    mcp::config_entries(&workspace, &clients)?;
                }
            }
            if statusline {
                statusline::check(&workspace)?;
            }
            // `--statusline` alone changes only Claude Code's settings, not the
            // default agent's instructions.
            if run_agents {
                agents::init(&workspace, &selected, hooks)?;
            }
            if mcp {
                mcp::install_for_agents(&workspace, &selected)?;
            }
            if statusline {
                statusline::install(&workspace)?;
            } else if hooks && selected.contains(&agents::Agent::Claude) {
                statusline::hint(&workspace, before);
            }
        }
        _ => unreachable!("known subcommand"),
    }
    Ok(0)
}

fn run_rename(workspace: &Workspace, sub: &ArgMatches, root_given: bool) -> Result<()> {
    let symbol = sub.value_of("symbol").unwrap();
    let new_name = sub.value_of("new-name").unwrap();
    let dry_run = sub.is_present("dry-run");
    let json = sub.is_present("json");
    let include_files: Option<Vec<String>> = sub
        .values_of("file")
        .map(|vals| vals.map(str::to_owned).collect());

    let index = Index::open(workspace)?;
    let plan = source::plan_symbol_rename(
        workspace,
        &index,
        symbol,
        new_name,
        include_files.as_deref(),
        root_given,
    )?;

    if dry_run {
        if json {
            let files: Vec<serde_json::Value> = plan
                .files
                .iter()
                .map(|file| {
                    let mut lines: Vec<usize> =
                        file.replacements.iter().map(|span| span.line).collect();
                    lines.sort_unstable();
                    lines.dedup();
                    let occurrences: Vec<serde_json::Value> = file
                        .replacements
                        .iter()
                        .map(|span| {
                            serde_json::json!({
                                "line": span.line,
                                "column": span.column,
                                "start": span.bytes.start,
                                "end": span.bytes.end,
                                "snippet": span.snippet,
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
            let payload = serde_json::json!({
                "dry_run": true,
                "symbol": plan.qualified,
                "kind": plan.kind,
                "definition_file": plan.definition_file,
                "definition_line": plan.definition_line,
                "old_name": plan.old_name,
                "new_name": plan.new_name,
                "files": files,
                "total_replacements": plan.total_replacements(),
            });
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else {
            print!("{}", source::render_rename_plan(&plan, true));
        }
        return Ok(());
    }

    let report = source::apply_symbol_rename(workspace, &plan)?;
    let _ = Index::open(workspace);

    if json {
        let files: Vec<serde_json::Value> = report
            .files
            .iter()
            .map(|file| {
                serde_json::json!({
                    "path": file.path,
                    "revision": file.revision,
                    "replacements": file.replacements,
                    "lines": file.lines,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "dry_run": false,
            "symbol": report.qualified,
            "kind": plan.kind,
            "definition_file": plan.definition_file,
            "definition_line": plan.definition_line,
            "old_name": report.old_name,
            "new_name": report.new_name,
            "files": files,
            "total_replacements": report.total_replacements,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        let file_word = if report.files.len() == 1 {
            "file"
        } else {
            "files"
        };
        let occ_word = if report.total_replacements == 1 {
            "occurrence"
        } else {
            "occurrences"
        };
        println!(
            "[rename] {} -> {} ({} · {} {file_word}, {} {occ_word})",
            report.qualified,
            report.new_name,
            plan.kind,
            report.files.len(),
            report.total_replacements
        );
        for file in &report.files {
            let word = if file.replacements == 1 {
                "occurrence"
            } else {
                "occurrences"
            };
            let lines = file
                .lines
                .iter()
                .map(|line| format!("L{line}"))
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{} · rev {} · {} {word} · {lines}",
                file.path, file.revision, file.replacements
            );
        }
    }
    Ok(())
}

fn merge_plan_action(
    entries: &mut std::collections::BTreeMap<std::path::PathBuf, agents::PlanAction>,
    path: std::path::PathBuf,
    action: agents::PlanAction,
) {
    entries
        .entry(path)
        .and_modify(|existing| {
            if *existing == agents::PlanAction::Unchanged {
                *existing = action;
            }
        })
        .or_insert(action);
}

fn init_dry_run(workspace: &Workspace, sub: &ArgMatches) -> Result<()> {
    let selected = sub
        .values_of("agent")
        .unwrap()
        .map(agents::Agent::parse)
        .collect::<Result<Vec<_>>>()?;
    let hooks = sub.is_present("hooks");
    let mcp = sub.is_present("mcp");
    let statusline = sub.is_present("statusline");
    let run_agents = !statusline || hooks || mcp || sub.occurrences_of("agent") > 0;
    let mut entries = std::collections::BTreeMap::new();
    let mut notes = Vec::new();
    if run_agents {
        let plan = agents::plan_dry_run(workspace, &selected, hooks)?;
        for (path, action) in plan.entries {
            merge_plan_action(&mut entries, path, action);
        }
        for filename in plan.skipped {
            notes.push(format!("  [skip] {filename} (links outside project)"));
        }
    }
    if mcp {
        let clients = mcp::clients_for_agents(&selected);
        for &agent in &selected {
            if mcp::Client::for_agent(agent).is_none() {
                notes.push("  [skip] OpenCode: no MCP config (uses its plugin instead)".into());
            }
        }
        if !clients.is_empty() {
            for file in mcp::config_entries(workspace, &clients)? {
                let action = match file.contents {
                    Some(_) if std::fs::symlink_metadata(&file.path).is_ok() => {
                        agents::PlanAction::Update
                    }
                    Some(_) => agents::PlanAction::Create,
                    None => agents::PlanAction::Unchanged,
                };
                merge_plan_action(&mut entries, file.path, action);
            }
        }
    }
    if statusline {
        statusline::check(workspace)?;
        match statusline::audit(workspace) {
            statusline::Audit::Unconfigured => {
                let local = workspace.root.join(".claude/settings.local.json");
                let exists = std::fs::symlink_metadata(&local).is_ok();
                merge_plan_action(
                    &mut entries,
                    local,
                    if exists {
                        agents::PlanAction::Update
                    } else {
                        agents::PlanAction::Create
                    },
                );
                if !exists
                    && std::process::Command::new("git")
                        .args(["check-ignore", "-q", "--", ".claude/settings.local.json"])
                        .current_dir(&workspace.root)
                        .output()
                        .is_ok_and(|out| out.status.code() == Some(1))
                {
                    let gitignore = workspace.root.join(".gitignore");
                    let action = if std::fs::symlink_metadata(&gitignore).is_ok() {
                        agents::PlanAction::Update
                    } else {
                        agents::PlanAction::Create
                    };
                    merge_plan_action(&mut entries, gitignore, action);
                }
            }
            statusline::Audit::Installed { .. } => {
                merge_plan_action(
                    &mut entries,
                    workspace.root.join(".claude/settings.local.json"),
                    agents::PlanAction::Unchanged,
                );
            }
            statusline::Audit::Shadowed { label, .. } => {
                notes.push(format!("  [keep] {label} (existing statusLine kept)"));
            }
            statusline::Audit::Unreadable { .. } => {}
        }
    }
    println!("dry-run (no files written):");
    for (path, action) in entries {
        let display = path
            .strip_prefix(&workspace.root)
            .unwrap_or(&path)
            .display();
        println!("  [{}] {display}", action.tag());
    }
    for note in notes {
        println!("{note}");
    }
    Ok(())
}

fn init_global_dry_run(sub: &ArgMatches) -> Result<()> {
    use anyhow::Context;
    let mut entries = std::collections::BTreeMap::new();
    for agent in global::chosen(sub, true)? {
        let path =
            global::hook_file(agent).context("no home directory to find the user settings in")?;
        let action = match agents::merge_hooks(&path, agent, " --global")? {
            Some(_) if std::fs::symlink_metadata(&path).is_ok() => agents::PlanAction::Update,
            Some(_) => agents::PlanAction::Create,
            None => agents::PlanAction::Unchanged,
        };
        entries.insert(path, action);
    }
    println!("dry-run (no files written):");
    for (path, action) in entries {
        println!("  [{}] {}", action.tag(), path.display());
    }
    Ok(())
}

#[cfg(feature = "proxy")]
fn proxy_commands() -> Vec<Command<'static>> {
    proxy::commands()
}

#[cfg(not(feature = "proxy"))]
fn proxy_commands() -> Vec<Command<'static>> {
    ["proxy", "wrap"]
        .into_iter()
        .map(|name| {
            Command::new(name)
                .about("Requires the `proxy` Cargo feature (enabled by default)")
                .trailing_var_arg(true)
                .allow_hyphen_values(true)
                .arg(Arg::new("args").multiple_values(true))
        })
        .collect()
}

fn main() -> ExitCode {
    let worker = std::thread::Builder::new()
        .name("main".into())
        .stack_size(text::STACK_BYTES)
        .spawn(run);
    match worker {
        Ok(handle) => handle
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
        Err(_) => run(),
    }
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == ErrorKind::BrokenPipe)
    })
}

fn run() -> ExitCode {
    match dispatch(&cli().get_matches()) {
        Ok(status) => ExitCode::from(u8::try_from(status).unwrap_or(1)),
        Err(error) => {
            if is_broken_pipe(&error) {
                return ExitCode::SUCCESS;
            }
            eprintln!("justless: {error:#}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value, json};

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn mcp_argv_parses_cleanly_in_cli_without_flag_injection() {
        let cases: &[(&str, Value)] = &[
            ("query", json!({"symbol": "--html"})),
            ("query", json!({"symbol": "--help"})),
            ("path", json!({"from": "--help", "to": "-V"})),
            ("find", json!({"text": "--json"})),
            ("lookup", json!({"question": "--help"})),
            ("read", json!({"file": "-flag.rs"})),
            ("read", json!({"files": ["./-flag.rs", "--outline"]})),
            ("code", json!({"file": "-flag.rs", "to": 5})),
            ("expand", json!({"file": "-flag.rs", "selector": "--json"})),
            ("pack", json!({"question": "--fresh"})),
            ("affected", json!({"target": "--json"})),
            (
                "search",
                json!({"run_id": "run-abc", "text": "--unredacted"}),
            ),
            ("history", json!({"text": "--oldest"})),
        ];
        for (name, args) in cases {
            let argv = mcp::tool_argv(name, &map(args.clone()))
                .expect("tool exists")
                .unwrap();
            let mut full = vec!["justless".to_owned()];
            full.extend(argv);
            let parsed = cli()
                .try_get_matches_from(&full)
                .unwrap_or_else(|e| panic!("{name} failed clap parse for {full:?}: {e}"));
            let (sub_name, sub) = parsed.subcommand().unwrap();
            assert_eq!(sub_name, *name);
            for flag in ["json", "html", "outline", "fresh", "unredacted", "oldest"] {
                assert!(
                    !matches!(sub.try_contains_id(flag), Ok(true)),
                    "{name} unexpectedly activated --{flag} for {full:?}"
                );
            }
            match *name {
                "query" => assert!(sub.value_of("symbol").unwrap().starts_with('-')),
                "read" => assert!(sub.values_of("file").unwrap().any(|v| v == "-flag.rs")),
                "code" => assert_eq!(sub.value_of("file"), Some("-flag.rs")),
                "expand" => assert_eq!(
                    sub.values_of("file").unwrap().collect::<Vec<_>>(),
                    ["-flag.rs", "--json"]
                ),
                "search" => assert_eq!(sub.value_of("text"), Some("--unredacted")),
                "find" => assert_eq!(sub.value_of("text"), Some("--json")),
                "lookup" => assert_eq!(
                    sub.values_of("question").unwrap().collect::<Vec<_>>(),
                    ["--help"]
                ),
                "pack" => assert_eq!(sub.value_of("task"), Some("--fresh")),
                "path" => {
                    assert_eq!(sub.value_of("from"), Some("--help"));
                    assert_eq!(sub.value_of("to"), Some("-V"));
                }
                "affected" => assert_eq!(sub.value_of("target"), Some("--json")),
                "history" => assert_eq!(sub.value_of("text"), Some("--oldest")),
                _ => {}
            }
        }
        let map_parsed = cli()
            .try_get_matches_from(["justless", "map", "--explain=--html"])
            .unwrap();
        let (_, map_sub) = map_parsed.subcommand().unwrap();
        assert_eq!(map_sub.value_of("explain"), Some("--html"));
        assert!(!map_sub.is_present("html"));
    }

    #[test]
    fn context_base_and_staged_imply_changes_while_preserving_conflicts() {
        let parse = |args: &[&str]| {
            let mut argv = vec!["justless", "context"];
            argv.extend_from_slice(args);
            cli().try_get_matches_from(argv)
        };

        // `--base REF` and `--staged` satisfy the input group without explicit `--changes`.
        let base_only = parse(&["--base", "HEAD~1"]).expect("context --base should parse");
        let (_, sub) = base_only.subcommand().unwrap();
        assert_eq!(sub.value_of("base"), Some("HEAD~1"));
        assert!(!sub.is_present("staged"));
        assert!(!sub.is_present("changes"));

        let staged_only = parse(&["--staged"]).expect("context --staged should parse");
        let (_, sub) = staged_only.subcommand().unwrap();
        assert!(sub.is_present("staged"));
        assert_eq!(sub.value_of("base"), None);

        // Explicit `--changes` combinations remain valid.
        for valid in [
            &["--changes"][..],
            &["--changes", "--base", "HEAD~1"][..],
            &["--changes", "--staged"][..],
            &["--run", "run-1234"][..],
            &["--at", "src/main.rs:10"][..],
            &["--symbol", "dispatch"][..],
        ] {
            parse(valid).unwrap_or_else(|e| panic!("expected {valid:?} to parse: {e}"));
        }

        // Missing mode and conflicting combinations are still rejected.
        for invalid in [
            &[][..],
            &["--base", "HEAD~1", "--staged"][..],
            &["--changes", "--base", "HEAD~1", "--staged"][..],
            &["--base", "HEAD~1", "--run", "run-1234"][..],
            &["--staged", "--run", "run-1234"][..],
            &["--base", "HEAD~1", "--at", "src/main.rs:1"][..],
            &["--staged", "--at", "src/main.rs:1"][..],
            &["--base", "HEAD~1", "--symbol", "dispatch"][..],
            &["--staged", "--symbol", "dispatch"][..],
            &["--run", "run-1234", "--changes"][..],
            &["--run", "run-1234", "--at", "src/main.rs:1"][..],
            &["--run", "run-1234", "--symbol", "dispatch"][..],
            &["--at", "src/main.rs:1", "--changes"][..],
            &["--at", "src/main.rs:1", "--symbol", "dispatch"][..],
            &["--symbol", "dispatch", "--changes"][..],
        ] {
            assert!(
                parse(invalid).is_err(),
                "expected {invalid:?} to be rejected by clap"
            );
        }
    }

    #[test]
    fn affected_base_and_staged_imply_changes_while_preserving_conflicts() {
        let parse = |args: &[&str]| {
            let mut argv = vec!["justless", "affected"];
            argv.extend_from_slice(args);
            cli().try_get_matches_from(argv)
        };

        // `--base REF` and `--staged` satisfy the input group without explicit `--changes`.
        let base_only = parse(&["--base", "HEAD~1"]).expect("affected --base should parse");
        let (_, sub) = base_only.subcommand().unwrap();
        assert_eq!(sub.value_of("base"), Some("HEAD~1"));
        assert!(!sub.is_present("staged"));
        assert!(!sub.is_present("changes"));
        assert_eq!(sub.value_of("target"), None);

        let staged_only = parse(&["--staged"]).expect("affected --staged should parse");
        let (_, sub) = staged_only.subcommand().unwrap();
        assert!(sub.is_present("staged"));
        assert_eq!(sub.value_of("base"), None);
        assert!(!sub.is_present("changes"));
        assert_eq!(sub.value_of("target"), None);

        // Explicit `--changes`, target, and extra options remain valid.
        for valid in [
            &["--changes"][..],
            &["--changes", "--base", "HEAD~1"][..],
            &["--changes", "--staged"][..],
            &["dispatch"][..],
            &["src/main.rs", "--depth", "2", "--json"][..],
            &[
                "--base", "main", "--depth", "2", "--budget", "1024", "--json",
            ][..],
            &["--staged", "--depth", "2"][..],
        ] {
            parse(valid).unwrap_or_else(|e| panic!("expected {valid:?} to parse: {e}"));
        }

        // Missing input and conflicting combinations are still rejected.
        for invalid in [
            &[][..],
            &["--base", "HEAD~1", "--staged"][..],
            &["--changes", "--base", "HEAD~1", "--staged"][..],
            &["dispatch", "--changes"][..],
            &["dispatch", "--base", "HEAD~1"][..],
            &["dispatch", "--staged"][..],
            &["dispatch", "--changes", "--base", "HEAD~1"][..],
            &["dispatch", "--changes", "--staged"][..],
        ] {
            assert!(
                parse(invalid).is_err(),
                "expected {invalid:?} to be rejected by clap"
            );
        }

        // MCP argv for `context` and `affected` with bare `base` / `staged` parses in CLI.
        for (tool, args) in [
            ("context", json!({"base": "HEAD~1"})),
            ("context", json!({"staged": true})),
            ("context", json!({"changes": true, "base": "HEAD~1"})),
            ("context", json!({"changes": true, "staged": true})),
            ("affected", json!({"base": "HEAD~1"})),
            ("affected", json!({"staged": true})),
            ("affected", json!({"changes": true, "base": "HEAD~1"})),
            ("affected", json!({"changes": true, "staged": true})),
        ] {
            let argv = mcp::tool_argv(tool, &map(args.clone()))
                .expect("tool exists")
                .unwrap_or_else(|e| panic!("{tool} {args} rejected by mcp: {e}"));
            let mut full = vec!["justless".to_owned()];
            full.extend(argv);
            cli()
                .try_get_matches_from(&full)
                .unwrap_or_else(|e| panic!("{tool} {full:?} failed clap parse: {e}"));
        }
    }

    #[test]
    fn cli_definition_passes_debug_assert_and_every_public_subcommand_has_about() {
        let cmd = cli();
        cmd.clone().debug_assert();
        for sub in cmd.get_subcommands() {
            if sub.is_hide_set() {
                continue;
            }
            let about = sub.get_about().unwrap_or("");
            assert!(
                !about.trim().is_empty(),
                "public subcommand `{}` must have a non-empty --help description",
                sub.get_name()
            );
        }
    }

    #[test]
    fn read_cli_help_documents_kind_and_filter_and_mcp_read_kind_parses_cleanly() {
        let mut cmd = cli();
        cmd.clone().debug_assert();
        let read_sub = cmd
            .find_subcommand_mut("read")
            .expect("read subcommand exists");
        let mut help_buf = Vec::new();
        read_sub.write_help(&mut help_buf).unwrap();
        let help = String::from_utf8(help_buf).unwrap();
        assert!(
            help.contains("--kind") && help.contains("a|b or a,b"),
            "read --help must document --kind (a|b or a,b):\n{help}"
        );
        assert!(
            help.contains("--match") && help.contains("--filter"),
            "read --help must document --match and --filter alias:\n{help}"
        );

        let parsed = cli()
            .try_get_matches_from([
                "justless",
                "read",
                "openapi.yaml",
                "--outline",
                "--filter",
                "orders",
                "--kind",
                "operation|schema",
            ])
            .unwrap();
        let (_, sub) = parsed.subcommand().unwrap();
        assert_eq!(sub.value_of("match"), Some("orders"));
        assert_eq!(sub.value_of("kind"), Some("operation|schema"));

        for kind in ["operation|schema", "operation,schema"] {
            let argv = mcp::tool_argv("read", &map(json!({"file": "openapi.yaml", "kind": kind})))
                .expect("read tool exists")
                .unwrap();
            let mut full = vec!["justless".to_owned()];
            full.extend(argv);
            let matched = cli()
                .try_get_matches_from(&full)
                .unwrap_or_else(|e| panic!("failed to parse {full:?}: {e}"));
            let (_, rsub) = matched.subcommand().unwrap();
            assert_eq!(rsub.value_of("kind"), Some(kind));
            assert_eq!(
                rsub.values_of("file").unwrap().collect::<Vec<_>>(),
                ["openapi.yaml"]
            );
        }

        for bad in ["--unredacted", "-x", "   ", "operation\n--json"] {
            assert!(
                mcp::tool_argv("read", &map(json!({"file": "openapi.yaml", "kind": bad})))
                    .expect("read tool exists")
                    .is_err(),
                "mcp read must reject flag/malformed kind {bad:?}"
            );
        }
    }

    #[test]
    fn leading_roots_and_check_root_handle_repeated_aliased_and_conflicting_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root_a = dir.path().join("a");
        let root_b = dir.path().join("b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let a_str = root_a.to_str().unwrap();
        let b_str = root_b.to_str().unwrap();

        // Leading roots stop at the subcommand, never inspecting child command args.
        let lead = leading_roots([
            OsString::from("justless"),
            OsString::from("--root"),
            OsString::from(a_str),
            OsString::from(format!("--root={a_str}")),
            OsString::from("run"),
            OsString::from("--"),
            OsString::from("echo"),
            OsString::from("--root"),
            OsString::from(b_str),
        ]);
        assert_eq!(lead, [OsString::from(a_str), OsString::from(a_str)]);

        // Same directory via `.` alias passes `check_root_from`.
        let alias_a = format!("{a_str}/.");
        let matches = cli()
            .try_get_matches_from(["justless", "--root", a_str, "index", "--root", &alias_a])
            .unwrap();
        check_root_from(&[OsString::from(a_str)], &matches).unwrap();

        // Two distinct directories before and after subcommand fail cleanly.
        let conflict = cli()
            .try_get_matches_from(["justless", "--root", a_str, "index", "--root", b_str])
            .unwrap();
        let err = check_root_from(&[OsString::from(a_str)], &conflict).unwrap_err();
        assert!(
            err.to_string()
                .contains("--root names two different directories"),
            "{err:#}"
        );

        // Non-UTF8 `--root=<bytes>` parses cleanly on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let raw = OsString::from_vec(b"--root=/tmp/\xffdir".to_vec());
            let parsed = leading_roots([OsString::from("justless"), raw, OsString::from("index")]);
            assert_eq!(parsed, [OsString::from_vec(b"/tmp/\xffdir".to_vec())]);
        }
    }

    #[test]
    fn broken_pipe_detection_matches_direct_and_wrapped_errors() {
        let direct = anyhow::Error::new(std::io::Error::new(ErrorKind::BrokenPipe, "pipe closed"));
        assert!(is_broken_pipe(&direct));
        let wrapped = direct.context("write stdout");
        assert!(is_broken_pipe(&wrapped));
        let other = anyhow::Error::new(std::io::Error::new(ErrorKind::PermissionDenied, "denied"));
        assert!(!is_broken_pipe(&other));
    }
}
