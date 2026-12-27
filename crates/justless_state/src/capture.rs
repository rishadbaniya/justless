use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{Builder, TempDir};

use crate::label;
use justless_core::text::{human_bytes, millis, now_ms, open_regular};
use justless_core::view_util::{StreamRangeTag, short_slice, strip_ansi_cow};
use justless_core::workspace::{Location, Workspace, lock_state, private_dir, write_json};
use justless_reports::summary::{Parser, Summary};

pub use justless_core::text::ANSI;
pub use justless_core::text::{Stream, source_digest};
static PYTHON_SOURCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*File "([^"]+)", line ([0-9]+)"#).expect("Python traceback pattern")
});
static TYPESCRIPT_SOURCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*([^()\r\n]+)\(([0-9]+),\s*[0-9]+\):").expect("TypeScript diagnostic pattern")
});
/// A compiler or checker error after a `path:line[:col]:` or `path(line,col):` prefix.
static LOCATED_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*(?:[A-Za-z]:)?[^\s:()]+(?:(?::[0-9]+){1,2}:|\([0-9]+(?:,\s*[0-9]+)?\):)\s*(?:fatal error|runtime error|error)(?-u:\b)",
    )
    .expect("located error pattern")
});
/// An exception line such as `ValueError: bad input` or `TypeError: x is undefined`.
static EXCEPTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?-u)(?:[A-Za-z_][A-Za-z0-9_.]*\.)?(?:[A-Z][A-Za-z0-9_]*)?(?:Error|Exception):(?:\s|$)",
    )
    .expect("exception pattern")
});
/// A numbered source line under a rustc diagnostic, such as `42 |     call();`.
static RUST_GUTTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?-u)\s*[0-9]+\s+\|").expect("source gutter pattern"));
const SCAN_LINE_LIMIT: usize = 256 * 1024;

pub fn diagnostic_excerpt(directory: &Path, diagnostic: &Diagnostic) -> Result<Vec<String>> {
    let file = justless_core::text::open_regular(&directory.join(diagnostic.stream.name()))?;
    let start = diagnostic.log_line.saturating_sub(2).max(1);
    let end = diagnostic.log_line.saturating_add(2);
    let mut excerpt = Vec::new();
    let mut file =
        justless_core::redact::Reader::new(file, justless_core::redact::for_archive(directory));
    let mut raw = Vec::new();
    for line in 1..=end {
        if !read_prefix(&mut file, &mut raw, SCAN_LINE_LIMIT)? {
            break;
        }
        if line >= start {
            let text = String::from_utf8_lossy(&raw);
            let text = strip_ansi_cow(&text);
            let diagnostic_text =
                cargo_message(&text).and_then(|message| rendered_message(&message));
            let text = diagnostic_text.as_deref().unwrap_or(&text).trim_end();
            let first = final_cr_frame(text.lines().next().unwrap_or(""));
            excerpt.push(format!(
                "  {}:{line}: {}",
                diagnostic.stream.name(),
                short_slice(first, 220)
            ));
        }
        raw.clear();
    }
    Ok(excerpt)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Diagnostic {
    pub location: Location,
    pub log_line: usize,
    pub stream: Stream,
}

/// A verified command's portion of archived stdout. Byte offsets are half-open;
/// line pointers are one-based and inclusive. Empty pieces have no line pointer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunPiece {
    pub command_index: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    pub first_line: Option<usize>,
    pub last_line: Option<usize>,
}

#[derive(Serialize, Deserialize)]
pub struct Run {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pieces: Vec<RunPiece>,
    pub id: String,
    pub status: i32,
    pub raw_bytes: u64,
    pub preview_bytes: usize,
    #[serde(default)]
    pub completed_ms: u64,
    #[serde(default)]
    pub family: String,
    /// The program and any known subcommand, such as `git log`, without arguments.
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub command_key: String,
    #[serde(default)]
    pub digests: Vec<String>,
    #[serde(default)]
    pub summary: Summary,
    #[serde(default)]
    pub unchanged: bool,
    /// Bytes of the footer printed after the preview, so savings count everything
    /// the agent received.
    #[serde(default)]
    pub footer_bytes: usize,
    /// The run was routed by an agent hook rather than typed by a person.
    #[serde(default)]
    pub hook: bool,
    /// How output that Justless did not capture itself reached the archive, such
    /// as a Claude Code Bash result recorded after the command ran.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// The command line, its directory relative to the root (empty at the root) and
    /// the session, so `learn` can pair a failure with its correction. A command line
    /// that may carry a credential is left empty and marked withheld.
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub argv_withheld: bool,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub session: String,
    /// Secrets replaced in the previews; absent when redaction was off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redaction: Option<justless_core::redact::Found>,
    pub diagnostics: Vec<Diagnostic>,
    pub source_digests: BTreeMap<String, String>,
    /// Bytes each stream held when the command exited. A background process can keep
    /// writing to the archive afterwards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stream_bytes: Vec<u64>,
    /// Bytes the command wrote to each stream, kept only when a stream outgrew
    /// `max_run_bytes` and its archive holds just the first bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub produced_bytes: Vec<u64>,
    /// Set on the record written before the command starts. It stays set when
    /// Justless stopped before the command finished.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unfinished: bool,
    /// A background process still held a stream when the command exited, and a
    /// drainer can keep adding its output to the archive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drained: bool,
    /// Which stream preview(s) a structured report or view replaced (`"stdout"`
    /// or `"both"`). Absent when plain previews were kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<String>,
    /// Preview byte budget applied when formatting this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_bytes: Option<usize>,
    /// Set when the budget was supplied explicitly (such as `run --max-bytes`)
    /// rather than chosen by the adaptive preview advisor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_budget: bool,
}

impl Run {
    /// Whether the run failed or may have. A pipe or a list that the Bash
    /// post-command hook recorded keeps the whole line's status, which can hide
    /// a failure.
    pub fn may_have_failed(&self) -> bool {
        self.status != 0
            || justless_core::text::exit_status_label(
                self.status,
                &self.note,
                &self.label,
                !self.pieces.is_empty(),
            ) != self.status.to_string()
    }

    fn unfinished(id: String, family: &str, label: &str, hook: bool) -> Self {
        Self {
            id,
            pieces: Vec::new(),
            status: -1,
            raw_bytes: 0,
            preview_bytes: 0,
            completed_ms: now_ms(),
            family: family.to_owned(),
            label: label.to_owned(),
            command_key: String::new(),
            digests: Vec::new(),
            summary: Summary::default(),
            unchanged: false,
            footer_bytes: 0,
            hook,
            note: String::new(),
            argv: Vec::new(),
            argv_withheld: false,
            cwd: String::new(),
            session: String::new(),
            redaction: None,
            diagnostics: Vec::new(),
            source_digests: BTreeMap::new(),
            stream_bytes: Vec::new(),
            produced_bytes: Vec::new(),
            unfinished: true,
            drained: false,
            replaced: None,
            budget_bytes: None,
            explicit_budget: false,
        }
    }

    /// One line per stream whose archive stopped at the cap, such as
    /// `[stdout archive truncated at 256.0 MB of 1228.8 MB]`.
    fn truncation(&self) -> String {
        truncation(&self.stream_bytes, &self.produced_bytes)
    }
}

fn truncation(archived: &[u64], produced: &[u64]) -> String {
    let mut text = String::new();
    for ((stream, &kept), &produced) in Stream::BOTH.iter().zip(archived).zip(produced) {
        if produced > kept {
            text.push_str(&format!(
                "[{} archive truncated at {} of {}]\n",
                stream.name(),
                human_bytes(kept),
                human_bytes(produced)
            ));
        }
    }
    text
}

/// Find run `id` in `workspace`, or else in another registered project, which is
/// returned with it. Run IDs are unique, so the project that holds it owns it.
pub fn locate_run(workspace: &Workspace, id: &str) -> Result<(Option<Workspace>, PathBuf, Run)> {
    let local = match load(workspace, id) {
        Ok((directory, run)) => return Ok((None, directory, run)),
        Err(error) => error,
    };
    if !local.to_string().starts_with("unknown run ID") {
        return Err(local);
    }
    for entry in justless_core::registry::projects() {
        if entry.root == workspace.root || !entry.root.join(".justless/runs").join(id).is_dir() {
            continue;
        }
        let Ok(owner) = Workspace::discover(Some(&entry.root)) else {
            continue;
        };
        if let Ok((directory, run)) = load(&owner, id) {
            return Ok((Some(owner), directory, run));
        }
    }
    Err(local)
}

/// Apply the compaction floor to `text`, leaving failure blocks intact.
pub fn compact_floor(text: &str) -> Option<String> {
    justless_views::floor::compact_with(text, None, None, failure_lines)
}

/// Apply the compaction floor to a captured stream whose workspace root and
/// stream name are known, collapsing external stack frames with exact archive
/// line pointers while leaving failure blocks intact.
pub fn compact_floor_stream(text: &str, workspace_root: &Path, stream: &str) -> Option<String> {
    justless_views::floor::compact_with(text, Some(workspace_root), Some(stream), failure_lines)
}

/// How a capture is labelled, started and previewed. `execute` passes `run`'s flags.
pub struct Shape<'a> {
    pub max_bytes: usize,
    pub raw: bool,
    pub session: &'a str,
    /// The subagent within `session` whose hook routed the run. Its reruns are
    /// compared only with its own, as it never saw its parent's, while the run
    /// stays the session's for the status line and `learn`.
    pub subagent: Option<&'a str>,
    pub fresh: bool,
    /// `run --window`: a filter after the command shows the agent only part of
    /// the report, so the run is never compared with another, in either direction.
    pub window: bool,
    /// The run was routed by an agent hook rather than typed by a person.
    pub hook: bool,
    /// Print the agent footer, as after a hook-routed run: nothing when every byte was
    /// shown and the command succeeded, otherwise one short line naming the run.
    pub agent_footer: bool,
    /// Label for stats, history and resume, such as `exec python3`.
    pub family: Option<String>,
    /// `run --merge`, for a command that ended in `2>&1`: the command writes both
    /// streams to one pipe, archived as stdout, unless `merge::joins` keeps them
    /// apart.
    pub merge: bool,
    /// Replaces the preview of a stdout longer than `max_bytes`, given the stdout file
    /// and the run ID. When it returns `None`, the usual preview stays.
    pub stdout_preview: Option<StdoutPreview<'a>>,
    /// Starts the process, given the run directory and the write ends of its stdout
    /// and stderr pipes, and returns its exit status once every process it started
    /// has stopped. Justless copies the pipes into the archive within
    /// `max_run_bytes`, as for any captured run.
    pub spawn: Option<Spawn<'a>>,
}

pub type Spawn<'a> = Box<dyn FnOnce(&Path, Stdio, Stdio) -> Result<i32> + 'a>;
pub type StdoutPreview<'a> = Box<dyn FnOnce(&Path, &str) -> Result<Option<Vec<u8>>> + 'a>;

#[allow(clippy::too_many_arguments)]
pub fn execute(
    workspace: &Workspace,
    args: &[OsString],
    max_bytes: usize,
    raw: bool,
    (session, subagent): (&str, Option<&str>),
    (fresh, window): (bool, bool),
    hook: bool,
    merge: bool,
) -> Result<i32> {
    execute_shaped(
        workspace,
        args,
        Shape {
            max_bytes,
            raw,
            session,
            subagent,
            fresh,
            window,
            hook,
            agent_footer: hook,
            family: None,
            merge,
            stdout_preview: None,
            spawn: None,
        },
    )
}

pub fn execute_shaped(workspace: &Workspace, args: &[OsString], shape: Shape<'_>) -> Result<i32> {
    let Shape {
        max_bytes,
        raw,
        session,
        subagent,
        fresh,
        window,
        hook,
        agent_footer,
        family,
        merge,
        stdout_preview,
        spawn,
    } = shape;
    let mut command = Command::new(&args[0]);
    command.current_dir(&workspace.cwd);
    if raw {
        command.args(&args[1..]);
        return Ok(uncaptured(&mut command, &args[0]));
    }
    let explicit_budget = !crate::adaptive::take_advised(workspace, args, max_bytes);

    let settings = workspace.settings()?;
    let selection = justless_shell::filters::Selection::for_run(args, &settings.filters)?;
    let redactor = justless_core::redact::for_run(workspace)?;
    let words: Vec<_> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    // A recursive grep would otherwise read the archived logs, including the stdout
    // file it is writing.
    if let Some(exclude) = justless_reports::search::exclude_state(&words) {
        command.arg(exclude);
    }
    command.args(&args[1..]);
    let family = family.unwrap_or_else(|| family_of(args, &selection));
    // A read-only checkout or sandbox must not stop the command itself.
    let mut archive = match Archive::create(workspace, &family, &label::label(&words), hook) {
        Ok(archive) => archive,
        // A process that `spawn` starts needs its run directory.
        Err(error) if spawn.is_some() => return Err(error.context("cannot record this run")),
        Err(error) => {
            eprintln!("justless: cannot record this run ({error:#}); running it without capture");
            return Ok(uncaptured(&mut command, &args[0]));
        }
    };
    let merged = justless_shell::merge::joins(merge, selection.profile);
    let (status, exited) = match spawn {
        Some(spawn) => (archive.run_with(spawn, settings.max_run_bytes)?, None),
        None => {
            let exited = match archive.run(&mut command, settings.max_run_bytes, merged) {
                Ok(Ok(status)) => Some(status),
                Ok(Err(error)) => {
                    eprintln!("justless: wait for {}: {error}", args[0].to_string_lossy());
                    None
                }
                Err(error) => return Ok(spawn_failure(&args[0], &error)),
            };
            (exited.map_or(1, exit_code), exited)
        }
    };

    // The command has run. From here on its output and exit status always reach the
    // caller, even when the archive cannot be read back or saved.
    let capture = Capture {
        workspace,
        args,
        words: &words,
        selection: &selection,
        max_bytes,
        explicit_budget,
        session,
        subagent,
        fresh: fresh || window,
        window,
        hook,
        agent_footer,
        merge,
        merged,
        redactor,
        retention: (settings.max_runs, settings.max_archive_bytes),
        origin: None,
        pieces: &[],
        json_grouping: settings.json_grouping,
        lossless_only: settings.lossless_only,
        ends_early: false,
    };
    match capture.record(&mut archive, family, status, stdout_preview) {
        Ok(((previews, _), footer, _)) => {
            for (stream, preview) in previews {
                if let Err(error) = stream.print(&preview)
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    eprintln!("justless: could not display {}: {error}", stream.name());
                }
            }
            // The footer goes to stderr, so a preview line still buffered on stdout
            // must reach the caller first.
            let _ = io::stdout().flush();
            if !footer.is_empty() {
                eprint!("{footer}");
            }
        }
        Err(error) => {
            eprintln!("justless: could not save run, restoring full output: {error:#}");
            let last = archive.replay(redactor);
            let truncation = archive.truncation();
            if !truncation.is_empty() {
                eprint!("{}{truncation}", separator(last));
            }
        }
    }
    signals::reraise(exited);
    Ok(status)
}

/// How stats, history and resume label a run of `args`.
fn family_of(args: &[OsString], selection: &justless_shell::filters::Selection) -> String {
    match selection.profile {
        Some(
            justless_shell::filters::Profile::Lint
            | justless_shell::filters::Profile::Search
            | justless_shell::filters::Profile::Listing,
        ) => justless_shell::filters::tool_label(args),
        Some(profile) => profile.label().to_owned(),
        None => justless_reports::summary::family(args),
    }
}

/// A command that ran elsewhere, such as in Claude Code's own shell, whose output
/// Justless archives after the fact.
pub struct Origin {
    /// The whole command line. It keys the run apart from runs Justless started, so
    /// a piped `cargo test | tail` never supersedes or compares with `cargo test`.
    /// It is hashed into the key and not stored.
    pub command: String,
    /// How `history` and `resume` name the run, such as `cargo test | tail`.
    pub label: String,
    /// Stored in the run record: how the output was captured and what it may lack.
    pub note: String,
    /// A verified source-range outline and the bytes the client would have received.
    pub outline: Option<SourceOutline>,
}

pub struct SourceOutline {
    pub text: String,
    /// Bytes the shell client showed before compaction, including any client-side trim.
    pub baseline: usize,
    /// Claude trims the trailing newline from Bash results sent to the model.
    pub trim_footer: bool,
}

/// What a recorded run shows the agent: each stream's preview, with secrets
/// replaced as in any run's preview, and the footer.
pub struct Recorded {
    pub run: Run,
    pub previews: Vec<(Stream, Vec<u8>)>,
    pub footer: String,
    /// Whether a report of the output, such as a test, patch, lint, search or
    /// listing report, replaced the stdout preview.
    pub report: bool,
}

/// Archive output that another program captured and compact it exactly as a
/// hook-routed `execute` of `args` would, without rerun comparisons. `output` is
/// stored as stdout within `max_run_bytes`, and `status` is the exit status
/// reported with it. The run is staged under `runs/.staged` and moved into place
/// once its record is written, so a hook stopped at its timeout leaves nothing in
/// `runs/`. Hooks finish within seconds, so a staged run older than a minute was
/// left by one and is removed.
pub fn record(
    workspace: &Workspace,
    args: &[OsString],
    output: &[u8],
    status: i32,
    max_bytes: usize,
    session: &str,
    origin: &Origin,
) -> Result<Recorded> {
    record_with_pieces(
        workspace,
        args,
        output,
        status,
        max_bytes,
        session,
        (origin, &[]),
    )
}

pub fn record_with_pieces(
    workspace: &Workspace,
    args: &[OsString],
    output: &[u8],
    status: i32,
    max_bytes: usize,
    session: &str,
    (origin, pieces): (&Origin, &[RunPiece]),
) -> Result<Recorded> {
    record_cut(
        workspace,
        args,
        output,
        status,
        max_bytes,
        session,
        (origin, pieces, false),
    )
}

/// `record_with_pieces`, for output that can stop in the middle of an item, as
/// `| head` can leave a patch (`ends_early`). A patch report then marks a last
/// hunk that stops short of its header's line counts.
pub fn record_cut(
    workspace: &Workspace,
    args: &[OsString],
    output: &[u8],
    status: i32,
    max_bytes: usize,
    session: &str,
    (origin, pieces, ends_early): (&Origin, &[RunPiece], bool),
) -> Result<Recorded> {
    ensure!(!args.is_empty(), "no command to record");
    let settings = workspace.settings()?;
    let selection = justless_shell::filters::Selection::for_run(args, &settings.filters)?;
    let redactor = justless_core::redact::for_run(workspace)?;
    let words: Vec<_> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let family = if origin.outline.is_some() {
        origin.label.clone()
    } else {
        family_of(args, &selection)
    };
    workspace.prepare_state()?;
    let runs = workspace.state.join("runs");
    private_dir(&runs)?;
    let staging = runs.join(".staged");
    private_dir(&staging)?;
    for entry in fs::read_dir(&staging)?.flatten() {
        if entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|time| time.elapsed().is_ok_and(|age| age.as_secs() > 60))
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    let explicit_budget = !crate::adaptive::take_advised(workspace, args, max_bytes);
    let mut archive = Archive::create_in(&staging, &family, &origin.label, true)?;
    archive.destination = Some(runs);
    archive.store(output, settings.max_run_bytes)?;
    let capture = Capture {
        workspace,
        args,
        words: &words,
        selection: &selection,
        max_bytes,
        explicit_budget,
        session,
        subagent: None,
        fresh: true,
        window: false,
        hook: true,
        agent_footer: true,
        merge: false,
        merged: false,
        redactor,
        retention: (settings.max_runs, settings.max_archive_bytes),
        origin: Some(origin),
        pieces,
        json_grouping: settings.json_grouping,
        lossless_only: settings.lossless_only,
        ends_early,
    };
    match capture.record(&mut archive, family, status, None) {
        Ok(((previews, report), footer, run)) => Ok(Recorded {
            run,
            previews,
            footer,
            report,
        }),
        Err(error) => {
            // A run that could not be recorded or moved into place is not kept.
            let _ = fs::remove_dir_all(&archive.directory);
            Err(error)
        }
    }
}

/// Run without recording, with the same exit statuses a shell reports.
fn uncaptured(command: &mut Command, program: &OsStr) -> i32 {
    match supervise(command) {
        Ok(Ok(status)) => {
            signals::reraise(Some(status));
            exit_code(status)
        }
        Ok(Err(error)) => {
            eprintln!("justless: wait for {}: {error}", program.to_string_lossy());
            1
        }
        Err(error) => spawn_failure(program, &error),
    }
}

/// Start the command and wait for it, forwarding termination signals to it. The
/// outer error is a failure to start; the inner one a failure to wait.
fn supervise(command: &mut Command) -> io::Result<io::Result<ExitStatus>> {
    signals::install();
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            signals::restore();
            return Err(error);
        }
    };
    signals::watch(child.id());
    // Stop forwarding before the command is reaped, so a late signal can never
    // reach a process that reuses its ID.
    signals::settle(child.id());
    Ok(child.wait())
}

/// A shell exits 127 when it cannot find a command and 126 when it cannot run one.
fn spawn_failure(program: &OsStr, error: &io::Error) -> i32 {
    let program = program.to_string_lossy();
    if error.kind() == io::ErrorKind::NotFound {
        if program.contains('/') || (cfg!(windows) && program.contains('\\')) {
            eprintln!("justless: {program}: No such file or directory");
        } else {
            eprintln!("justless: {program}: command not found");
        }
        127
    } else {
        eprintln!("justless: {program}: {error}");
        126
    }
}

/// The file in a run directory that the Justless process recording the run keeps
/// locked until it exits. A run with an unfinished record and a free lock belongs
/// to a Justless process that was killed.
pub const ACTIVE_LOCK: &str = "active.lock";

/// A run directory and its streams. The command writes into pipes that Justless
/// copies to the archive, so Justless decides how much of each stream is stored.
/// Justless writes and reads through handles opened before the command starts, so
/// the output stays readable even if the directory is deleted while the command runs.
struct Archive {
    directory: PathBuf,
    temporary: TempDir,
    writers: Vec<File>,
    readers: Vec<File>,
    captured: Vec<Captured>,
    /// A background process still held a stream open when the command exited, and
    /// a drainer keeps adding its output to the archive.
    late: bool,
    /// The locked `ACTIVE_LOCK`, held until Justless exits.
    active: Option<File>,
    /// The runs directory a staged run moves into once its record is saved.
    destination: Option<PathBuf>,
}

/// What the command wrote to one stream.
#[derive(Clone, Copy, Default)]
struct Captured {
    /// Bytes stored in the archive by the time the command exited.
    archived: u64,
    /// Bytes the command wrote, including any past the cap.
    produced: u64,
}

impl Archive {
    fn create(workspace: &Workspace, family: &str, label: &str, hook: bool) -> Result<Self> {
        workspace.prepare_state()?;
        let runs = workspace.state.join("runs");
        private_dir(&runs)?;
        Self::create_in(&runs, family, label, hook)
    }

    /// A new run directory under `runs`.
    fn create_in(runs: &Path, family: &str, label: &str, hook: bool) -> Result<Self> {
        let temporary = Builder::new()
            .prefix("run-")
            .rand_bytes(12)
            .tempdir_in(runs)
            .with_context(|| format!("create a run in {}", runs.display()))?;
        let directory = temporary.path().to_path_buf();
        // Lock before the first record exists, so `prune` never sees a record of a
        // live run without its lock held.
        let active = lock_active(&directory.join(ACTIVE_LOCK));
        let mut writers = Vec::new();
        let mut readers = Vec::new();
        for stream in Stream::BOTH {
            let path = directory.join(stream.name());
            writers
                .push(File::create(&path).with_context(|| format!("create {}", path.display()))?);
            readers.push(File::open(&path)?);
        }
        // A record written before the command starts keeps the run listed and
        // replayable if Justless is killed before the command finishes.
        let id = id_of(&directory);
        let _ = write_json(
            &directory.join("record.json"),
            &Run::unfinished(id, family, label, hook),
        );
        Ok(Self {
            directory,
            temporary,
            writers,
            readers,
            captured: vec![Captured::default(); 2],
            late: false,
            active,
            destination: None,
        })
    }

    /// Store output that another program captured as stdout, at most `cap` bytes of
    /// it, and leave stderr empty.
    fn store(&mut self, output: &[u8], cap: u64) -> Result<()> {
        let mut writers = std::mem::take(&mut self.writers).into_iter();
        let Some(mut stdout) = writers.next() else {
            anyhow::bail!("the output is already stored");
        };
        let kept = &output[..output.len().min(usize::try_from(cap).unwrap_or(usize::MAX))];
        stdout.write_all(kept).context("archive stdout")?;
        self.captured[Stream::Stdout.index()] = Captured {
            archived: kept.len() as u64,
            produced: output.len() as u64,
        };
        Ok(())
    }

    /// Move a staged run into the runs directory, once its record is saved.
    fn publish(&mut self) -> Result<()> {
        let Some(runs) = self.destination.take() else {
            return Ok(());
        };
        let target = runs.join(self.id());
        fs::rename(&self.directory, &target)
            .with_context(|| format!("move the run into {}", runs.display()))?;
        self.directory = target;
        Ok(())
    }

    /// The final record is saved, so the run no longer needs its lock file. The
    /// lock itself is held until Justless exits.
    fn finish(&self) {
        if self.active.is_some() {
            let _ = fs::remove_file(self.directory.join(ACTIVE_LOCK));
        }
    }

    /// Run the command into the archive, storing at most `cap` bytes of each stream.
    /// Output past the cap is still read and counted, so the command never blocks
    /// and its exit status is unchanged. Termination signals sent to Justless reach
    /// the command, and Justless finishes the record once the command exits. With
    /// `merged`, the command writes both streams to one pipe, as a shell's `2>&1`
    /// gives it, and the stdout archive keeps them in the order they were written,
    /// under the same cap. The stderr archive then stays empty.
    fn run(
        &mut self,
        command: &mut Command,
        cap: u64,
        merged: bool,
    ) -> io::Result<io::Result<ExitStatus>> {
        let mut writers = std::mem::take(&mut self.writers).into_iter();
        let (Some(stdout_file), Some(stderr_file)) = (writers.next(), writers.next()) else {
            return Err(io::Error::other("the command already ran"));
        };
        let shared = if merged {
            let (reader, writer) = io::pipe()?;
            command.stdout(writer.try_clone()?).stderr(writer);
            Some(reader)
        } else {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            None
        };
        signals::install();
        let spawned = command.spawn();
        if shared.is_some() {
            // `Command` keeps the write ends it was given. Close them here, so the
            // pipe closes once the command and its children are done with it.
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                signals::restore();
                return Err(error);
            }
        };
        signals::watch(child.id());
        let exited = Arc::new(AtomicBool::new(false));
        // A merged run has one pipe, which fills the stdout archive.
        let (shared, stdout_file) = match shared {
            Some(pipe) => {
                let exited = Arc::clone(&exited);
                let pumped = std::thread::spawn(move || {
                    pump(pipe, stdout_file, cap, Stream::Stdout, &exited)
                });
                (Some(pumped), None)
            }
            None => (None, Some(stdout_file)),
        };
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let stdout = stdout.zip(stdout_file).map(|(pipe, file)| {
            let exited = Arc::clone(&exited);
            std::thread::spawn(move || pump(pipe, file, cap, Stream::Stdout, &exited))
        });
        let stderr = stderr.map(|pipe| {
            let exited = Arc::clone(&exited);
            std::thread::spawn(move || pump(pipe, stderr_file, cap, Stream::Stderr, &exited))
        });
        // Stop forwarding before the command is reaped, so a late signal can never
        // reach a process that reuses its ID.
        signals::settle(child.id());
        exited.store(true, Ordering::SeqCst);
        let status = child.wait();
        // A pipe that a background process still holds goes to a drainer, so that
        // process can keep writing, within the cap, after Justless exits.
        if let Some(pumped) = shared.map(joined) {
            self.collect(Stream::Stdout, pumped, cap);
        }
        if let Some(pumped) = stdout.map(joined) {
            self.collect(Stream::Stdout, pumped, cap);
        }
        if let Some(pumped) = stderr.map(joined) {
            self.collect(Stream::Stderr, pumped, cap);
        }
        Ok(status)
    }

    /// Run a process that `spawn` starts on the write ends of the stream pipes, storing
    /// at most `cap` bytes of each stream. The pipes are read while `spawn` runs, and
    /// once it returns they are read as `run` reads them after its command exits.
    /// `spawn` handles signals and stops what it started.
    fn run_with(&mut self, spawn: Spawn<'_>, cap: u64) -> Result<i32> {
        let mut writers = std::mem::take(&mut self.writers).into_iter();
        let (Some(stdout_file), Some(stderr_file)) = (writers.next(), writers.next()) else {
            anyhow::bail!("the command already ran");
        };
        let (stdout_pipe, stdout_end) = io::pipe().context("create the stdout pipe")?;
        let (stderr_pipe, stderr_end) = io::pipe().context("create the stderr pipe")?;
        let exited = Arc::new(AtomicBool::new(false));
        let stdout = {
            let exited = Arc::clone(&exited);
            std::thread::spawn(move || pump(stdout_pipe, stdout_file, cap, Stream::Stdout, &exited))
        };
        let stderr = {
            let exited = Arc::clone(&exited);
            std::thread::spawn(move || pump(stderr_pipe, stderr_file, cap, Stream::Stderr, &exited))
        };
        // `spawn` owns the write ends, so they are closed once it returns.
        let status = spawn(&self.directory, stdout_end.into(), stderr_end.into());
        exited.store(true, Ordering::SeqCst);
        self.collect(Stream::Stdout, joined(stdout), cap);
        self.collect(Stream::Stderr, joined(stderr), cap);
        status
    }

    fn collect<R: Into<Stdio>>(&mut self, stream: Stream, pumped: Pumped<R>, cap: u64) {
        let Pumped {
            file,
            captured,
            open,
        } = pumped;
        self.captured[stream.index()] = captured;
        if let Some(pipe) = open {
            self.late |= hand_off(pipe, file, cap.saturating_sub(captured.archived));
        }
    }

    fn id(&self) -> String {
        id_of(&self.directory)
    }

    /// Stream sizes when the command exited. Later writes by background processes
    /// stay in the archive but are not part of the record.
    fn lengths(&self) -> Vec<u64> {
        self.captured.iter().map(|c| c.archived).collect()
    }

    /// What each stream produced, when a stream outgrew the cap.
    fn produced(&self) -> Vec<u64> {
        if self.captured.iter().all(|c| c.produced == c.archived) {
            return Vec::new();
        }
        self.captured.iter().map(|c| c.produced).collect()
    }

    fn truncation(&self) -> String {
        truncation(&self.lengths(), &self.produced())
    }

    fn keep(&mut self) {
        self.temporary.disable_cleanup(true);
    }

    /// Store an unchanged run's streams once: link them to the identical streams of
    /// the run it matched instead of keeping a second copy. A stream that a drainer
    /// can still extend is never linked, so neither run takes on the other's late
    /// output.
    fn share(&self, prior: &Path, earlier: &Run, run: &Run) {
        if earlier.drained || run.drained || earlier.stream_bytes != run.stream_bytes {
            return;
        }
        for (stream, &length) in Stream::BOTH.into_iter().zip(&run.stream_bytes) {
            let source = prior.join(stream.name());
            let target = self.directory.join(stream.name());
            let same_length = |path: &Path| fs::metadata(path).is_ok_and(|m| m.len() == length);
            if length == 0 || !same_length(&source) || !same_length(&target) {
                continue;
            }
            let link = self.directory.join(format!(".{}.link", stream.name()));
            if fs::hard_link(&source, &link).is_ok() && fs::rename(&link, &target).is_err() {
                let _ = fs::remove_file(&link);
            }
        }
    }

    /// Print both complete streams from the open handles, with secrets replaced as
    /// in a preview. Returns the last byte printed.
    fn replay(&self, redactor: Option<&justless_core::redact::Redactor>) -> Option<u8> {
        let mut last = None;
        for (stream, mut file) in Stream::BOTH.into_iter().zip(&self.readers) {
            match file.seek(SeekFrom::Start(0)).and_then(|_| {
                copy_out(
                    &mut justless_core::redact::Reader::new(file, redactor),
                    stream,
                )
            }) {
                Ok((byte, _)) => last = byte.or(last),
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
                Err(error) => eprintln!("justless: could not replay {}: {error}", stream.name()),
            }
        }
        last
    }
}

fn joined<T>(thread: std::thread::JoinHandle<T>) -> T {
    thread
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// A stream's pipe after the command exited.
struct Pumped<R> {
    file: File,
    captured: Captured,
    /// The pipe, when a background process still held it open.
    open: Option<R>,
}

#[cfg(unix)]
trait Source: Read + std::os::fd::AsRawFd {}
#[cfg(unix)]
impl<T: Read + std::os::fd::AsRawFd> Source for T {}
#[cfg(not(unix))]
trait Source: Read {}
#[cfg(not(unix))]
impl<T: Read> Source for T {}

/// How long an empty pipe may stay open after the command exited before it counts
/// as held by a background process. macOS can show the end of the pipe several
/// milliseconds after the exit under heavy load.
const CLOSE_GRACE_MILLISECONDS: i32 = 250;

/// Copy a stream's pipe into its archive file until the pipe closes, storing at
/// most `cap` bytes and counting the rest. Each chunk is written at once, so a
/// killed Justless leaves what it read on disk. Once `exited` is set, only the
/// bytes already waiting in the pipe are still the command's. After them, a pipe
/// that a background process still holds is returned instead of waited on, even
/// when that process keeps writing. An empty pipe gets `CLOSE_GRACE_MILLISECONDS`
/// to close first.
fn pump<R: Source>(
    mut pipe: R,
    mut file: File,
    cap: u64,
    stream: Stream,
    exited: &AtomicBool,
) -> Pumped<R> {
    let mut captured = Captured::default();
    let mut buffer = vec![0; 64 * 1024];
    let mut failed = false;
    // The command's bytes still in the pipe, counted when its exit is first seen.
    let mut left = None;
    loop {
        let done = exited.load(Ordering::SeqCst);
        if done && left.is_none() {
            left = pending(&pipe);
        }
        let ready = match left {
            // Readable with nothing waiting means every writer closed the pipe. The
            // kernel can report the exit a moment before the command's end of the
            // pipe closes, so a pipe still open waits a little for that.
            Some(0) => match pending(&pipe) {
                Some(0) => readable(&pipe, CLOSE_GRACE_MILLISECONDS)
                    .map(|ready| ready && pending(&pipe) == Some(0)),
                _ => Ok(false),
            },
            Some(_) => Ok(true),
            None => readable(&pipe, if done { 0 } else { 50 }),
        };
        match ready {
            Ok(true) => {}
            Ok(false) if done => {
                return Pumped {
                    file,
                    captured,
                    open: Some(pipe),
                };
            }
            Ok(false) => continue,
            Err(_) => break,
        }
        let limit = left.map_or(buffer.len(), |left| {
            usize::try_from(left).map_or(buffer.len(), |left| left.clamp(1, buffer.len()))
        });
        let read = match pipe.read(&mut buffer[..limit]) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if let Some(left) = &mut left {
            *left = left.saturating_sub(read as u64);
        }
        captured.produced += read as u64;
        let room = usize::try_from(cap.saturating_sub(captured.archived)).unwrap_or(usize::MAX);
        let mut chunk = &buffer[..read.min(room)];
        while !failed && !chunk.is_empty() {
            match file.write(chunk) {
                Ok(0) => failed = true,
                Ok(written) => {
                    captured.archived += written as u64;
                    chunk = &chunk[written..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    eprintln!(
                        "justless: could not archive {}: {error}; the rest is not stored",
                        stream.name()
                    );
                    failed = true;
                }
            }
        }
    }
    Pumped {
        file,
        captured,
        open: None,
    }
}

/// Whether the pipe has data or has closed, waiting up to `milliseconds`.
#[cfg(unix)]
fn readable(pipe: &impl std::os::fd::AsRawFd, milliseconds: libc::c_int) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one initialized pollfd for a descriptor this thread owns.
        let ready = unsafe { libc::poll(&mut poll, 1, milliseconds) };
        if ready >= 0 {
            return Ok(ready > 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Without `poll`, a read waits for data, so the pipe is read until it closes.
#[cfg(not(unix))]
fn readable<T>(_: &T, _: i32) -> io::Result<bool> {
    Ok(true)
}

/// The bytes waiting in the pipe.
#[cfg(unix)]
fn pending(pipe: &impl std::os::fd::AsRawFd) -> Option<u64> {
    let mut count: libc::c_int = 0;
    // SAFETY: FIONREAD stores the byte count in the initialized integer.
    let result = unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut count) };
    (result == 0).then(|| u64::try_from(count).unwrap_or(0))
}

#[cfg(not(unix))]
fn pending<T>(_: &T) -> Option<u64> {
    None
}

/// Start `justless drain` with the pipe as its input and the archive file as its
/// output, in its own process group so a terminal interrupt meant for the command
/// does not stop it. Returns whether it started; otherwise the pipe closes.
#[cfg(unix)]
fn hand_off(pipe: impl Into<Stdio>, file: File, room: u64) -> bool {
    use std::os::unix::process::CommandExt;
    let Ok(program) = std::env::current_exe() else {
        return false;
    };
    Command::new(program)
        .args(["drain", &room.to_string()])
        .current_dir("/")
        .stdin(pipe)
        .stdout(file)
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .is_ok()
}

#[cfg(not(unix))]
fn hand_off(_: impl Into<Stdio>, _: File, _: u64) -> bool {
    false
}

/// `justless drain ROOM`: copy up to ROOM bytes from standard input to standard
/// output, then read and discard the rest until every writer closes the pipe. It
/// stores output that a background process writes after its command exited.
pub fn drain(room: u64) -> Result<i32> {
    #[cfg(unix)]
    let mut output = File::from(std::os::fd::AsFd::as_fd(&io::stdout()).try_clone_to_owned()?);
    #[cfg(not(unix))]
    let mut output = io::stdout().lock();
    let mut input = io::stdin().lock();
    let mut room = usize::try_from(room).unwrap_or(usize::MAX);
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        let keep = read.min(room);
        if keep > 0 {
            if output.write_all(&buffer[..keep]).is_err() {
                room = 0;
            } else {
                room -= keep;
            }
        }
    }
    output.flush()?;
    Ok(0)
}

/// Create and lock a run's `ACTIVE_LOCK`. The handle is not inherited by the
/// command, so the lock ends with Justless. Where locks are unavailable, the file is
/// removed and `prune` judges the run by its age instead.
fn lock_active(path: &Path) -> Option<File> {
    let file = File::create(path).ok()?;
    if file.lock().is_ok() {
        return Some(file);
    }
    drop(file);
    let _ = fs::remove_file(path);
    None
}

/// Whether a run whose record is unfinished or missing is still being recorded.
/// `None` means the run has no lock file, from a Justless that could not lock it
/// or that did not create one, or because its directory was created a moment ago.
pub fn recording(directory: &Path) -> Option<bool> {
    let file = justless_core::text::open_regular(&directory.join(ACTIVE_LOCK)).ok()?;
    match file.try_lock() {
        Ok(()) => Some(false),
        Err(fs::TryLockError::WouldBlock) => Some(true),
        Err(fs::TryLockError::Error(_)) => None,
    }
}

fn id_of(directory: &Path) -> String {
    directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(unix)]
mod signals {
    //! Forward SIGTERM and SIGHUP to the command at once. The command shares
    //! Justless's process group, so a terminal interrupt or a SIGINT or SIGQUIT
    //! sent to the whole group already reaches it. Justless forwards those only
    //! if the command is still running 200 ms after Justless received one, so a
    //! signal sent to Justless alone still stops the command, and a command that
    //! exits promptly from a group interrupt is not interrupted again. One that
    //! takes longer to exit receives it twice. Like a shell waiting for a
    //! foreground job, Justless waits for the command to exit and then finishes
    //! the record. Once the command has exited, the default dispositions return,
    //! so another signal stops Justless as usual. Any signal that stopped the
    //! command, along with group interrupts (`SIGINT` and `SIGQUIT`), are the
    //! exception: Justless's own copy can arrive just after the command exited
    //! (even when the command handled the interrupt and exited cleanly), so they
    //! are only recorded until the preview is out.
    use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

    static CHILD: AtomicI32 = AtomicI32::new(0);
    static RECEIVED: AtomicI32 = AtomicI32::new(0);
    /// The interrupt to forward when the grace period ends.
    static PENDING: AtomicI32 = AtomicI32::new(0);
    static INSTALLED: AtomicU64 = AtomicU64::new(0);
    /// Signals whose handlers stay until `reraise`: any signal that stopped the
    /// command, plus `SIGINT` and `SIGQUIT`, which a process-group interrupt can
    /// still deliver to Justless after a command catches its copy and exits.
    static HELD: AtomicU64 = AtomicU64::new(0);
    const FORWARDED: [libc::c_int; 2] = [libc::SIGTERM, libc::SIGHUP];
    /// SIGALRM ends the grace period of an interrupt, so its handler goes first.
    const OBSERVED: [libc::c_int; 5] = [
        libc::SIGALRM,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
    ];
    /// How long the command may take to exit from an interrupt it received itself.
    const GRACE_MICROSECONDS: libc::suseconds_t = 200_000;

    extern "C" fn handle(signal: libc::c_int) {
        let child = CHILD.load(Ordering::SeqCst);
        if signal == libc::SIGALRM {
            let pending = PENDING.swap(0, Ordering::SeqCst);
            if child > 0 && pending != 0 {
                // SAFETY: kill is async-signal-safe, and the command is not yet reaped.
                unsafe { libc::kill(child, pending) };
            }
            return;
        }
        RECEIVED.store(signal, Ordering::SeqCst);
        if FORWARDED.contains(&signal) {
            if child > 0 {
                // SAFETY: kill is async-signal-safe, and the command is not yet reaped.
                unsafe { libc::kill(child, signal) };
            }
        } else {
            PENDING.store(signal, Ordering::SeqCst);
            if child > 0 {
                arm(GRACE_MICROSECONDS);
            }
        }
    }

    /// Deliver SIGALRM after `microseconds`, or cancel it with 0. The timer is set
    /// only while the SIGALRM handler is installed.
    fn arm(microseconds: libc::suseconds_t) {
        if INSTALLED.load(Ordering::SeqCst) & (1 << libc::SIGALRM) == 0 {
            return;
        }
        // SAFETY: setitimer is a plain system call with no shared state in libc,
        // and the structure is fully initialized.
        unsafe {
            let mut timer: libc::itimerval = std::mem::zeroed();
            timer.it_value.tv_usec = microseconds;
            libc::setitimer(libc::ITIMER_REAL, &timer, std::ptr::null_mut());
        }
    }

    pub fn install() {
        RECEIVED.store(0, Ordering::SeqCst);
        PENDING.store(0, Ordering::SeqCst);
        HELD.store(0, Ordering::SeqCst);
        for signal in OBSERVED {
            // SAFETY: the handler only touches atomics and calls kill and
            // setitimer. A signal that is already ignored, as under nohup, stays
            // ignored so the command inherits that disposition.
            unsafe {
                let mut current: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &mut current) != 0
                    || current.sa_sigaction == libc::SIG_IGN
                {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handle as extern "C" fn(libc::c_int) as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, std::ptr::null_mut()) == 0 {
                    INSTALLED.fetch_or(1 << signal, Ordering::SeqCst);
                }
            }
        }
    }

    pub fn watch(pid: u32) {
        let Ok(pid) = i32::try_from(pid) else {
            return;
        };
        CHILD.store(pid, Ordering::SeqCst);
        // A signal that arrived while the command was starting.
        let early = RECEIVED.load(Ordering::SeqCst);
        if FORWARDED.contains(&early) {
            // SAFETY: pid is the command just started, and it is not yet reaped.
            unsafe { libc::kill(pid, early) };
        } else if PENDING.load(Ordering::SeqCst) != 0 {
            arm(GRACE_MICROSECONDS);
        }
    }

    /// Wait until the command exits without reaping it, then stop forwarding.
    pub fn settle(pid: u32) {
        let mut ended = 0;
        loop {
            // SAFETY: WNOWAIT leaves the exited command for Child::wait to reap, and
            // si_status is read only from a child state change that waitid filled.
            let (waited, info) = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                let waited =
                    libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT);
                (waited, info)
            };
            if waited == 0 {
                if matches!(info.si_code, libc::CLD_KILLED | libc::CLD_DUMPED) {
                    // SAFETY: as above.
                    let signal = unsafe { info.si_status() };
                    let held = signal != libc::SIGALRM && OBSERVED.contains(&signal);
                    ended = if held { signal } else { 0 };
                }
                break;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break;
            }
        }
        // A group signal reaches Justless and the command together, but Justless
        // can take its copy after the command is gone, whether the command died
        // from the signal or caught it and exited. Hold group interrupts and any
        // fatal signal until `reraise`, so a late copy cannot stop Justless
        // before the preview is out.
        let mut held = (1u64 << libc::SIGINT) | (1u64 << libc::SIGQUIT);
        if ended > 0 {
            held |= 1u64 << ended;
        }
        HELD.store(held, Ordering::SeqCst);
        restore();
    }

    /// Exit from the signal that stopped the command when Justless received it
    /// too, after the preview is out, so a calling shell stops its script just as
    /// it would for the command itself.
    pub fn reraise(status: Option<std::process::ExitStatus>) {
        use std::os::unix::process::ExitStatusExt;
        let held = HELD.swap(0, Ordering::SeqCst);
        let received = RECEIVED.swap(0, Ordering::SeqCst);
        PENDING.store(0, Ordering::SeqCst);
        if let Some(signal) = status.and_then(|status| status.signal())
            && received == signal
        {
            let _ = std::io::Write::flush(&mut std::io::stdout());
            // SAFETY: restores the default action and raises the signal on Justless.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
        }
        let clear = INSTALLED.fetch_and(!held, Ordering::SeqCst) & held;
        for signal in OBSERVED {
            if clear & (1u64 << signal) != 0 {
                // SAFETY: restores the default action for signals `settle` held.
                unsafe { libc::signal(signal, libc::SIG_DFL) };
            }
        }
        RECEIVED.store(0, Ordering::SeqCst);
        PENDING.store(0, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub fn state() -> (i32, i32) {
        (
            RECEIVED.load(Ordering::SeqCst),
            PENDING.load(Ordering::SeqCst),
        )
    }

    /// Restore the default action of each signal set by `install`, except the ones
    /// `settle` holds. SIGALRM keeps its handler, which does nothing once the
    /// command is gone, since a grace period can end just before it is cancelled.
    pub fn restore() {
        CHILD.store(0, Ordering::SeqCst);
        PENDING.store(0, Ordering::SeqCst);
        arm(0);
        let kept = (1u64 << libc::SIGALRM) | HELD.load(Ordering::SeqCst);
        let installed = INSTALLED.fetch_and(kept, Ordering::SeqCst) & !kept;
        for signal in OBSERVED {
            if installed & (1 << signal) != 0 {
                // SAFETY: restores the default action for a signal set above.
                unsafe { libc::signal(signal, libc::SIG_DFL) };
            }
        }
    }
}

#[cfg(not(unix))]
mod signals {
    pub fn install() {}
    pub fn watch(_: u32) {}
    pub fn settle(_: u32) {}
    pub fn reraise(_: Option<std::process::ExitStatus>) {}
    pub fn restore() {}
}

/// The preview of each stream, in display order.
type Previews = Vec<(Stream, Vec<u8>)>;

/// The settings of one captured run.
struct Capture<'a> {
    workspace: &'a Workspace,
    args: &'a [OsString],
    words: &'a [&'a str],
    selection: &'a justless_shell::filters::Selection,
    max_bytes: usize,
    /// `max_bytes` was supplied explicitly rather than chosen by `adaptive`.
    explicit_budget: bool,
    session: &'a str,
    /// See `Shape::subagent`.
    subagent: Option<&'a str>,
    fresh: bool,
    /// Keep no baseline for a later run to compare with (see `Shape::window`).
    window: bool,
    hook: bool,
    agent_footer: bool,
    /// `run --merge` was given.
    merge: bool,
    /// The command wrote both streams to the stdout archive.
    merged: bool,
    /// Replaces secrets in what the agent sees; the archive keeps the original bytes.
    redactor: Option<&'a justless_core::redact::Redactor>,
    /// The most runs and archive bytes to keep.
    retention: (usize, u64),
    /// Output another program captured, recorded after its command ran.
    origin: Option<&'a Origin>,
    pieces: &'a [RunPiece],
    /// `json_grouping` from the settings.
    json_grouping: bool,
    /// `lossless_only` from the settings: allow only bijective/lossless views
    /// and never elide/truncate output lines.
    lossless_only: bool,
    /// The output can stop in the middle of an item.
    ends_early: bool,
}

impl Capture<'_> {
    /// Scan the archived streams, save the record and return the previews and footer.
    /// `stdout_preview` can replace the preview of a stdout longer than `max_bytes`.
    /// A panic in a summary or view is an error like any other, so the caller still
    /// restores the command's output and exit status.
    fn record(
        &self,
        archive: &mut Archive,
        family: String,
        status: i32,
        stdout_preview: Option<StdoutPreview<'_>>,
    ) -> Result<((Previews, bool), String, Run)> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.record_unguarded(archive, family, status, stdout_preview)
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("an internal error stopped the preview")))
    }

    fn record_unguarded(
        &self,
        archive: &mut Archive,
        family: String,
        status: i32,
        stdout_preview: Option<StdoutPreview<'_>>,
    ) -> Result<((Previews, bool), String, Run)> {
        let Self {
            workspace,
            args,
            words,
            selection,
            max_bytes,
            explicit_budget,
            session,
            subagent,
            fresh,
            window,
            hook,
            agent_footer,
            merge,
            merged,
            redactor,
            retention,
            origin,
            pieces,
            json_grouping,
            lossless_only,
            ends_early,
        } = *self;
        let directory = archive.directory.clone();
        let lengths = archive.lengths();
        let argv: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let argv_withheld = justless_core::privacy::withhold_command(&argv);
        let mut run = Run {
            pieces: pieces.to_vec(),
            status,
            raw_bytes: lengths.iter().sum(),
            stream_bytes: lengths.clone(),
            produced_bytes: archive.produced(),
            unfinished: false,
            drained: archive.late,
            budget_bytes: Some(max_bytes),
            explicit_budget,
            label: origin.map_or_else(|| label::label(words), |o| o.label.clone()),
            note: origin.map(|o| o.note.clone()).unwrap_or_default(),
            argv: if argv_withheld { Vec::new() } else { argv },
            argv_withheld,
            cwd: workspace
                .cwd
                .strip_prefix(&workspace.root)
                .map(|dir| {
                    let s = dir.to_string_lossy();
                    #[cfg(windows)]
                    {
                        s.replace('\\', "/")
                    }
                    #[cfg(not(windows))]
                    {
                        s.into_owned()
                    }
                })
                .unwrap_or_default(),
            session: session.to_owned(),
            redaction: redactor.map(|r| justless_core::redact::Found::new(r.fingerprint())),
            ..Run::unfinished(archive.id(), &family, "", hook)
        };
        let resolved_selection = selection.for_status(status);
        let selection = resolved_selection.as_ref();
        // A file's content, as `git show REV:PATH` prints it, is no patch or commit
        // whatever it holds.
        let prints_file = justless_views::floor::prints_file(words);
        let mut parser = Parser::new(
            if prints_file { "" } else { &run.family },
            selection.profile,
        );
        if ends_early {
            parser.ends_early();
        }
        let task_runner = (!lossless_only && !selection.custom && !prints_file)
            .then(|| task_runner_kind(words))
            .flatten();
        let mut lint_fallback = false;
        let mut lint = if lossless_only {
            None
        } else if selection.profile == Some(justless_shell::filters::Profile::Lint) {
            Some(justless_reports::lint::Lint::new(&workspace.root))
        } else if let Some(tool) = justless_reports::lint::known_tool_for_words(words) {
            Some(justless_reports::lint::Lint::for_tool(
                &workspace.root,
                tool,
            ))
        } else if task_runner.is_some() {
            lint_fallback = true;
            Some(justless_reports::lint::Lint::new(&workspace.root))
        } else {
            None
        };
        let mut js_fallback = (!lossless_only
            && !selection.custom
            && selection.profile.is_none()
            && task_runner == Some(TaskRunnerKind::TestOrLint))
        .then(justless_reports::js_tests::Scan::default);
        let mut grouping = if lossless_only {
            (!merged && origin.is_none() && !ends_early)
                .then(|| justless_reports::gitview::View::select(words, max_bytes))
                .flatten()
                .filter(|view| matches!(view, justless_reports::gitview::View::Blame(_)))
                .map(Grouping::Git)
        } else {
            match selection.profile {
                Some(justless_shell::filters::Profile::Search) => Some(Grouping::Search(
                    justless_reports::search::Search::new(&workspace.cwd, words),
                )),
                Some(justless_shell::filters::Profile::Listing) => Some(Grouping::Listing(
                    justless_reports::listing::Listing::new(words),
                )),
                // A joined stderr, output another program cut or recorded, or a
                // stream cut short would make the counts of a log or status wrong.
                None if !merged && origin.is_none() && !ends_early => {
                    justless_reports::gitview::View::select(words, max_bytes).map(Grouping::Git)
                }
                _ => None,
            }
        };
        let mut locations = Locations::default();
        let mut previews = Vec::new();
        // Output that reaches the agent directly, so a reformatted stream breaks no
        // program that parses it, and that is not a file's content.
        let direct = hook && !prints_file;
        // The JSON that a hook-routed read such as `gh api` or `kubectl get -o json`
        // prints stays byte for byte when it is shown whole, unless a view that
        // decodes to the same data is smaller (see `json_view`), so the floor leaves
        // its stdout. Claude Code's post-run hook, which records such a command after
        // it ran (`origin`), keeps the floor.
        let json = origin.is_none() && justless_shell::filters::json_output(words);
        // Whether each stream, after redaction, fits the budget and is shown whole,
        // and how many secrets it held.
        let mut fit_whole = [true; 2];
        let mut secrets = [0; 2];
        for (index, stream) in Stream::BOTH.into_iter().enumerate() {
            let before = run.redaction.as_ref().map_or(0, |found| found.count);
            let (preview, fits) = scan(
                workspace,
                &archive.readers[index],
                lengths[index],
                stream,
                max_bytes,
                lossless_only,
                redactor,
                &mut run,
                &mut Observers {
                    parser: &mut parser,
                    selection,
                    lint: &mut lint,
                    js_fallback: &mut js_fallback,
                    grouping: &mut grouping,
                    locations: &mut locations,
                },
            )
            .with_context(|| format!("read {}", stream.name()))?;
            // A stream shown whole gets the floor too when it reaches the agent
            // directly, since a typed run may feed a pipe, and when that saves more
            // than the footer that then names the run.
            let preview = match std::str::from_utf8(&preview)
                .ok()
                .filter(|_| !lossless_only && direct && fits && !(json && index == 0))
                .and_then(|text| compact_floor_stream(text, &workspace.root, stream.name()))
            {
                Some(compact) if compact.len() + 64 < preview.len() => compact.into_bytes(),
                _ => preview,
            };
            fit_whole[index] = fits;
            secrets[index] = run.redaction.as_ref().map_or(0, |found| found.count) - before;
            previews.push((stream, preview));
        }
        locations.finish(&mut run);
        let stdout_fits = fit_whole[0];

        run.summary = parser.finish();
        // A truncated archive holds only a prefix, whose totals can add up and still
        // leave out what came after it.
        if !run.produced_bytes.is_empty() {
            run.summary.cargo = None;
            run.summary.js = None;
            run.summary.xcodebuild = None;
        }
        if run.summary.kind.is_empty()
            && run.produced_bytes.is_empty()
            && let Some(js_report) = js_fallback.and_then(|scan| scan.finish())
            && (status == 0 || !js_report.failures.is_empty())
        {
            run.summary.kind = "tests".into();
            run.summary.items = js_report.summary_items();
            run.summary.outcomes = js_report.totals.clone();
            run.summary.js = Some(js_report);
        }
        let shown: usize = previews.iter().map(|(_, bytes)| bytes.len()).sum();
        let read_stdout = |limit: u64| {
            read_redacted_text(
                &archive.readers[0],
                lengths[0],
                limit,
                redactor,
                secrets[0] > 0,
            )
        };
        let read_pair = |check_sum: bool| {
            read_redacted_pair(
                &archive.readers,
                &lengths,
                redactor,
                &secrets,
                VIEW_LIMIT,
                check_sum,
            )
        };
        let polyglot_report = {
            use justless_reports::polyglot_tests::Runner as PR;
            if !lossless_only
                && run.produced_bytes.is_empty()
                && selection.profile.is_none()
                && let Some(runner) = justless_reports::polyglot_tests::runner_for_words(words)
                && (!merged
                    || matches!(
                        runner,
                        PR::Pytest
                            | PR::Unittest
                            | PR::GoTest
                            | PR::Dotnet
                            | PR::Maven
                            | PR::Gradle
                            | PR::Swift
                            | PR::Ctest
                            | PR::Mix
                            | PR::Deno
                            | PR::DartTest
                    ))
            {
                read_pair(true).and_then(|[out, err]| {
                    justless_reports::polyglot_tests::format(
                        runner,
                        &out,
                        &err,
                        Some(run.status),
                        max_bytes,
                    )
                })
            } else if !lossless_only
                && !selection.custom
                && run.produced_bytes.is_empty()
                && run.summary.js.is_none()
                && (task_runner == Some(TaskRunnerKind::TestOrLint)
                    || selection.profile == Some(justless_shell::filters::Profile::JsTests))
            {
                read_pair(true).and_then(|[out, err]| {
                    auto_detect_polyglot_tests(&out, &err, run.status, max_bytes)
                })
            } else {
                None
            }
        };
        if let Some(poly) = &polyglot_report {
            run.summary.kind = "tests".to_owned();
            run.summary.items = poly
                .items
                .iter()
                .map(justless_reports::polyglot_tests::FailureItem::to_summary_item)
                .collect();
            if run.summary.outcomes.is_empty()
                && let Some(first) = poly.text.lines().find(|line| !line.trim().is_empty())
            {
                run.summary.outcomes.push(first.trim().to_owned());
            }
        }
        if lint_fallback && (run.summary.js.is_some() || polyglot_report.is_some()) {
            lint = None;
        }
        let mut key = Sha256::new();
        for field in std::iter::once(workspace.cwd.as_os_str().as_encoded_bytes())
            .chain(args.iter().map(|arg| arg.as_encoded_bytes()))
            .chain(origin.map(|o| o.command.as_bytes()))
        {
            key.update((field.len() as u64).to_le_bytes());
            key.update(field);
        }
        run.command_key = format!("{:x}", key.clone().finalize());
        key.update(subagent.unwrap_or(session).as_bytes());
        key.update(max_bytes.to_le_bytes());
        let baselines = workspace.state.join("baselines");
        let baseline = baselines.join(format!("{:x}", key.finalize()));
        let guard = private_dir(&baselines)
            .and_then(|()| lock_state(&workspace.state.join("capture.lock")))
            .map_err(|err| {
                eprintln!("justless: could not track this baseline: {err:#}");
                err
            })
            .ok();
        let previous = if fresh || guard.is_none() {
            None
        } else {
            justless_core::text::read_regular_to_string(&baseline)
                .ok()
                .and_then(|id| load(workspace, id.trim()).ok())
                .map(|(_, run)| run)
                .filter(|prior| !prior.unfinished && !run.summary.other_commits(&prior.summary))
        };
        // A truncated archive holds only a prefix, so its digests cannot show that
        // two runs printed the same output. Digests cover what each stream held
        // when the command exited, which is what the record describes, so a
        // drained run can still match: late background output is not part of
        // either record, and `share` never links a stream a drainer can extend.
        run.unchanged = run.produced_bytes.is_empty()
            && run.digests.len() == Stream::BOTH.len()
            && previous.as_ref().is_some_and(|p| {
                p.produced_bytes.is_empty() && p.digests == run.digests && p.status == run.status
            });
        // A clean build or lint run, in one line, when every line it printed is
        // Cargo's status.
        let clean = lint
            .as_ref()
            .filter(|_| status == 0 && run.produced_bytes.is_empty())
            .and_then(|lint| lint.clean(&justless_shell::filters::tool_label(args)));
        let lint = lint.and_then(|lint| {
            let (findings, summary) = lint.finish(
                &justless_shell::filters::tool_label(args),
                max_bytes,
                previous.as_ref().map(|r| (r.id.as_str(), &r.summary)),
            )?;
            if lint_fallback {
                let fitted = fit_redacted(findings.clone(), max_bytes, redactor);
                if (fitted.len() as u64) >= run.raw_bytes
                    || (!fit_whole.contains(&false) && fitted.len() >= shown)
                {
                    return None;
                }
            }
            Some((findings, summary))
        });
        if let Some((_, summary)) = &lint {
            run.summary = summary.clone();
        }
        // A Git log or status view has no comparison record, and replaces the
        // preview only when it is smaller, so it takes the room the preview took.
        let grouped = grouping.and_then(|grouping| {
            let previous = previous.as_ref().map(|r| (r.id.as_str(), &r.summary));
            match grouping {
                Grouping::Search(search) => search
                    .finish(&run.family, max_bytes, previous, true)
                    .map(|(groups, summary)| (groups, Some(summary))),
                Grouping::Listing(listing) => listing
                    .finish(&run.family, max_bytes, previous, true)
                    .map(|(groups, summary)| (groups, Some(summary))),
                // Under `lossless_only`, only `git blame` reaches this arm and
                // passing `usize::MAX` forces the full lossless table with zero
                // elided lines. Otherwise allow `gitview` to apply its own
                // sub-budget compaction thresholds (e.g. verbose multi-line
                // `git log` or long `git status` with usage hints).
                Grouping::Git(view) => {
                    if lossless_only {
                        view.finish(usize::MAX).map(|view| (view, None))
                    } else {
                        let limit = if stdout_fits {
                            max_bytes
                        } else {
                            max_bytes.min(previews[0].1.len().saturating_sub(1))
                        };
                        view.finish(limit).map(|view| (view, None))
                    }
                }
            }
        });
        if let Some((_, Some(summary))) = &grouped {
            run.summary = summary.clone();
        }
        // `cargo test` totals, structured JS/TS test reports, `xcodebuild`
        // summaries, and polyglot test reports covering stderr account for every
        // line of stdout, and of stderr when they cover it, so they replace what
        // they cover.
        let poly_has_diff = polyglot_report.is_some()
            && previous.as_ref().is_some_and(|p| {
                p.summary.kind == "tests"
                    && (!run.summary.items.is_empty() || !p.summary.items.is_empty())
            });
        let poly_covers_stderr =
            poly_has_diff && polyglot_report.as_ref().is_some_and(|p| p.covers_stderr);
        let whole = run.summary.cargo.is_some()
            || run.summary.js.is_some()
            || run.summary.xcodebuild.is_some()
            || poly_covers_stderr;
        let covers_stderr = run
            .summary
            .cargo
            .as_ref()
            .is_some_and(|totals| totals.stderr)
            || run.summary.js.as_ref().is_some_and(|report| report.stderr)
            || run.summary.xcodebuild.is_some()
            || poly_covers_stderr;
        let covered = if run.summary.js.is_some() {
            let stdout_raw = usize::try_from(lengths[0]).unwrap_or(usize::MAX);
            let stderr_raw = if covers_stderr {
                usize::try_from(lengths[1]).unwrap_or(usize::MAX)
            } else {
                0
            };
            stdout_raw.saturating_add(stderr_raw)
        } else {
            previews[0].1.len()
                + if covers_stderr {
                    previews[1].1.len()
                } else {
                    0
                }
        };
        // The lockfile sections of a patch, described by their dependency changes.
        // Read redacted stdout and pass the redactor so local blobs are redacted
        // before any revision slicing, flag formatting, or truncation.
        let locks = (!lossless_only
            && !merged
            && run.produced_bytes.is_empty()
            && justless_reports::lockdiff::applies(words))
        .then(|| {
            read_redacted_text(
                &archive.readers[0],
                lengths[0],
                justless_reports::lockdiff::LIMIT,
                redactor,
                secrets[0] > 0,
            )
        })
        .flatten()
        .map(|patch| {
            let sections = justless_reports::lockdiff::sections_with_redactor(
                &patch,
                &workspace.cwd,
                redactor,
            );
            (patch, sections)
        })
        .filter(|(_, sections)| !sections.is_empty());
        // The patch with those sections described instead, when it fits and is
        // smaller than the preview. A rerun keeps its comparison with the earlier run.
        let lock_view = locks
            .as_ref()
            .filter(|_| previous.is_none())
            .map(|(patch, sections)| justless_reports::lockdiff::view(patch, sections))
            .filter(|view| (view.len() as u64) < lengths[0] && view.len() <= max_bytes);
        let mut flags_shown = false;
        let mut notice = false;
        let mut report = false;
        let plan_fits = run.summary.kind == "plan"
            && (stdout_fits
                || (selection.built_in
                    && previews[0].1.starts_with(b"[")
                    && !previews[0]
                        .1
                        .windows("[… full stream in log …]".len())
                        .any(|w| w == "[… full stream in log …]".as_bytes())
                    && !previews[0]
                        .1
                        .windows("[output clipped.".len())
                        .any(|w| w == "[output clipped.".as_bytes())));
        if lossless_only {
            let stdout_over_budget =
                previews[0].1.len() > max_bytes || lengths[0] > max_bytes as u64;
            let cur_len = previews[0].1.len();
            let better = |len: usize| stdout_over_budget && len < cur_len || len + 64 < cur_len;
            let can_data = !merged
                && selection.profile.is_none()
                && run.produced_bytes.is_empty()
                && origin.is_none_or(|o| o.outline.is_none())
                && (direct || stdout_over_budget);
            let picked = grouped
                .and_then(|(v, s)| (s.is_none() && !v.is_empty() && better(v.len())).then_some(v))
                .map(|v| (v.into_bytes(), true))
                .or_else(|| {
                    can_data
                        .then(|| {
                            json_view(
                                &archive.readers[0],
                                lengths[0],
                                redactor.filter(|_| secrets[0] > 0),
                                None,
                                json_grouping,
                            )
                            .filter(|v| better(v.len()))
                            .map(|v| (v, false))
                        })
                        .flatten()
                })
                .or_else(|| {
                    (can_data && !prints_file)
                        .then(|| {
                            read_stdout(justless_views::tableview::LIMIT as u64)
                                .and_then(|t| justless_views::tableview::format(&t, usize::MAX))
                                .filter(|v| better(v.len()))
                                .map(|v| (v.into_bytes(), false))
                        })
                        .flatten()
                })
                .or_else(|| {
                    (can_data && !prints_file)
                        .then(|| {
                            read_stdout(justless_views::csvview::LIMIT as u64)
                                .and_then(|t| justless_views::csvview::format(&t, usize::MAX))
                                .filter(|v| better(v.len()))
                                .map(|v| (v.into_bytes(), false))
                        })
                        .flatten()
                });
            if let Some((bytes, is_report)) = picked {
                previews[0].1 = bytes;
                report = is_report;
                run.replaced = Some("stdout".to_owned());
            }
        } else if let Some(prior) = &previous
            && run.unchanged
        {
            if shown > 64 {
                notice = true;
                let target = usize::from(previews[0].1.is_empty());
                for (_, bytes) in &mut previews {
                    bytes.clear();
                }
                previews[target].1 = format!("Output unchanged since {}.\n", prior.id).into_bytes();
            }
        } else if let Some(poly) = polyglot_report
            && !poly_has_diff
            && (poly.covers_stderr && !fit_whole[1]
                || !stdout_fits
                || poly.text.len() + 64 < shown
                || poly.text.len() < covered)
        {
            previews[0].1 = fit_redacted(poly.text, max_bytes, redactor).into_bytes();
            if poly.covers_stderr {
                previews[1].1.clear();
            }
            report = true;
            run.replaced = Some(if poly.covers_stderr { "both" } else { "stdout" }.to_owned());
        } else if let Some((findings, _)) = lint {
            // Findings replace both streams: the grouped report names every rule and
            // location, and each group links to its original lines in the full log.
            // Output that fits the budget and is smaller than the report stays
            // verbatim, even on a rerun.
            let lines = fit_redacted(findings, max_bytes, redactor);
            if lines.len() < shown || fit_whole.contains(&false) {
                previews[0].1 = lines.into_bytes();
                previews[1].1.clear();
                report = true;
                run.replaced = Some("both".to_owned());
            }
        } else if let Some(mut line) = clean.filter(|line| line.len() + 64 < shown) {
            // Like findings, the line covers both streams. It saves more than the
            // footer that then names the run, as for the floor. When a prior lint
            // run failed with findings, note the resolved transition if it fits.
            if let Some(prior) = &previous
                && prior.summary.kind == "lint"
                && !prior.summary.items.is_empty()
                && prior.status != 0
                && run.status == 0
            {
                let total: usize = prior
                    .summary
                    .items
                    .iter()
                    .filter_map(|item| item.digest.parse::<usize>().ok())
                    .sum();
                let resolved = format!(
                    "{line}Compared with {}: {total} finding(s) in {} rule(s) resolved (exit {} -> 0).\n",
                    prior.id,
                    prior.summary.items.len(),
                    prior.status
                );
                if resolved.len() + 64 < shown && resolved.len() <= max_bytes {
                    line = resolved;
                }
            }
            previews[0].1 = line.into_bytes();
            previews[1].1.clear();
            report = true;
            run.replaced = Some("both".to_owned());
        } else if let Some((groups, summary)) = grouped {
            // Over budget: replace whenever non-empty (and strictly smaller for Git views).
            // Under budget: account for the hook footer (including any `[reopen with
            // justless --root ...]` line) so sub-budget compaction never causes a net
            // byte increase.
            // - Git views (`summary.is_none()`): `gitview` already opts in only when
            //   sub-budget compaction is worthwhile (verbose multi-line `git log`, long
            //   `git status` with usage hints or dense dirs, dense `git branch`).
            // - Search & Listing (`summary.is_some()`): on direct hook-routed output of
            //   at least 512 bytes, replace when grouping saves >=25% net of footer.
            let raw_len = previews[0].1.len();
            let footer_overhead = if agent_footer {
                let cmd = workspace.justless();
                64 + if cmd == "justless" { 0 } else { cmd.len() + 36 }
            } else {
                64
            };
            let replace_over =
                !stdout_fits && !groups.is_empty() && (summary.is_some() || groups.len() < raw_len);
            let replace_under = stdout_fits
                && !groups.is_empty()
                && if summary.is_none() {
                    groups.len().saturating_add(footer_overhead) < raw_len
                } else {
                    direct
                        && raw_len >= 512
                        && groups.len().saturating_add(footer_overhead.max(96)) < raw_len
                        && groups.len().saturating_mul(4) <= raw_len.saturating_mul(3)
                };
            if replace_over || replace_under {
                previews[0].1 = fit_redacted(groups, max_bytes, redactor).into_bytes();
                report = true;
                run.replaced = Some("stdout".to_owned());
            }
        } else if (!merged || whole)
            && (!plan_fits || previous.is_some())
            && let Some(summary) = run.summary.render_with_budget(
                previous.as_ref().map(|r| (r.id.as_str(), &r.summary)),
                run.status,
                max_bytes,
            )
            && (covers_stderr && !fit_whole[1]
                || !stdout_fits
                || previous.is_some()
                || (run.summary.kind != "plan" && summary.len() < covered))
        {
            // A merged stdout also holds the command's stderr, which a test, diff or
            // inventory summary of stdout would drop, so that run keeps its preview,
            // unless the summary accounts for every line, as `cargo test` totals do.
            let summary = match &locks {
                Some((_, sections)) if previous.is_none() && run.summary.kind == "diff" => {
                    flags_shown = true;
                    justless_reports::lockdiff::summarize(&run.summary, sections, max_bytes / 4)
                }
                _ => summary,
            };
            previews[0].1 = fit_redacted(summary, max_bytes, redactor).into_bytes();
            if covers_stderr {
                previews[1].1.clear();
            }
            report = true;
            run.replaced = Some(if covers_stderr { "both" } else { "stdout" }.to_owned());
        } else if run.produced_bytes.is_empty()
            && is_log_stream(words, selection.profile)
            && let Some(folded) = read_pair(false)
                .and_then(|[out, err]| justless_views::logview::format(&out, &err, max_bytes))
            && (fit_whole.contains(&false) || folded.len() + 64 < shown)
        {
            previews[0].1 = folded.into_bytes();
            previews[1].1.clear();
            report = true;
            run.replaced = Some("both".to_owned());
        } else if run.produced_bytes.is_empty()
            && justless_views::buildkit::is_build_command(words)
            && let Some(view) = read_pair(true).and_then(|[out, err]| {
                justless_views::buildkit::format_for_command(
                    words,
                    &out,
                    &err,
                    Some(run.status),
                    max_bytes,
                )
            })
            && (fit_whole.contains(&false) || view.len() + 64 < shown)
        {
            previews[0].1 = view.into_bytes();
            previews[1].1.clear();
            report = true;
            run.replaced = Some("both".to_owned());
        } else if run.produced_bytes.is_empty()
            && (selection.profile.is_none()
                || selection.profile == Some(justless_shell::filters::Profile::ComposeContainers))
            && run.summary.kind.is_empty()
        {
            let no_profile = selection.profile.is_none();
            let cur_len = previews[0].1.len();
            let better = |len: usize| !stdout_fits || len + 64 < cur_len;
            let try_rep = |v: Option<String>| {
                v.filter(|s| better(s.len()))
                    .map(|s| (s.into_bytes(), true))
            };
            let cli_tag = justless_views::cli_views::kind_tag(words);
            let cloud_tag = justless_views::cloud_views::kind_tag(words);
            let is_tf_validate = matches!(
                cloud_tag,
                Some("terraform validate" | "tofu validate" | "terragrunt validate")
            );
            let allow_merged_cli = cli_tag == Some("security_audit");
            let allow_merged_cloud = is_tf_validate;
            let allow_cli = no_profile || cli_tag == Some("compose_ps");
            // JSON/tables/CSV reformatted for reading would break a program that parses them, so
            // only output that reaches the agent directly, or that is clipped anyway, is shown
            // as tables/CSV. A stream that fits takes a view only when it saves more than the footer.
            let can_data = no_profile
                && !merged
                && !selection.custom
                && origin.is_none_or(|o| o.outline.is_none())
                && (direct || !stdout_fits);
            let mut audit_summary: Option<Summary> = None;
            let picked =
                (no_profile && !merged)
                    .then(|| {
                        try_rep(
                            justless_views::deptree::is_supported(words)
                                .then(|| {
                                    read_stdout(VIEW_LIMIT).and_then(|t| {
                                        justless_views::deptree::format_words(words, &t, max_bytes)
                                    })
                                })
                                .flatten(),
                        )
                    })
                    .flatten()
                    .or_else(|| {
                        (no_profile && !merged)
                            .then(|| try_rep(extra_inventory_view(words, &read_stdout, max_bytes)))
                            .flatten()
                    })
                    .or_else(|| {
                        (allow_cli && (!merged || allow_merged_cli))
                            .then(|| {
                                let formatted = cli_tag
                                    .and_then(|_| read_stdout(VIEW_LIMIT))
                                    .and_then(|t| {
                                        justless_views::cli_views::format(words, &t, max_bytes)
                                    })
                                    .map(|mut view| {
                                        if cli_tag == Some("security_audit") {
                                            let summary = audit_summary_from_view(&view);
                                            if let Some(prior) = &previous
                                                && let Some(delta) =
                                                    summary.audit_delta(&prior.id, &prior.summary)
                                                && view.len() + delta.len() <= max_bytes
                                                && better(view.len() + delta.len())
                                            {
                                                view.push_str(&delta);
                                            }
                                            audit_summary = Some(summary);
                                        }
                                        view
                                    });
                                try_rep(formatted)
                            })
                            .flatten()
                    })
                    .or_else(|| {
                        (no_profile && (!merged || allow_merged_cloud))
                            .then(|| {
                                try_rep(cloud_tag.and_then(|_| read_stdout(VIEW_LIMIT)).and_then(
                                    |t| justless_views::cloud_views::format(words, &t, max_bytes),
                                ))
                            })
                            .flatten()
                    })
                    .or_else(|| {
                        can_data
                            .then(|| {
                                json_view(
                                    &archive.readers[0],
                                    lengths[0],
                                    redactor.filter(|_| secrets[0] > 0),
                                    Some(max_bytes),
                                    json_grouping,
                                )
                                .filter(|v| better(v.len()))
                                .map(|v| (v, false))
                            })
                            .flatten()
                    })
                    .or_else(|| {
                        (can_data && !prints_file)
                            .then(|| {
                                read_stdout(justless_views::tableview::LIMIT as u64)
                                    .and_then(|t| justless_views::tableview::format(&t, max_bytes))
                                    .filter(|v| better(v.len()))
                                    .map(|v| (v.into_bytes(), false))
                            })
                            .flatten()
                    })
                    .or_else(|| {
                        (can_data && !prints_file)
                            .then(|| {
                                read_stdout(justless_views::csvview::LIMIT as u64)
                                    .and_then(|t| justless_views::csvview::format(&t, max_bytes))
                                    .filter(|v| better(v.len()))
                                    .map(|v| (v.into_bytes(), false))
                            })
                            .flatten()
                    });
            if let Some((bytes, is_report)) = picked {
                if let Some(summary) = audit_summary {
                    run.summary = summary;
                }
                previews[0].1 = bytes;
                report = is_report;
                run.replaced = Some(if merged { "both" } else { "stdout" }.to_owned());
            }
            // Real `terraform validate` / `tofu validate` emits diagnostic boxes on
            // stderr when invalid (or warnings on stderr alongside `Success!` on stdout).
            if no_profile
                && !merged
                && is_tf_validate
                && lengths[1] > 0
                && let Some(err_text) = read_redacted_text(
                    &archive.readers[1],
                    lengths[1],
                    VIEW_LIMIT,
                    redactor,
                    secrets[1] > 0,
                )
                && let Some(err_view) =
                    justless_views::cloud_views::format(words, &err_text, max_bytes)
            {
                let err_view = rewrite_trailing_stdout_tags_to_stderr(&err_view);
                if !fit_whole[1] || err_view.len() + 64 < previews[1].1.len() {
                    previews[1].1 = err_view.into_bytes();
                    report = true;
                    run.replaced = Some("both".to_owned());
                }
            }
        }
        if let Some(view) = lock_view
            && !run.unchanged
            && view.len() < previews[0].1.len()
        {
            flags_shown = true;
            previews[0].1 = view.into_bytes();
            report = true;
            run.replaced = Some("stdout".to_owned());
        }
        // A source or checksum that changed on a locked version is always named, also
        // above a verbatim patch or a clipped preview. The flags take at most a
        // quarter of the budget, and the preview below them gives way.
        if let Some((_, sections)) = &locks
            && !flags_shown
        {
            let flags = justless_reports::lockdiff::flag_lines(sections, max_bytes / 4);
            if !flags.is_empty() {
                let flags = match redactor {
                    Some(r) => r.text(&flags).into_owned(),
                    None => flags,
                };
                let index = usize::from(previews[0].1.is_empty() && !previews[1].1.is_empty());
                let preview = &mut previews[index].1;
                preview.splice(0..0, flags.into_bytes());
                if let Some(r) = redactor
                    && let Cow::Owned(redacted) = r.bytes(preview)
                {
                    *preview = redacted;
                }
                fit_lines(preview, max_bytes);
            }
        }
        if let Some(shape_stdout) = stdout_preview
            && !run.unchanged
            && (!stdout_fits
                || (lossless_only && run.replaced.is_none() && previews[0].1.len() > max_bytes))
        {
            // The shaper cuts lines and windows out of stdout, and a cut through a
            // secret can leave a part that no longer looks like one. When stdout held
            // a secret, it reads a redacted copy, whose line numbers match the archive.
            let copy = redactor
                .filter(|_| secrets[0] > 0)
                .map(|redactor| {
                    redacted_copy(&archive.readers[0], lengths[0], &directory, redactor)
                })
                .transpose();
            let shaped = copy.and_then(|copy| {
                let path = copy.as_ref().map_or_else(
                    || directory.join("stdout"),
                    |copy| copy.path().to_path_buf(),
                );
                shape_stdout(&path, &run.id)
            });
            match shaped {
                Ok(Some(shaped))
                    if shaped.len() <= max_bytes
                        || (lossless_only && shaped.len() < previews[0].1.len()) =>
                {
                    previews[0].1 = shaped;
                    if run.replaced.is_none() {
                        run.replaced = Some("stdout".to_owned());
                    }
                }
                Ok(Some(_)) => eprintln!("justless: the shaped stdout preview exceeded its budget"),
                Ok(None) => {}
                Err(error) => eprintln!("justless: {error:#}"),
            }
        }
        let justless = workspace.justless();
        let source_outline = (!lossless_only)
            .then(|| origin.and_then(|o| o.outline.as_ref()))
            .flatten();
        if let Some(outline) = source_outline {
            previews[0].1 =
                format!("{}Exact: {justless} log {}\n", outline.text, run.id).into_bytes();
            run.replaced = Some("stdout".to_owned());
        }
        if let Some(redactor) = redactor {
            // Reports can quote an earlier record, such as a rerun's previous failures.
            for (_, preview) in &mut previews {
                if let Cow::Owned(redacted) = redactor.bytes(preview) {
                    *preview = redacted;
                }
            }
            // A shaped preview's pointers start with `justless --root ROOT`. A root
            // named like a secret is no secret of the command's output, and the
            // footer prints it as it is, so restore it where it was hidden and the
            // pointer still runs.
            if let Cow::Owned(hidden) = redactor.text(&justless) {
                let hidden = regex::bytes::Regex::new(&regex::escape(&hidden))?;
                for (_, preview) in &mut previews {
                    if let Cow::Owned(restored) =
                        hidden.replace_all(preview, regex::bytes::NoExpand(justless.as_bytes()))
                    {
                        *preview = restored;
                    }
                }
            }
        }
        run.preview_bytes = previews.iter().map(|(_, s)| s.len()).sum();
        // A `--merge` search or listing kept its streams apart, so its stderr follows
        // stdout rather than interleaving with it.
        let split = merge && !merged && previews.iter().all(|(_, bytes)| !bytes.is_empty());
        let mut footer = footer(
            &run,
            &previews,
            &archive.readers,
            Shown {
                agent: agent_footer,
                selection,
                redactor,
                notice,
                split,
                justless: &justless,
            },
        )?;
        if let Some(outline) = source_outline {
            run.raw_bytes = outline.baseline as u64;
            if outline.trim_footer && footer.ends_with('\n') {
                footer.pop();
            }
        }
        run.footer_bytes = footer.len();
        write_json(&directory.join("record.json"), &run).context("save run record")?;
        archive.keep();
        archive.finish();
        archive.publish()?;
        if let Some(prior) = previous.as_ref().filter(|_| run.unchanged) {
            archive.share(&workspace.state.join("runs").join(&prior.id), prior, &run);
        }
        if guard.is_some() {
            if !window && let Err(error) = justless_core::workspace::write_text(&baseline, &run.id)
            {
                eprintln!("justless: could not update run baseline: {error:#}");
            }
            prune_after_run(
                workspace,
                &run.id,
                run.raw_bytes,
                run.drained,
                retention.0,
                retention.1,
            );
        }
        drop(guard);
        Ok(((previews, report), footer, run))
    }
}

/// The first `length` bytes of a stream with its secrets replaced, in a temporary
/// file in the run directory. Redaction keeps every line break, so line numbers
/// match the archive.
fn redacted_copy(
    mut file: &File,
    length: u64,
    directory: &Path,
    redactor: &justless_core::redact::Redactor,
) -> Result<tempfile::NamedTempFile> {
    let mut copy = Builder::new()
        .prefix(".redacted-")
        .tempfile_in(directory)
        .context("create a redacted copy of stdout")?;
    file.seek(SeekFrom::Start(0))?;
    io::copy(
        &mut justless_core::redact::Reader::new(file.take(length), Some(redactor)),
        copy.as_file_mut(),
    )
    .context("write a redacted copy of stdout")?;
    Ok(copy)
}

/// How a run's previews were produced, for its footer.
struct Shown<'a> {
    /// Print the agent footer.
    agent: bool,
    selection: &'a justless_shell::filters::Selection,
    redactor: Option<&'a justless_core::redact::Redactor>,
    /// The unchanged notice replaced the previews.
    notice: bool,
    /// Both streams have output that a `--merge` run kept apart.
    split: bool,
    /// How a command that reopens the run starts. See [`Workspace::justless`].
    justless: &'a str,
}

/// The line printed after the preview. A command typed by a person keeps the full
/// footer. A hook-routed command or `exec` script whose output reached the agent
/// verbatim prints nothing, since the agent already has every byte; otherwise one
/// short marker names the run so the agent can recover what was left out. Shown
/// secrets are always counted, so the agent knows Justless wrote the markers and
/// which run holds the originals.
fn footer(
    run: &Run,
    previews: &[(Stream, Vec<u8>)],
    readers: &[File],
    shown: Shown,
) -> Result<String> {
    let id = &run.id;
    let secrets = run.redaction.as_ref().map_or(0, |found| found.count);
    let redacted = match secrets {
        _ if shown.notice => String::new(),
        0 => String::new(),
        1 => " · 1 secret redacted".to_owned(),
        n => format!(" · {n} secrets redacted"),
    };
    // A stream past `max_run_bytes` is never shown in full, so the marker always
    // follows, even after a hook-routed run.
    let truncation = run.truncation();
    if !shown.agent {
        return Ok(format!(
            "\n[justless {id}] exit {} · {} of {} output bytes{redacted} · {} log {id}\n{truncation}",
            run.status, run.preview_bytes, run.raw_bytes, shown.justless
        ));
    }
    // Compare the printed bytes with what the command wrote before it exited: equal
    // sizes alone can hide a replaced or regrouped stream. A background process can
    // keep adding to the archive, so only the bytes counted at exit are read. With
    // secrets, compare with the redacted archive.
    let redactor = shown.redactor.filter(|_| secrets > 0);
    let mut verbatim =
        truncation.is_empty() && (secrets > 0 || run.preview_bytes as u64 == run.raw_bytes);
    for (stream, preview) in previews {
        if !verbatim {
            break;
        }
        let index = stream.index();
        let (Some(&length), Some(mut file)) = (run.stream_bytes.get(index), readers.get(index))
        else {
            verbatim = false;
            break;
        };
        file.seek(SeekFrom::Start(0))?;
        verbatim = match redactor {
            None => {
                length == preview.len() as u64 && {
                    let mut stored = Vec::with_capacity(preview.len());
                    file.take(length).read_to_end(&mut stored)?;
                    stored == *preview
                }
            }
            Some(redactor) => redactor.matches(file.take(length), preview)?,
        };
    }
    // A search that matched nothing exits 1 with no output; that is an answer, not a failure.
    let empty_search = run.status == 1
        && run.raw_bytes == 0
        && shown.selection.profile == Some(justless_shell::filters::Profile::Search);
    let separator = separator(
        previews
            .iter()
            .rev()
            .find_map(|(_, bytes)| bytes.last().copied()),
    );
    let only_count = || {
        if redacted.is_empty() {
            String::new()
        } else {
            format!("{separator}[justless {id}{redacted}]\n")
        }
    };
    let exit = if run.status == 0 {
        String::new()
    } else {
        format!(" · exit {}", run.status)
    };
    let line = if verbatim && shown.split {
        format!("{separator}[justless {id}{redacted} · stderr after stdout{exit}]\n")
    } else if verbatim && (run.status == 0 || empty_search) {
        only_count()
    } else if verbatim || run.unchanged {
        if run.status == 0 {
            only_count()
        } else {
            format!("{separator}[justless {id}{redacted}{exit}]\n")
        }
    } else {
        format!(
            "{separator}[justless {id} · {} of {} shown{redacted}{exit}]\n",
            human_bytes(run.preview_bytes as u64),
            human_bytes(run.raw_bytes)
        )
    };
    // The marker names the run, and `log`, `search` and `context --run` look for it
    // in the workspace found from where the agent works. When that is another one,
    // as for a hook-routed command inside a nested repository, say how to reach it.
    let reopen = if line.is_empty() || shown.justless == "justless" {
        String::new()
    } else {
        format!("[reopen with {} log {id}]\n", shown.justless)
    };
    Ok(line + &reopen + &truncation)
}

/// The first `length` bytes of a stream as text, when they are at most `limit` and
/// valid UTF-8.
fn read_text(mut file: &File, length: u64, limit: u64) -> Option<String> {
    if length > limit {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}

/// Build a structured `audit` summary from a `cli_views::format_security_audit`
/// output string so `resume` shows a concise audit headline and subsequent reruns
/// can report `+` new / `-` resolved advisories. If the view truncated trailing
/// advisories (`... +N more ...`), `items` stays empty so rerun deltas never
/// falsely claim a truncated advisory was resolved.
fn audit_summary_from_view(view: &str) -> Summary {
    let mut lines = view.lines();
    let Some(header) = lines.next().map(str::trim).filter(|s| !s.is_empty()) else {
        return Summary::default();
    };
    let mut items = Vec::new();
    let mut truncated = false;
    for raw in lines {
        let line = raw.trim();
        if line.starts_with("... +") {
            truncated = true;
            continue;
        }
        if !line.starts_with('[') {
            continue;
        }
        let Some(before_bracket) = line.strip_suffix(']') else {
            continue;
        };
        let Some((body, span)) = before_bracket.rsplit_once(" [stdout:") else {
            continue;
        };
        let (first, last) = match span.split_once('-') {
            Some((a, b)) => match (a.parse::<usize>(), b.parse::<usize>()) {
                (Ok(a), Ok(b)) => (a, b),
                _ => continue,
            },
            None => match span.parse::<usize>() {
                Ok(n) => (n, n),
                Err(_) => continue,
            },
        };
        let (name, detail) = match body.split_once(": ") {
            Some((n, d)) => (n.trim(), d.trim()),
            None => (body.trim(), ""),
        };
        let mut item = justless_reports::summary::Item::new(name, detail, first);
        item.last = last;
        items.push(item);
    }
    if truncated {
        items.clear();
    }
    Summary {
        kind: "audit".to_owned(),
        items,
        outcomes: vec![header.to_owned()],
        ..Summary::default()
    }
}

/// Rewrite exact trailing `[stdout:N]` / `[stdout:A-B]` archive pointers on
/// each line of a stderr-sourced view to `[stderr:N]` / `[stderr:A-B]`, without
/// touching literal text inside diagnostic bodies.
fn rewrite_trailing_stdout_tags_to_stderr(view: &str) -> String {
    let mut out = String::with_capacity(view.len());
    for raw in view.split_inclusive('\n') {
        let (body, nl) = match raw.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (raw, ""),
        };
        if let Some(before_bracket) = body.strip_suffix(']')
            && let Some((head, span)) = before_bracket.rsplit_once("[stdout:")
            && !span.is_empty()
            && span.split('-').count() <= 2
            && span
                .split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        {
            out.push_str(head);
            out.push_str("[stderr:");
            out.push_str(span);
            out.push(']');
            out.push_str(nl);
            continue;
        }
        out.push_str(raw);
    }
    out
}

/// Whether `words` / `profile` runs a structured container, Kubernetes or
/// systemd log command eligible for `logview` template folding.
fn is_log_stream(words: &[&str], profile: Option<justless_shell::filters::Profile>) -> bool {
    if profile == Some(justless_shell::filters::Profile::Logs) {
        return true;
    }
    let Some(unwrapped) = justless_shell::wrappers::hook_effective(words) else {
        return false;
    };
    let refs: Vec<&str> = unwrapped.iter().map(String::as_str).collect();
    let tool = justless_shell::filters::unwrap_tool(&refs);
    tool.first()
        .map(|p| justless_core::view_util::program_name(p))
        == Some("journalctl")
}

const VIEW_LIMIT: u64 = 2 * 1024 * 1024;

/// Read up to `limit` non-empty UTF-8 bytes from `reader`, redacting secrets first.
fn read_redacted_text(
    reader: &File,
    length: u64,
    limit: u64,
    redactor: Option<&justless_core::redact::Redactor>,
    has_secrets: bool,
) -> Option<String> {
    if length == 0 || length > limit {
        return None;
    }
    let text = read_text(reader, length, limit)?;
    Some(match redactor.filter(|_| has_secrets) {
        Some(r) => r.text(&text).into_owned(),
        None => text,
    })
}

/// Read both archived streams as redacted UTF-8 text within `limit`.
fn read_redacted_pair(
    readers: &[File],
    lengths: &[u64],
    redactor: Option<&justless_core::redact::Redactor>,
    secrets: &[u64; 2],
    limit: u64,
    check_sum: bool,
) -> Option<[String; 2]> {
    if readers.len() < 2 || lengths.len() < 2 {
        return None;
    }
    if check_sum && (lengths[0] + lengths[1] == 0 || lengths[0] + lengths[1] > limit) {
        return None;
    }
    let mut streams = [String::new(), String::new()];
    for i in 0..2 {
        if lengths[i] > 0 {
            streams[i] =
                read_redacted_text(&readers[i], lengths[i], limit, redactor, secrets[i] > 0)?;
        }
    }
    Some(streams)
}

fn is_helm_diff_display(words: &[&str]) -> bool {
    let tool = justless_shell::filters::unwrap_tool(words);
    let Some((&program, args)) = tool.split_first() else {
        return false;
    };
    if justless_core::view_util::program_name(program) != "helm" {
        return false;
    }
    let args = justless_core::view_util::skip_global_flags(
        args,
        &[
            "-n",
            "--namespace",
            "--kube-context",
            "--kubeconfig",
            "--kube-apiserver",
            "--kube-as-user",
            "--kube-as-group",
            "--kube-ca-file",
            "--kube-token",
            "--registry-config",
            "--repository-config",
            "--repository-cache",
        ],
        &[],
    );
    let ["diff", sub, tail @ ..] = args else {
        return false;
    };
    matches!(*sub, "upgrade" | "release" | "revision" | "rollback")
        && !justless_core::view_util::has_blocked_flag(
            tail,
            &["--json", "-o", "--output", "-h", "--help", "--debug"],
            true,
        )
}

/// Format display-table DevOps inventories handled by `inventory::{events,
/// helm_diff, helm_list, images, resources}` (`kubectl`/`oc get events|svc|ing|pvc|cj`,
/// `helm list`, `helm diff upgrade|release|revision|rollback`,
/// `docker`/`podman images`), redacting before formatting.
fn extra_inventory_view(
    words: &[&str],
    read_stdout: &dyn Fn(u64) -> Option<String>,
    max_bytes: usize,
) -> Option<String> {
    let unwrapped = justless_shell::wrappers::hook_effective(words)?;
    let refs: Vec<&str> = unwrapped.iter().map(String::as_str).collect();
    if is_helm_diff_display(&refs) {
        let text = read_stdout(VIEW_LIMIT)?;
        return justless_reports::inventory::helm_diff(&text, max_bytes);
    }
    let kind = justless_reports::inventory::extra_inventory_kind(&refs)?;
    let text = read_stdout(VIEW_LIMIT)?;
    justless_reports::inventory::format_extra_inventory(kind, &text, max_bytes)
}

/// Classification of task/script runners eligible for fail-closed auto-detected
/// lint and/or test compaction in `capture`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskRunnerKind {
    LintOnly,
    TestOrLint,
}

fn is_task_watch_or_dev_suffix(rest: &str) -> bool {
    rest.split([':', '-', '_', '.']).any(|part| {
        matches!(
            part.to_ascii_lowercase().as_str(),
            "watch" | "ui" | "debug" | "inspect" | "interactive" | "dev" | "serve" | "headed"
        )
    })
}

fn is_task_lint_script(script: &str) -> bool {
    if matches!(script, "build" | "lint" | "typecheck" | "check") {
        return true;
    }
    for prefix in [
        "build:",
        "build-",
        "lint:",
        "lint-",
        "typecheck:",
        "typecheck-",
        "check:",
        "check-",
    ] {
        if let Some(rest) = script.strip_prefix(prefix) {
            return !rest.is_empty() && !is_task_watch_or_dev_suffix(rest);
        }
    }
    false
}

fn is_task_test_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "test" | "tests" | "check") {
        return true;
    }
    for prefix in ["test:", "test-", "test_"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return !rest.is_empty() && !is_task_watch_or_dev_suffix(rest);
        }
    }
    if let Some(before) = lower
        .strip_suffix(":test")
        .or_else(|| lower.strip_suffix("-test"))
        .or_else(|| lower.strip_suffix("_test"))
    {
        return !before.is_empty();
    }
    false
}

fn has_task_non_display_flag(args: &[&str]) -> bool {
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            continue;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        if matches!(
            flag,
            "-h" | "--help"
                | "-V"
                | "--version"
                | "--json"
                | "--watch"
                | "-w"
                | "--ui"
                | "--debug"
                | "--headed"
                | "--dry-run"
                | "--dry"
                | "--summarize"
                | "--graph"
                | "--output-format"
                | "--formatter"
                | "--reporter"
        ) {
            return true;
        }
        if matches!(flag, "-f" | "--format" | "-o" | "--output") {
            let val = inline.or_else(|| iter.next()).unwrap_or("");
            if matches!(
                val.to_ascii_lowercase().as_str(),
                "json" | "machine" | "machine-verbose" | "xml" | "junit" | "sarif" | "yaml"
            ) {
                return true;
            }
        }
    }
    false
}

fn task_runner_kind(words: &[&str]) -> Option<TaskRunnerKind> {
    let owned = justless_shell::wrappers::effective(words);
    let refs: Vec<&str> = match &owned {
        Some(w) => w.iter().map(String::as_str).collect(),
        None => words.to_vec(),
    };
    let tool = justless_shell::filters::unwrap_tool(&refs);
    let (&program, args) = tool.split_first()?;
    let base = justless_core::view_util::program_name(program);
    match base {
        "npm" => {
            let rest = justless_shell::filters::js_workspace_args("npm", args)?;
            match rest {
                ["run", script, tail @ ..]
                    if is_task_lint_script(script) && !has_task_non_display_flag(tail) =>
                {
                    Some(TaskRunnerKind::LintOnly)
                }
                _ => None,
            }
        }
        "pnpm" | "yarn" => {
            let rest = justless_shell::filters::js_workspace_args(base, args)?;
            match rest {
                ["run", script, tail @ ..] | [script, tail @ ..]
                    if is_task_lint_script(script) && !has_task_non_display_flag(tail) =>
                {
                    Some(TaskRunnerKind::LintOnly)
                }
                _ => None,
            }
        }
        "bun" => match args {
            ["run", script, tail @ ..] | [script, tail @ ..]
                if is_task_lint_script(script) && !has_task_non_display_flag(tail) =>
            {
                Some(TaskRunnerKind::LintOnly)
            }
            _ => None,
        },
        "next" | "ng" => match args {
            ["build" | "lint", tail @ ..] if !has_task_non_display_flag(tail) => {
                Some(TaskRunnerKind::LintOnly)
            }
            _ => None,
        },
        "vite" | "nuxt" => match args {
            ["build", tail @ ..] if !has_task_non_display_flag(tail) => {
                Some(TaskRunnerKind::LintOnly)
            }
            _ => None,
        },
        "astro" => match args {
            ["build" | "check", tail @ ..] if !has_task_non_display_flag(tail) => {
                Some(TaskRunnerKind::LintOnly)
            }
            _ => None,
        },
        "svelte-check" | "tsup" => {
            (!has_task_non_display_flag(args)).then_some(TaskRunnerKind::LintOnly)
        }
        "turbo" => {
            if has_task_non_display_flag(args) {
                return None;
            }
            let rest = match args {
                ["run", tail @ ..] => tail,
                _ => args,
            };
            let mut has_test = false;
            let mut has_lint = false;
            let mut iter = rest.iter().copied();
            while let Some(arg) = iter.next() {
                if arg == "--" {
                    break;
                }
                if matches!(
                    arg,
                    "-F" | "--filter"
                        | "--concurrency"
                        | "--cwd"
                        | "--env-mode"
                        | "--output-logs"
                        | "--log-order"
                        | "--log-prefix"
                        | "--cache"
                        | "--cache-dir"
                        | "--framework-inference"
                ) {
                    iter.next();
                    continue;
                }
                if arg.starts_with('-') {
                    continue;
                }
                if is_task_test_name(arg) {
                    has_test = true;
                } else if is_task_lint_script(arg) {
                    has_lint = true;
                }
            }
            if has_test {
                Some(TaskRunnerKind::TestOrLint)
            } else if has_lint {
                Some(TaskRunnerKind::LintOnly)
            } else {
                None
            }
        }
        "nx" => {
            if has_task_non_display_flag(args) {
                return None;
            }
            match args {
                [sub, ..] if is_task_test_name(sub) => Some(TaskRunnerKind::TestOrLint),
                [sub, ..] if is_task_lint_script(sub) => Some(TaskRunnerKind::LintOnly),
                ["run", spec, ..] => {
                    let target = spec.rsplit(':').next().unwrap_or("");
                    if is_task_test_name(target) {
                        Some(TaskRunnerKind::TestOrLint)
                    } else if is_task_lint_script(target) {
                        Some(TaskRunnerKind::LintOnly)
                    } else {
                        None
                    }
                }
                ["run-many" | "affected", tail @ ..] => {
                    let mut target: Option<&str> = None;
                    let mut iter = tail.iter().copied();
                    while let Some(arg) = iter.next() {
                        if let Some(val) = arg
                            .strip_prefix("--target=")
                            .or_else(|| arg.strip_prefix("-t="))
                            .or_else(|| arg.strip_prefix("--targets="))
                        {
                            target = Some(val);
                        } else if matches!(arg, "-t" | "--target" | "--targets") {
                            target = iter.next();
                        }
                    }
                    let t = target?;
                    if t.split(',').any(is_task_test_name) {
                        Some(TaskRunnerKind::TestOrLint)
                    } else if t.split(',').any(is_task_lint_script) {
                        Some(TaskRunnerKind::LintOnly)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        "make" | "gmake" => {
            if has_task_non_display_flag(args) {
                return None;
            }
            let mut has_test = false;
            let mut iter = args.iter().copied();
            while let Some(arg) = iter.next() {
                let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
                if matches!(
                    flag,
                    "-n" | "--just-print"
                        | "--recon"
                        | "-q"
                        | "--question"
                        | "-p"
                        | "--print-data-base"
                ) {
                    return None;
                }
                if matches!(
                    flag,
                    "-C" | "--directory"
                        | "-f"
                        | "--file"
                        | "--makefile"
                        | "-I"
                        | "--include-dir"
                        | "-o"
                        | "-W"
                        | "--eval"
                        | "-O"
                ) && !arg.contains('=')
                {
                    iter.next();
                    continue;
                }
                if !arg.starts_with('-') && !arg.contains('=') && is_task_test_name(arg) {
                    has_test = true;
                }
            }
            Some(if has_test {
                TaskRunnerKind::TestOrLint
            } else {
                TaskRunnerKind::LintOnly
            })
        }
        "just" | "task" => {
            if has_task_non_display_flag(args) {
                return None;
            }
            let mut has_test = false;
            let mut iter = args.iter().copied();
            while let Some(arg) = iter.next() {
                if arg == "--" {
                    break;
                }
                let flag = arg.split_once('=').map_or(arg, |(f, _)| f);
                if matches!(
                    flag,
                    "-n" | "-l"
                        | "--list"
                        | "--list-all"
                        | "-a"
                        | "--summary"
                        | "--dump"
                        | "--evaluate"
                        | "--show"
                        | "--choose"
                        | "--fmt"
                        | "--init"
                        | "--status"
                ) {
                    return None;
                }
                if matches!(
                    flag,
                    "-f" | "--justfile"
                        | "-d"
                        | "--working-directory"
                        | "-t"
                        | "--taskfile"
                        | "--dir"
                        | "--set"
                ) && !arg.contains('=')
                {
                    iter.next();
                    continue;
                }
                if !arg.starts_with('-') && !arg.contains('=') && is_task_test_name(arg) {
                    has_test = true;
                }
            }
            Some(if has_test {
                TaskRunnerKind::TestOrLint
            } else {
                TaskRunnerKind::LintOnly
            })
        }
        _ => None,
    }
}

fn auto_detect_polyglot_tests(
    stdout: &str,
    stderr: &str,
    status: i32,
    max_bytes: usize,
) -> Option<justless_reports::polyglot_tests::CompactReport> {
    use justless_reports::polyglot_tests::Runner as PR;
    const RUNNERS: &[PR] = &[
        PR::Pytest,
        PR::Unittest,
        PR::GoTest,
        PR::Dotnet,
        PR::Maven,
        PR::Gradle,
        PR::Swift,
        PR::Ctest,
        PR::Mix,
        PR::Deno,
        PR::DartTest,
    ];
    RUNNERS.iter().find_map(|&runner| {
        justless_reports::polyglot_tests::format(runner, stdout, stderr, Some(status), max_bytes)
    })
}

/// Stdout shown as JSON tables or compact JSON, optionally clipped at whole
/// lines to `max_bytes` (or unclipped bijective lossless when `max_bytes` is
/// `None`), when a view is smaller and decodes to the same data. See `jsonview`.
fn json_view(
    mut file: &File,
    length: u64,
    redactor: Option<&justless_core::redact::Redactor>,
    max_bytes: Option<usize>,
    group: bool,
) -> Option<Vec<u8>> {
    if length > justless_views::jsonview::LIMIT as u64 {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut bytes = Vec::new();
    let mut start = [0; 64];
    let read = file.take(length).read(&mut start).ok()?;
    if !start[..read]
        .iter()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|&byte| byte == b'[' || byte == b'{')
    {
        return None;
    }
    bytes.extend_from_slice(&start[..read]);
    file.take(length - read as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    // Parse what the agent may see, so a secret never reaches a table cell.
    if let Some(redactor) = redactor {
        bytes = redactor.bytes(&bytes).into_owned();
    }
    let text = String::from_utf8(bytes).ok()?;
    // Cargo's compiler messages keep their rendered diagnostics.
    if text.contains("\"compiler-message\"") {
        return None;
    }
    let views = justless_views::jsonview::views(&text, group);
    match max_bytes {
        // The smallest view that fits or can be cut: a compact document on one line
        // longer than the budget cannot be, and the tables then still can.
        Some(limit) => views.into_iter().find_map(|view| clip_view(view, limit)),
        // Strict lossless mode: pick the smallest unclipped bijective view.
        None => views.into_iter().next().map(String::into_bytes),
    }
}

/// A view cut at a whole line to `max_bytes`, with a marker, unless that leaves
/// too little of it.
fn clip_view(view: String, max_bytes: usize) -> Option<Vec<u8>> {
    if view.len() <= max_bytes {
        return Some(view.into_bytes());
    }
    let lines = view.split_inclusive('\n').count();
    let mut shown = String::new();
    for (index, line) in view.split_inclusive('\n').enumerate() {
        let marker = format!(
            "[{} more lines of this view in the full log]\n",
            lines - index
        );
        if shown.len() + line.len() + marker.len() > max_bytes {
            // The legend and a table header alone tell the agent nothing, and
            // neither does a view cut before rows too long for the budget, such as
            // whole Kubernetes objects: the ordinary preview shows more of them.
            if index < 3 || shown.len() < max_bytes / 2 {
                return None;
            }
            shown.push_str(&marker);
            break;
        }
        shown.push_str(line);
    }
    Some(shown.into_bytes())
}

/// Rewind a truncation index before any unclosed `[redacted:...]` marker (or
/// trailing prefix of `[redacted:`) so truncation never chops a redaction tag.
fn rewind_unclosed_marker(bytes: &[u8], end: usize) -> usize {
    const PREFIX: &[u8] = b"[redacted:";
    let slice = &bytes[..end];
    if let Some(open) = slice.iter().rposition(|&b| b == b'[') {
        let tail = &slice[open..];
        let is_marker_prefix = if tail.len() >= PREFIX.len() {
            tail.starts_with(PREFIX) && !tail.contains(&b']')
        } else {
            PREFIX.starts_with(tail)
        };
        if is_marker_prefix {
            return open;
        }
    }
    end
}

/// Advance a tail-slice start index past any `[redacted:...]` marker it landed
/// inside so tail clipping never displays a half-chopped marker.
fn skip_broken_marker(bytes: &[u8], start: usize) -> usize {
    const PREFIX: &[u8] = b"[redacted:";
    const MAX_MARKER_LEN: usize = 64;
    if start == 0 || start >= bytes.len() {
        return start;
    }
    let lookback = start.saturating_sub(MAX_MARKER_LEN);
    if let Some(rel) = bytes[lookback..start].iter().rposition(|&b| b == b'[') {
        let open = lookback + rel;
        let from_open = &bytes[open..];
        if from_open.starts_with(PREFIX)
            && let Some(close_rel) = from_open.iter().position(|&b| b == b']')
            && open + close_rel >= start
        {
            return open + close_rel + 1;
        }
    }
    start
}

/// The last non-empty carriage-return frame of a line (already trimmed of
/// trailing `\n`/`\r`), or `line` itself when it contains no bare `\r`.
#[inline]
fn final_cr_frame(line: &str) -> &str {
    if !line.contains('\r') {
        return line;
    }
    line.rsplit('\r')
        .find(|segment| !segment.trim().is_empty())
        .unwrap_or(line)
}

/// A preview cut at a line end to `max_bytes`, with a marker.
fn fit_lines(preview: &mut Vec<u8>, max_bytes: usize) {
    const MORE: &[u8] = b"[more in full log]\n";
    if preview.len() <= max_bytes {
        return;
    }
    let room = max_bytes.saturating_sub(MORE.len() + 1);
    let end = match preview[..room].iter().rposition(|&byte| byte == b'\n') {
        Some(at) => at + 1,
        // A first line longer than the budget is cut inside it, at a character.
        None => {
            let char_end = (0..=room)
                .rev()
                .find(|&at| preview[at] & 0xC0 != 0x80)
                .unwrap_or(0);
            rewind_unclosed_marker(preview, char_end)
        }
    };
    preview.truncate(end);
    if !preview.is_empty() && !preview.ends_with(b"\n") {
        preview.push(b'\n');
    }
    preview.extend_from_slice(MORE);
}

fn fit(mut report: String, max_bytes: usize) -> String {
    if report.len() > max_bytes {
        let tail = "\n[more in full log]\n";
        let cut = report.floor_char_boundary(max_bytes.saturating_sub(tail.len()));
        let cut = rewind_unclosed_marker(report.as_bytes(), cut);
        report.truncate(cut);
        report.push_str(tail);
    }
    report
}

/// Redact before truncating so `fit` can never cut mid-token and leak a secret prefix.
fn fit_redacted(
    report: String,
    max_bytes: usize,
    redactor: Option<&justless_core::redact::Redactor>,
) -> String {
    let report = match redactor {
        Some(r) => match r.text(&report) {
            Cow::Owned(redacted) => redacted,
            Cow::Borrowed(_) => report,
        },
        None => report,
    };
    fit(report, max_bytes)
}

// Hash the exact bytes during the same pass that extracts the bounded preview.
struct HashedFile<R> {
    file: R,
    digest: Sha256,
}
impl<R: Read> Read for HashedFile<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.file.read(buffer)?;
        self.digest.update(&buffer[..count]);
        Ok(count)
    }
}

/// Line consumers that see every captured line during the single scan of a stream.
struct Observers<'a> {
    parser: &'a mut Parser,
    selection: &'a justless_shell::filters::Selection,
    lint: &'a mut Option<justless_reports::lint::Lint>,
    js_fallback: &'a mut Option<justless_reports::js_tests::Scan>,
    grouping: &'a mut Option<Grouping>,
    locations: &'a mut Locations,
}

/// Groups stdout of a search by file, or of a file listing by directory, or keeps
/// the newest commits of a log or groups a status by state.
enum Grouping {
    Search(justless_reports::search::Search),
    Listing(justless_reports::listing::Listing),
    Git(justless_reports::gitview::View),
}

/// Read one stream once, through the redactor, and return its preview and whether
/// the redacted stream fit the budget whole.
#[allow(clippy::too_many_arguments)]
fn scan(
    workspace: &Workspace,
    mut file: &File,
    length: u64,
    stream: Stream,
    max_bytes: usize,
    lossless_only: bool,
    redactor: Option<&justless_core::redact::Redactor>,
    run: &mut Run,
    observers: &mut Observers,
) -> Result<(Vec<u8>, bool)> {
    let Observers {
        parser,
        selection,
        lint,
        js_fallback,
        grouping,
        locations,
    } = observers;
    const DIAGNOSTICS: &[u8] = b"\n[diagnostics]\n";
    const CLIPPED: &[u8] = b"\n[output clipped. Full log retained.]\n";
    const PROGRESS_RESERVE: usize = 48;
    let mut truncated = !lossless_only && length > max_bytes as u64;
    // Redaction can bring output under the budget, as when a private key body
    // collapses to one marker, so keep the redacted stream while it still fits.
    let mut whole = (truncated && redactor.is_some()).then(Vec::new);
    let progress_reserve = if truncated && selection.omit.is_some() {
        PROGRESS_RESERVE
    } else {
        0
    };
    let payload = max_bytes.saturating_sub(DIAGNOSTICS.len() + CLIPPED.len() + progress_reserve);
    let section_budget = payload / 2;
    // Store headroom so entries that end up omitted because they already appear
    // verbatim in `head` or `tail` never crowd out mid-stream diagnostics.
    let section_store_budget = section_budget.saturating_mul(2).saturating_add(payload / 2);
    file.seek(SeekFrom::Start(0))?;
    // Every consumer below sees redacted lines; the digest covers the raw bytes.
    let mut file = justless_core::redact::Reader::new(
        HashedFile {
            file: file.take(length),
            digest: Sha256::new(),
        },
        redactor,
    );
    let mut raw = Vec::new();
    let mut end = Vec::new();
    let mut preview = Vec::new();
    let mut section = Section::default();
    let mut failures = Failures::default();
    let tail_limit = payload / 3;
    let mut bufs = TruncatedBuffers::new(&workspace.root, stream.name(), payload / 6, tail_limit);
    let mut line_no = 0;
    let mut filter = justless_shell::filters::LineFilter::new(selection, max_bytes);
    let mut progress_omitted: usize = 0;
    let mut progress_context_until: usize = 0;

    // A stream that fits is shown whole, including lines that markers made longer.
    let line_limit = if truncated {
        SCAN_LINE_LIMIT
    } else {
        usize::MAX
    };
    while let Some(cut) = read_line(&mut file, &mut raw, line_limit, &mut end, tail_limit)? {
        line_no += 1;
        let text = String::from_utf8_lossy(&raw);
        let text = strip_ansi_cow(&text);
        filter.observe(&text, line_no);
        if let Some(lint) = lint.as_mut() {
            lint.observe(&text, line_no, stream);
        }
        if let Some(js) = js_fallback.as_mut() {
            if text.len() >= SCAN_LINE_LIMIT || text.contains('\0') {
                **js_fallback = None;
            } else {
                js.observe(text.trim_end_matches('\n'), line_no, stream);
            }
        }
        if matches!(stream, Stream::Stdout) {
            parser.observe(&text, line_no);
            match grouping.as_mut() {
                Some(Grouping::Search(search)) => search.observe(&text, line_no),
                Some(Grouping::Listing(listing)) => listing.observe(&text, line_no),
                Some(Grouping::Git(view)) => view.observe(&text, line_no),
                None => {}
            }
        } else {
            parser.observe_stderr(&text, line_no);
        }
        let structured = cargo_message(&text);
        let rendered = structured.as_ref().and_then(rendered_message);
        let shown = rendered.as_deref().unwrap_or(&text);
        let line = shown.trim_end_matches(['\n', '\r']);
        let failure = failures.observe(line, shown, line_no, |block| {
            if truncated {
                section.add(block, &workspace.root, stream.name(), section_store_budget);
            }
        });
        let patch = failures.patch;
        let found = if patch {
            Vec::new()
        } else if let Some(message) = &structured {
            json_locations(workspace, locations, message)
        } else {
            source_location(workspace, locations, &text)
                .into_iter()
                .collect()
        };
        let has_location = !found.is_empty();
        for location in found {
            locations.add(workspace, location, line_no, stream, failure);
        }

        if let Some(buffer) = whole.as_mut() {
            if !cut && buffer.len() + raw.len() <= max_bytes {
                buffer.extend_from_slice(&raw);
            } else {
                whole = None;
            }
        }
        if !truncated {
            preview.extend_from_slice(&raw);
        } else {
            let visible = final_cr_frame(line);
            let trimmed = line.trim_start();
            let visible_trimmed = visible.trim_start();
            let is_warning_text = |s: &str| {
                let diag_body = justless_shell::filters::log_dedup_key(s);
                ["warning", "WARNING", "WARN ", "WARN:", "[WARN"]
                    .iter()
                    .any(|p| diag_body.starts_with(p))
            };
            let is_warning = is_warning_text(trimmed)
                || (!std::ptr::eq(visible, line) && is_warning_text(visible_trimmed));
            if !failure && !patch && (has_location || is_warning) {
                section.add(
                    Block::new(Tier::Note, line, shown, line_no),
                    &workspace.root,
                    stream.name(),
                    section_store_budget,
                );
            }
            let is_diag = failure
                || justless_shell::filters::diagnostic(trimmed)
                || (!std::ptr::eq(visible, line)
                    && justless_shell::filters::diagnostic(visible_trimmed));
            if is_diag {
                progress_context_until = line_no.saturating_add(4);
            }
            let omit_as_progress = !cut
                && !is_diag
                && !patch
                && !has_location
                && line_no > progress_context_until
                && selection
                    .omit
                    .as_ref()
                    .is_some_and(|re| re.is_match(line.trim()));
            if omit_as_progress {
                progress_omitted += 1;
                bufs.flush_stack();
            } else if cut {
                bufs.flush_all();
                // Only the start of an enormous line was scanned. Show its real end;
                // the tail ends where the stream ends, even inside such a line.
                bufs.head.push(shown);
                let wanted = tail_limit.saturating_sub(end.len());
                let mut suffix = raw[raw.len().saturating_sub(wanted)..].to_vec();
                suffix.extend_from_slice(&end);
                // Avoid spurious U+FFFD when the byte-level cut splits a UTF-8 sequence.
                let skip = suffix
                    .iter()
                    .take(3)
                    .take_while(|&&b| (b & 0xC0) == 0x80)
                    .count();
                let suffix = String::from_utf8_lossy(&suffix[skip..]);
                let suffix = strip_ansi_cow(&suffix);
                bufs.tail.push(&suffix, true, false, None);
            } else {
                bufs.push_line(shown, line_no, failure);
            }
        }
        raw.clear();
        end.clear();
    }
    if let Some(open) = failures.block.take()
        && truncated
    {
        section.add(open, &workspace.root, stream.name(), section_store_budget);
    }
    if truncated {
        bufs.flush_all();
    }

    if let Some(buffer) = whole {
        truncated = false;
        preview = buffer;
    }
    if truncated {
        let mut covered = bufs.head_covered;
        for item in &bufs.tail.items {
            if let Some(range) = item.range {
                covered.add(range);
            }
        }
        if progress_omitted > 0 {
            let unit = if progress_omitted == 1 {
                "line"
            } else {
                "lines"
            };
            preview.extend_from_slice(
                format!("[{progress_omitted} progress {unit} omitted]\n").as_bytes(),
            );
        }
        preview.extend_from_slice(bufs.head.text.as_bytes());
        let diagnostics = section.render(section_budget, stream.name(), &covered);
        if !diagnostics.is_empty() {
            preview.extend_from_slice(DIAGNOSTICS);
            preview.extend_from_slice(diagnostics.as_bytes());
        }
        preview.extend_from_slice(CLIPPED);
        preview.extend(
            bufs.tail
                .items
                .into_iter()
                .flat_map(|item| item.text.into_bytes()),
        );
    }
    if let Some(found) = run.redaction.as_mut() {
        found.count += file.found().count;
    }
    run.digests
        .push(format!("{:x}", file.into_inner().digest.finalize()));
    // A tool's built-in progress lines only ever shorten a preview: when the
    // other lines still do not fit, the ordinary preview, which puts failures
    // before warnings (and now omits progress lines from head/tail too), is shown.
    if !lossless_only
        && let Some((filtered, whole)) = filter.finish(run.status)
        && (filtered.len() < preview.len() || truncated && filtered.len() <= max_bytes)
        && (whole || !selection.built_in)
    {
        return Ok((filtered, !truncated));
    }
    Ok((preview, !truncated))
}

/// One entry in the tail ring buffer, carrying the 1-based archive line range
/// it represents verbatim (or as a collapsed stack summary) when un-cut.
struct TailItem {
    text: String,
    range: Option<(usize, usize)>,
}

/// Sorted, merged set of 1-based inclusive archive line ranges already shown in
/// `head` or `tail`, used to suppress duplicate `[diagnostics]` entries.
#[derive(Default)]
struct LineRanges {
    ranges: Vec<(usize, usize)>,
}

impl LineRanges {
    fn add(&mut self, (start, end): (usize, usize)) {
        if start == 0 || end < start {
            return;
        }
        if let Some(last) = self.ranges.last_mut()
            && start <= last.1.saturating_add(1)
            && end >= last.0
        {
            last.0 = last.0.min(start);
            last.1 = last.1.max(end);
            return;
        }
        self.ranges.push((start, end));
    }

    fn covers(&self, start: usize, end: usize) -> bool {
        if start == 0 || end < start {
            return false;
        }
        let mut cursor = start;
        // `ranges` is almost always in ascending order (head then tail), but
        // scan cleanly so overlapping/adjacent ranges always merge logically.
        loop {
            let mut advanced = false;
            for &(a, b) in &self.ranges {
                if a <= cursor && b >= cursor {
                    if b >= end {
                        return true;
                    }
                    cursor = b.saturating_add(1);
                    advanced = true;
                }
            }
            if !advanced {
                return false;
            }
        }
    }
}

struct TailBuf {
    items: VecDeque<TailItem>,
    bytes: usize,
    limit: usize,
}

impl TailBuf {
    /// Add a line to the tail excerpt, dropping its oldest lines past `limit`. `cut`
    /// marks a line whose start was left out, and `repeats` the floor's count of
    /// repeats of the line before, which leaves the tail with that line.
    fn push(&mut self, line: &str, cut: bool, repeats: bool, range: Option<(usize, usize)>) {
        let mut excerpt = Excerpt::new(self.limit);
        excerpt.push_end(line, cut);
        if !excerpt.text.is_empty() {
            let verbatim = !cut && line.len() <= self.limit;
            let item_range = verbatim.then_some(range).flatten();
            self.bytes += excerpt.text.len();
            match self.items.back_mut() {
                Some(last) if repeats => last.text.push_str(&excerpt.text),
                _ => self.items.push_back(TailItem {
                    text: excerpt.text,
                    range: item_range,
                }),
            }
            while self.bytes > self.limit {
                self.bytes -= self.items.pop_front().unwrap().text.len();
            }
        }
    }
}

/// Head/tail excerpts and display-only stacktrace/floor compactors for a clipped stream.
struct TruncatedBuffers {
    head: Excerpt,
    head_covered: LineRanges,
    tail: TailBuf,
    stack: justless_views::stacktrace::StreamCollapser,
    stacked: Vec<justless_views::stacktrace::OutputLine>,
    floor: justless_views::floor::Floor,
    floored: Vec<justless_views::floor::Shown>,
}

impl TruncatedBuffers {
    fn new(workspace_root: &Path, stream: &str, head_limit: usize, tail_limit: usize) -> Self {
        Self {
            head: Excerpt::new(head_limit),
            head_covered: LineRanges::default(),
            tail: TailBuf {
                items: VecDeque::new(),
                bytes: 0,
                limit: tail_limit,
            },
            stack: justless_views::stacktrace::StreamCollapser::new(
                Some(workspace_root),
                Some(stream),
            ),
            stacked: Vec::new(),
            floor: justless_views::floor::Floor::default(),
            floored: Vec::new(),
        }
    }

    fn emit_stacked(&mut self) {
        for st in self.stacked.drain(..) {
            self.floor.push(&st.text, st.marked, &mut self.floored);
            let emitted = self.floored.len();
            for (idx, (line, repeats)) in self.floored.drain(..).enumerate() {
                let range = (!repeats && idx + 1 == emitted && line == st.text).then_some(st.range);
                if self.head.push(&line)
                    && let Some(r) = range
                {
                    self.head_covered.add(r);
                }
                self.tail.push(&line, false, repeats, range);
            }
        }
    }

    fn flush_stack(&mut self) {
        self.stack.flush(&mut self.stacked);
        self.emit_stacked();
    }

    fn flush_all(&mut self) {
        self.flush_stack();
        self.floor.flush(&mut self.floored);
        for (line, repeats) in self.floored.drain(..) {
            self.head.push(&line);
            self.tail.push(&line, false, repeats, None);
        }
    }

    fn push_line(&mut self, shown: &str, line_no: usize, failure: bool) {
        self.stack.push(shown, line_no, failure, &mut self.stacked);
        self.emit_stacked();
    }
}

/// Read one line. A line longer than `limit` keeps its first `limit` bytes in
/// `prefix` and its last `end_limit` bytes in `end`, and returns `Some(true)`.
fn read_line(
    file: &mut impl BufRead,
    prefix: &mut Vec<u8>,
    limit: usize,
    end: &mut Vec<u8>,
    end_limit: usize,
) -> io::Result<Option<bool>> {
    let mut read = false;
    let mut cut = false;
    loop {
        let chunk = file.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        read = true;
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let length = newline.map_or(chunk.len(), |index| index + 1);
        let kept = length.min(limit.saturating_sub(prefix.len()));
        prefix.extend_from_slice(&chunk[..kept]);
        if kept < length {
            cut = true;
            end.extend_from_slice(&chunk[kept..length]);
            if end.len() > end_limit.saturating_mul(2).max(4096) {
                end.drain(..end.len() - end_limit);
            }
        }
        file.consume(length);
        if newline.is_some() {
            break;
        }
    }
    if end.len() > end_limit {
        end.drain(..end.len() - end_limit);
    }
    Ok(read.then_some(cut))
}

/// Marks a line that was cut to fit.
const CUT: &str = "…";

/// Whole lines up to a byte limit. The first line that does not fit is cut and
/// marked, and nothing follows it, so the excerpt never skips a line.
struct Excerpt {
    text: String,
    limit: usize,
    closed: bool,
}

impl Excerpt {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            closed: false,
        }
    }

    fn push(&mut self, line: &str) -> bool {
        if self.closed {
            return false;
        }
        if self.text.len() + line.len() <= self.limit {
            self.text.push_str(line);
            return true;
        }
        self.closed = true;
        let room = self.limit.saturating_sub(self.text.len() + CUT.len() + 1);
        if room >= 16 {
            let cut = rewind_unclosed_marker(line.as_bytes(), line.floor_char_boundary(room));
            if cut > 0 {
                self.text.push_str(&line[..cut]);
                self.text.push_str(CUT);
                self.text.push('\n');
            }
        }
        false
    }

    /// Keep the end of a line, marking when its start was left out.
    fn push_end(&mut self, line: &str, cut: bool) {
        if line.len() <= self.limit && !cut {
            self.text.push_str(line);
        } else if line.len() + CUT.len() <= self.limit {
            self.text.push_str(CUT);
            self.text.push_str(line);
        } else if self.limit > CUT.len() {
            let start = line.ceil_char_boundary(line.len() - (self.limit - CUT.len()));
            let start = skip_broken_marker(line.as_bytes(), start);
            self.text.push_str(CUT);
            self.text.push_str(&line[start..]);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    /// Errors, panics, tracebacks and failed tests.
    Failure,
    /// An indented error line, which can also be a field in a debug dump.
    Indented,
    /// A located line or a warning.
    Note,
}

/// A failure line and the lines that explain it.
struct Block {
    tier: Tier,
    text: String,
    first_line: usize,
    last_line: usize,
    indent: usize,
    kind: Follow,
    lines: usize,
    trace: Vec<(usize, String)>,
    trace_overflow: usize,
    /// Optional blank line sitting between `panic:` and `goroutine N [running]:`.
    pending_blank: Option<(usize, String)>,
    /// Compiler diagnostic carrying an embedded source location (`path:line: error:`
    /// or `error[E...]` followed by `--> path:line:col`).
    compiler_located: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Follow {
    /// A Python traceback runs through its first line at the header's indentation.
    Traceback,
    /// A Rust panic message follows `panicked at path:line:col:` until a blank line,
    /// or upgrades to `RustBacktrace` when `stack backtrace:` appears.
    Panic,
    /// A Rust `stack backtrace:` section collecting numbered frames and `at` lines.
    RustBacktrace,
    /// A Go panic (`panic:` / `fatal error:`) and its goroutine stack trace.
    GoPanic {
        saw_goroutine: bool,
    },
    /// Node/V8/Deno/Bun or Java/Kotlin/Scala stack frames (+ `Caused by:` chains).
    StackFrames,
    /// Indented location and source lines under a compiler or runtime error.
    /// Upgrades to `StackFrames` as soon as an inline stack frame arrives.
    Indented,
    Nothing,
}

enum Extend {
    More,
    Last,
    Stop,
}

const FOLLOW_LINES: usize = 4;
const TRACEBACK_FRAMES: usize = 10;
/// Upper bound on stack-trace lines collected inside one diagnostic block so
/// workspace frames sitting behind dozens of runtime/library frames are always
/// captured before workspace-aware collapsing.
const MAX_TRACE_LINES: usize = 512;

impl Block {
    fn new(tier: Tier, line: &str, shown: &str, line_no: usize) -> Self {
        let visible = final_cr_frame(line);
        let trimmed = visible.trim_start();
        let body = justless_shell::filters::log_dedup_key(trimmed);
        let kind = if tier == Tier::Note {
            Follow::Nothing
        } else if body.starts_with("Traceback") {
            Follow::Traceback
        } else if body.contains(" panicked at ") && body.trim_end().ends_with(':') {
            Follow::Panic
        } else if body.starts_with("stack backtrace:") {
            Follow::RustBacktrace
        } else if body.starts_with("panic:") || body.starts_with("fatal error:") {
            Follow::GoPanic {
                saw_goroutine: false,
            }
        } else if tier == Tier::Failure {
            Follow::Indented
        } else {
            Follow::Nothing
        };
        Self {
            tier,
            text: with_newline(shown),
            first_line: line_no,
            last_line: line_no,
            indent: indentation(visible),
            kind,
            lines: 0,
            trace: Vec::new(),
            trace_overflow: 0,
            pending_blank: None,
            compiler_located: is_located_error(line)
                || (!std::ptr::eq(visible, line) && is_located_error(visible)),
        }
    }

    fn push_trace(&mut self, line_no: usize, shown: &str) {
        if self.trace.len() < MAX_TRACE_LINES {
            self.trace.push((line_no, with_newline(shown)));
        } else {
            self.trace_overflow += 1;
        }
        self.last_line = line_no;
    }

    fn extend(&mut self, line: &str, shown: &str, line_no: usize) -> Extend {
        let indent = indentation(line);
        let blank = line.trim().is_empty();
        let trimmed = line.trim_start();
        match self.kind {
            Follow::Nothing => Extend::Stop,
            Follow::Traceback if blank || indent < self.indent => Extend::Stop,
            Follow::Traceback if indent > self.indent => {
                self.push_trace(line_no, shown);
                Extend::More
            }
            Follow::Traceback => {
                // The exception line, such as `ValueError: bad input`.
                self.trace.push((line_no, with_newline(shown)));
                self.last_line = line_no;
                Extend::Last
            }
            Follow::Panic => {
                if trimmed.starts_with("stack backtrace:") {
                    self.kind = Follow::RustBacktrace;
                    self.push_trace(line_no, shown);
                    return Extend::More;
                }
                let next = !blank
                    && !trimmed.starts_with("note:")
                    && !trimmed.starts_with("---- ")
                    && !trimmed.starts_with("--- ");
                if !next || self.lines >= FOLLOW_LINES {
                    return Extend::Stop;
                }
                self.lines += 1;
                self.last_line = line_no;
                self.text.push_str(&with_newline(shown));
                Extend::More
            }
            Follow::RustBacktrace => {
                if !blank
                    && (justless_views::stacktrace::is_rust_frame_start(line, true)
                        || justless_views::stacktrace::is_rust_at_line(line))
                {
                    self.push_trace(line_no, shown);
                    return Extend::More;
                }
                Extend::Stop
            }
            Follow::GoPanic { saw_goroutine } => {
                if !saw_goroutine {
                    if blank {
                        if self.pending_blank.is_none() {
                            self.pending_blank = Some((line_no, with_newline(shown)));
                            return Extend::More;
                        }
                        self.pending_blank = None;
                        return Extend::Stop;
                    }
                    if trimmed.starts_with("goroutine ") {
                        if let Some(b) = self.pending_blank.take() {
                            self.trace.push(b);
                        }
                        self.kind = Follow::GoPanic {
                            saw_goroutine: true,
                        };
                        self.push_trace(line_no, shown);
                        return Extend::More;
                    }
                    if self.pending_blank.is_some() {
                        self.pending_blank = None;
                        return Extend::Stop;
                    }
                    if trimmed.starts_with("[signal ") || self.lines < FOLLOW_LINES {
                        self.lines += 1;
                        self.push_trace(line_no, shown);
                        return Extend::More;
                    }
                    return Extend::Stop;
                }
                if blank {
                    return Extend::Stop;
                }
                if justless_views::stacktrace::is_go_location_line(line)
                    || justless_views::stacktrace::is_go_func_line(line)
                    || trimmed.starts_with("...")
                {
                    self.push_trace(line_no, shown);
                    return Extend::More;
                }
                Extend::Stop
            }
            Follow::StackFrames => {
                if !blank
                    && (justless_views::stacktrace::is_inline_frame(line)
                        || trimmed.starts_with("Caused by:")
                        || trimmed.starts_with("Suppressed:")
                        || trimmed.starts_with("[cause]:")
                        || trimmed.starts_with("--->")
                        || is_trace_bridge_line(trimmed))
                {
                    self.push_trace(line_no, shown);
                    return Extend::More;
                }
                Extend::Stop
            }
            Follow::Indented => {
                if !blank && justless_views::stacktrace::is_inline_frame(line) {
                    self.kind = Follow::StackFrames;
                    self.compiler_located = false;
                    self.push_trace(line_no, shown);
                    return Extend::More;
                }
                if !blank && is_trace_bridge_line(trimmed) {
                    self.compiler_located = false;
                    self.push_trace(line_no, shown);
                    return Extend::More;
                }
                let next = !blank && (indent > self.indent || RUST_GUTTER.is_match(line));
                if !next || self.lines >= FOLLOW_LINES {
                    return Extend::Stop;
                }
                if self.lines == 0
                    && trimmed.starts_with("--> ")
                    && self.text.trim_start().starts_with("error[")
                {
                    self.compiler_located = true;
                }
                self.lines += 1;
                self.last_line = line_no;
                self.text.push_str(&with_newline(shown));
                Extend::More
            }
        }
    }

    fn finish(&mut self, workspace_root: &Path, stream: &str) {
        self.pending_blank = None;
        if self.trace.is_empty() {
            return;
        }
        if let Some(collapsed) = justless_views::stacktrace::collapse_numbered(
            &self.trace,
            Some(workspace_root),
            Some(stream),
        ) {
            self.text.push_str(&collapsed);
            self.trace.clear();
        } else if self.kind == Follow::Traceback && self.trace.len() > TRACEBACK_FRAMES * 3 {
            let keep = TRACEBACK_FRAMES + 1;
            let skip = self.trace.len() - keep;
            self.text.push_str(&format!(
                "{}{CUT} {skip} earlier frame line(s)\n",
                " ".repeat(self.indent + 2)
            ));
            for (_, line) in self.trace.drain(skip..) {
                self.text.push_str(&line);
            }
            self.trace.clear();
        } else {
            for (_, line) in self.trace.drain(..) {
                self.text.push_str(&line);
            }
        }
        if self.trace_overflow > 0 {
            self.text.push_str(&format!(
                "{}{CUT} {} additional frame line(s) in {stream}:{}-{}\n",
                " ".repeat(self.indent + 2),
                self.trace_overflow,
                self.first_line,
                self.last_line,
            ));
            self.trace_overflow = 0;
        }
    }
}

/// Follows the failure blocks of a stream line by line, as the `[diagnostics]`
/// section reads them, and whether a line is inside a patch hunk.
#[derive(Default)]
struct Failures {
    block: Option<Block>,
    patch: bool,
}

impl Failures {
    /// Whether `line`, without its line break, starts or continues a failure block. A
    /// block that ends goes to `done`.
    fn observe(
        &mut self,
        line: &str,
        shown: &str,
        line_no: usize,
        mut done: impl FnMut(Block),
    ) -> bool {
        // Lines inside a patch hunk are file content, not diagnostics.
        self.patch = justless_views::floor::in_hunk(self.patch, line);
        // A failure keeps the lines that explain it: a traceback through its
        // exception line, a panic's message/backtrace, a stack trace, or a
        // compiler error's location.
        let mut failure = false;
        if let Some(open) = self.block.as_mut() {
            match open.extend(line, shown, line_no) {
                Extend::More => failure = true,
                Extend::Last => {
                    failure = true;
                    done(self.block.take().unwrap());
                }
                Extend::Stop => done(self.block.take().unwrap()),
            }
        }
        if !failure
            && !self.patch
            && let Some(tier) = failure_tier(line)
        {
            failure = true;
            if let Some(earlier) = self.block.replace(Block::new(tier, line, shown, line_no)) {
                done(earlier);
            }
        }
        failure
    }
}

/// Whether each line of `text` belongs to a failure block, as a clipped preview's
/// scan reads it, so the floor leaves it whole.
pub fn failure_lines(text: &str) -> Vec<bool> {
    let mut failures = Failures::default();
    text.split_inclusive('\n')
        .enumerate()
        .map(|(idx, raw)| {
            let shown = strip_ansi_cow(raw);
            let line = shown.trim_end_matches(['\n', '\r']);
            failures.observe(line, &shown, idx + 1, drop)
        })
        .collect()
}

fn with_newline(text: &str) -> String {
    let mut text = text.to_owned();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn indentation(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Normalize a block's text for `[diagnostics]` deduplication: strip leading
/// timestamps via `filters::log_dedup_key` and strip archive line ranges on
/// collapsed stack-trace summary lines.
fn block_dedup_key(text: &str) -> (String, bool) {
    let mut out = String::with_capacity(text.len());
    let mut stripped = false;
    for raw in text.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        let body =
            if let Some(norm) = justless_views::stacktrace::normalize_summary_for_dedup(trimmed) {
                stripped = true;
                Cow::Owned(norm)
            } else {
                let key = justless_shell::filters::log_dedup_key(trimmed);
                if key.len() != trimmed.len() {
                    stripped = true;
                }
                Cow::Borrowed(key)
            };
        out.push_str(indent);
        out.push_str(&body);
        if raw.ends_with('\n') {
            out.push('\n');
        }
    }
    (out, stripped)
}

/// Maximum individual occurrence ranges tracked on a deduplicated entry to
/// decide whether all occurrences were already shown in `head` / `tail`.
const MAX_TRACKED_OCCURRENCES: usize = 32;

struct Entry {
    tier: Tier,
    text: String,
    first_line: usize,
    last_line: usize,
    count: usize,
    timestamp_dedup: bool,
    compiler_located: bool,
    occurrences: Vec<(usize, usize)>,
    occurrences_overflow: bool,
}

impl Entry {
    fn is_covered_by(&self, covered: &LineRanges) -> bool {
        !self.occurrences_overflow
            && !self.occurrences.is_empty()
            && self
                .occurrences
                .iter()
                .all(|&(start, end)| covered.covers(start, end))
    }
}

/// The [diagnostics] section of a clipped stream: failures first, then indented
/// error lines, then located lines and warnings. Repeated entries (including
/// ones differing only by leading timestamps) are counted rather than repeated,
/// linked to their 1-based archive line range, and omitted when already printed
/// verbatim in `head` or `tail`.
#[derive(Default)]
struct Section {
    entries: [Vec<Entry>; 3],
    bytes: [usize; 3],
    index: HashMap<String, (usize, usize)>,
}

impl Section {
    fn add(&mut self, mut block: Block, workspace_root: &Path, stream: &str, budget: usize) {
        block.finish(workspace_root, stream);
        let tier = block.tier as usize;
        let (key, stripped) = block_dedup_key(&block.text);
        if let Some(&(tier, position)) = self.index.get(&key) {
            let entry = &mut self.entries[tier][position];
            entry.count += 1;
            if stripped || block.text != entry.text {
                entry.timestamp_dedup = true;
            }
            if entry.occurrences.len() < MAX_TRACKED_OCCURRENCES {
                entry.occurrences.push((block.first_line, block.last_line));
            } else {
                entry.occurrences_overflow = true;
            }
            return;
        }
        // An entry past the budget could not be shown, so it is not kept either.
        if self.bytes[tier] >= budget {
            return;
        }
        self.bytes[tier] += block.text.len();
        self.index.insert(key, (tier, self.entries[tier].len()));
        self.entries[tier].push(Entry {
            tier: block.tier,
            text: block.text,
            first_line: block.first_line,
            last_line: block.last_line,
            count: 1,
            timestamp_dedup: stripped,
            compiler_located: block.compiler_located,
            occurrences: vec![(block.first_line, block.last_line)],
            occurrences_overflow: false,
        });
    }

    fn render(&self, budget: usize, stream: &str, covered: &LineRanges) -> String {
        let mut out = Excerpt::new(budget);
        for entry in self.entries.iter().flatten() {
            if entry.is_covered_by(covered) {
                continue;
            }
            let lines: Vec<&str> = entry.text.split_inclusive('\n').collect();
            let Some((&first, rest)) = lines.split_first() else {
                continue;
            };
            let first_trimmed = first.trim_end_matches(['\n', '\r']);
            let tag = StreamRangeTag(stream, entry.first_line, entry.last_line);
            let mut rendered: Vec<Cow<'_, str>> = Vec::with_capacity(lines.len());
            if entry.count > 1 {
                if entry.timestamp_dedup || entry.tier != Tier::Indented {
                    rendered.push(Cow::Owned(format!(
                        "{first_trimmed}  [×{}, first {stream}:{}]\n",
                        entry.count, entry.first_line
                    )));
                } else {
                    rendered.push(Cow::Owned(format!("{first_trimmed}  [×{}]\n", entry.count)));
                }
                rendered.extend(rest.iter().copied().map(Cow::Borrowed));
            } else if entry.compiler_located {
                rendered.push(Cow::Borrowed(first));
                if rest.len() >= 2 {
                    let (mid, last) = rest.split_at(rest.len() - 1);
                    rendered.extend(mid.iter().copied().map(Cow::Borrowed));
                    let last_trimmed = last[0].trim_end_matches(['\n', '\r']);
                    rendered.push(Cow::Owned(format!("{last_trimmed}  {tag}\n")));
                } else {
                    rendered.extend(rest.iter().copied().map(Cow::Borrowed));
                }
            } else {
                rendered.push(Cow::Owned(format!("{first_trimmed}  {tag}\n")));
                rendered.extend(rest.iter().copied().map(Cow::Borrowed));
            }
            for line in &rendered {
                if !out.push(line) {
                    return out.text;
                }
            }
        }
        out.text
    }
}

/// Fast-prefiltered check for `LOCATED_ERROR`.
#[inline]
fn is_located_error(line: &str) -> bool {
    line.contains("error") && line.contains(':') && LOCATED_ERROR.is_match(line)
}

/// Fast-prefiltered check for `EXCEPTION`.
#[inline]
fn is_exception(body: &str) -> bool {
    (body.contains("Error:") || body.contains("Exception:")) && EXCEPTION.is_match(body)
}

/// Classify a line that can explain why a command failed, checking the final
/// carriage-return frame too when progress overwrites precede a failure.
fn failure_tier(line: &str) -> Option<Tier> {
    failure_tier_segment(line).or_else(|| {
        line.contains('\r')
            .then(|| failure_tier_segment(final_cr_frame(line)))
            .flatten()
    })
}

/// Bridge/sub-header lines sitting between a crash/sanitizer headline and its
/// stack frames (Swift `Thread N Crashed:` / `Backtrace:`, ASan/TSan `READ/WRITE
/// of size ...`, `freed by thread ...`, `previously allocated by thread ...`,
/// `SUMMARY: ...Sanitizer:`, and PHP `Stack trace:`).
fn is_trace_bridge_line(trimmed: &str) -> bool {
    (trimmed.starts_with("Thread ") && trimmed.ends_with("Crashed:"))
        || trimmed == "Backtrace:"
        || trimmed == "Stack trace:"
        || trimmed.starts_with("READ of size ")
        || trimmed.starts_with("WRITE of size ")
        || trimmed.starts_with("Read of size ")
        || trimmed.starts_with("Write of size ")
        || trimmed.starts_with("Previous read of size ")
        || trimmed.starts_with("Previous write of size ")
        || trimmed.starts_with("freed by thread ")
        || trimmed.starts_with("previously allocated by thread ")
        || trimmed.starts_with("Location is ")
        || (trimmed.starts_with("0x") && trimmed.contains(" is located "))
        || (trimmed.starts_with("SUMMARY: ") && trimmed.contains("Sanitizer:"))
}

fn failure_tier_segment(line: &str) -> Option<Tier> {
    let trimmed = line.trim_start();
    let body = justless_shell::filters::log_dedup_key(trimmed);
    // These prefixes mean a failure wherever they appear, including in indented
    // build script output.
    if [
        "Traceback",
        "FAILED",
        "FAIL [",
        "TIMEOUT [",
        "--- FAIL:",
        "FAIL\t",
        "thread '",
        "assertion ",
        "left:",
        "right:",
        "panic:",
        "fatal error:",
        "Fatal error:",
        "Exception in thread ",
        "Caused by:",
        "WARNING: ThreadSanitizer:",
        "Program received signal ",
    ]
    .iter()
    .any(|prefix| body.starts_with(prefix))
        || body.trim_end().ends_with("... FAILED")
        || body.contains(": Fatal error:")
        || (body.starts_with("==") && (body.contains("==ERROR:") || body.contains("==WARNING:")))
        || (body.starts_with("SUMMARY: ") && body.contains("Sanitizer:"))
        || is_located_error(line)
    {
        return Some(Tier::Failure);
    }
    let error = [
        "error:",
        "error[",
        "ERROR",
        "[ERROR]",
        "FATAL",
        "[FATAL]",
        "fatal:",
        "failures:",
        "test result: FAILED",
    ]
    .iter()
    .any(|prefix| body.starts_with(prefix));
    if trimmed.len() == line.len() {
        (error || is_exception(body)).then_some(Tier::Failure)
    } else {
        // Indented `error:` lines are also struct fields and diff context.
        error.then_some(Tier::Indented)
    }
}

fn read_prefix(file: &mut impl BufRead, prefix: &mut Vec<u8>, limit: usize) -> io::Result<bool> {
    let mut read = false;
    loop {
        let chunk = file.fill_buf()?;
        if chunk.is_empty() {
            return Ok(read);
        }
        read = true;
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let length = newline.map_or(chunk.len(), |index| index + 1);
        let kept = length.min(limit.saturating_sub(prefix.len()));
        prefix.extend_from_slice(&chunk[..kept]);
        file.consume(length);
        if newline.is_some() {
            return Ok(true);
        }
    }
}

/// Zero-allocation parser equivalent to
/// `^\s*(?:(?:-->|:::|at)\s+)?([^\r\n]+?):([0-9]+)(?::[0-9]+)?`.
fn parse_source_line(candidate: &str) -> Option<(&str, usize)> {
    fn find_in(s: &str) -> Option<(&str, usize)> {
        let bytes = s.as_bytes();
        let mut i = 1;
        while i + 1 < bytes.len() {
            if bytes[i] == b':' && bytes[i + 1].is_ascii_digit() {
                let start = i + 1;
                let mut end = start + 1;
                while end < bytes.len() && bytes[end].is_ascii_digit() {
                    end += 1;
                }
                let line_no = s[start..end].parse().ok()?;
                return Some((s[..i].trim(), line_no));
            }
            i += 1;
        }
        None
    }
    fn parse_one(segment: &str) -> Option<(&str, usize)> {
        let trimmed = segment.trim_start();
        let after_prefix = trimmed
            .strip_prefix("-->")
            .or_else(|| trimmed.strip_prefix(":::"))
            .or_else(|| trimmed.strip_prefix("at"))
            .and_then(|tail| {
                let next = tail.trim_start();
                (next.len() < tail.len()).then_some(next)
            });
        after_prefix.and_then(find_in).or_else(|| find_in(trimmed))
    }
    let line = candidate.split('\n').next().unwrap_or("");
    let line = line.trim_end_matches('\r');
    if line.contains('\r') {
        let visible = final_cr_frame(line);
        return parse_one(visible).or_else(|| parse_one(line.split('\r').next().unwrap_or("")));
    }
    parse_one(line)
}

fn source_location(
    workspace: &Workspace,
    locations: &mut Locations,
    text: &str,
) -> Option<Location> {
    let trimmed_nl = text.trim_end_matches(['\n', '\r']);
    let visible = final_cr_frame(trimmed_nl);
    if visible.contains("File \"")
        && let Some(captures) = PYTHON_SOURCE.captures(visible)
    {
        let start = captures[2].parse().ok()?;
        return locate(workspace, locations, &captures[1], start, start);
    }
    if visible.contains("):")
        && let Some(captures) = TYPESCRIPT_SOURCE.captures(visible)
    {
        let start = captures[2].parse().ok()?;
        return locate(workspace, locations, &captures[1], start, start);
    }
    if !text.contains(':') {
        return None;
    }
    let candidate = if visible.contains("panicked at ") {
        visible.split_once("panicked at ")?.1
    } else if visible.trim_start().starts_with("at ")
        && let Some((_, path)) = visible.rsplit_once(" (")
    {
        path
    } else {
        text
    };
    let (name, start) = parse_source_line(candidate)?;
    // A marker such as `[redacted:secret:1d0d]` looks like `name:line`.
    if name.contains("[redacted:") {
        return None;
    }
    let uri_stripped = match name.strip_prefix("file://") {
        Some(rest)
            if rest.len() >= 3
                && rest.starts_with('/')
                && rest.as_bytes()[1].is_ascii_alphabetic()
                && rest.as_bytes()[2] == b':' =>
        {
            &rest[1..]
        }
        Some(rest) => rest,
        None => name,
    };
    locate(workspace, locations, uri_stripped, start, start)
}

fn locate(
    workspace: &Workspace,
    locations: &mut Locations,
    name: &str,
    start: usize,
    end: usize,
) -> Option<Location> {
    if start == 0 || end < start {
        return None;
    }
    let file = locations.resolve(workspace, name)?;
    Some(Location { file, start, end })
}

/// The most source locations of each kind that a run record keeps.
const KEPT_LOCATIONS: usize = 100;
/// The most log lines of one kind a run record keeps for one source location.
/// Progress output and the real error often name the same line, so a failure is
/// kept even when other lines already named its location.
const LINES_PER_LOCATION: usize = 4;

/// Source locations named in the output, for `context --run`, packs and handoffs.
/// Each location keeps a few log lines, those in failures first, so the record
/// stays far smaller than output that names a location on every line.
#[derive(Default)]
struct Locations {
    names: HashMap<String, Option<String>>,
    /// Log lines kept for each location, by whether they were failures.
    seen: BTreeMap<(Location, bool), usize>,
    failures: Vec<Diagnostic>,
    others: Vec<Diagnostic>,
    source_digests: BTreeMap<String, String>,
}

impl Locations {
    /// The workspace file a printed path names, resolved once per distinct path.
    fn resolve(&mut self, workspace: &Workspace, name: &str) -> Option<String> {
        if let Some(file) = self.names.get(name) {
            return file.clone();
        }
        let path = Path::new(name);
        let candidates = [workspace.cwd.join(path), workspace.root.join(path)];
        let file = candidates.iter().find_map(|path| {
            let canonical = path.canonicalize().ok()?;
            workspace.relative_file(&canonical)
        });
        if self.names.len() < 8192 {
            self.names.insert(name.to_owned(), file.clone());
        }
        file
    }

    fn add(
        &mut self,
        workspace: &Workspace,
        location: Location,
        log_line: usize,
        stream: Stream,
        failure: bool,
    ) {
        let kept = if failure {
            self.failures.len()
        } else {
            self.others.len()
        };
        let lines = self
            .seen
            .get(&(location.clone(), failure))
            .copied()
            .unwrap_or(0);
        if kept >= KEPT_LOCATIONS || lines >= LINES_PER_LOCATION {
            return;
        }
        // A script `exec` saved under the state directory never changes, and the
        // index leaves that directory out, so a digest would always look stale.
        if !self.source_digests.contains_key(&location.file)
            && !Path::new(&location.file).starts_with(".justless")
            && let Ok(source) = workspace
                .source_path(&location.file)
                .and_then(|p| fs::read(p).context("read diagnostic source"))
        {
            self.source_digests
                .insert(location.file.clone(), source_digest(&source));
        }
        self.seen.insert((location.clone(), failure), lines + 1);
        let diagnostic = Diagnostic {
            location,
            log_line,
            stream,
        };
        if failure {
            self.failures.push(diagnostic);
        } else {
            self.others.push(diagnostic);
        }
    }

    fn finish(self, run: &mut Run) {
        run.diagnostics = self.failures;
        run.diagnostics.extend(self.others);
        run.source_digests = self.source_digests;
    }
}

fn cargo_message(text: &str) -> Option<serde_json::Value> {
    if !text.starts_with('{') || !text.contains("\"compiler-message\"") {
        return None;
    }
    let mut record: serde_json::Value = serde_json::from_str(text).ok()?;
    (record.get("reason")?.as_str()? == "compiler-message").then(|| record["message"].take())
}

fn rendered_message(message: &serde_json::Value) -> Option<String> {
    if let Some(rendered) = message.get("rendered").and_then(serde_json::Value::as_str) {
        return Some(ANSI.replace_all(rendered, "").into_owned());
    }
    Some(format!(
        "{}: {}\n",
        message.get("level")?.as_str()?,
        message.get("message")?.as_str()?
    ))
}

fn json_locations(
    workspace: &Workspace,
    locations: &mut Locations,
    message: &serde_json::Value,
) -> Vec<Location> {
    let Some(spans) = message.get("spans").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    spans
        .iter()
        .filter_map(|span| {
            if !span.get("is_primary")?.as_bool()? {
                return None;
            }
            let file = span.get("file_name")?.as_str()?;
            let start = usize::try_from(span.get("line_start")?.as_u64()?).ok()?;
            let end = usize::try_from(span.get("line_end")?.as_u64()?).ok()?;
            locate(workspace, locations, file, start, end)
        })
        .collect()
}

pub fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(1)
    }
}

pub fn load(workspace: &Workspace, id: &str) -> Result<(PathBuf, Run)> {
    let suffix = id.strip_prefix("run-").unwrap_or("");
    ensure!(
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        "invalid run ID"
    );
    let directory = workspace.state.join("runs").join(id);
    ensure!(
        directory.canonicalize().ok().as_ref() == Some(&directory),
        "unknown run ID: {id}"
    );
    let run = read_record(&directory, id)?;
    ensure!(run.id == id, "run record does not match its directory");
    Ok((directory, run))
}

/// The largest run record Justless reads. Records it writes are a few kilobytes,
/// and tens of megabytes for a build with thousands of errors.
const MAX_RECORD_BYTES: u64 = 128 << 20;

/// Decode a run record in one read. A run directory with streams but no record
/// belongs to a run that Justless could not finish, and stays replayable.
fn read_record(directory: &Path, id: &str) -> Result<Run> {
    match justless_core::text::read_regular_capped(&directory.join("record.json"), MAX_RECORD_BYTES)
    {
        Ok(bytes) => serde_json::from_slice(&bytes).context("decode run record"),
        // A record too large to read leaves the run's streams replayable, as when
        // it is missing.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            let started = fs::metadata(directory.join("stdout"))
                .and_then(|meta| meta.modified())
                .with_context(|| format!("open recorded run {id}"))?;
            let mut run = Run::unfinished(id.to_owned(), "unknown", "", false);
            run.completed_ms = started
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |time| time.as_millis() as u64);
            Ok(run)
        }
        Err(error) => Err(error).with_context(|| format!("open recorded run {id}")),
    }
}

/// Replays a run's streams, or a range of their lines, with any notes on stderr.
/// Returns the bytes printed, notes included, which is what the agent receives.
pub fn log(directory: &Path, streams: &[Stream], from: usize, to: usize) -> Result<u64> {
    ensure!(
        from > 0 && from <= to,
        "expected a positive, ordered line range"
    );
    #[derive(Default, Deserialize)]
    struct Lengths {
        #[serde(default)]
        stream_bytes: Vec<u64>,
        #[serde(default)]
        produced_bytes: Vec<u64>,
    }
    let Lengths {
        stream_bytes: recorded,
        produced_bytes: produced,
    } = justless_core::text::read_regular_capped(&directory.join("record.json"), MAX_RECORD_BYTES)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Lengths>(&bytes).ok())
        .unwrap_or_default();
    let mut printed = 0;
    for &stream in streams {
        let path = directory.join(stream.name());
        let (last, bytes) = replay_file(&path, stream, from, to)?;
        printed += bytes;
        let mut notes = String::new();
        if let (Some(&kept), Some(&total)) =
            (recorded.get(stream.index()), produced.get(stream.index()))
            && total > kept
        {
            notes.push_str(&format!(
                "[justless: {} archive truncated at {} of {}; the rest was not stored]\n",
                stream.name(),
                human_bytes(kept),
                human_bytes(total)
            ));
        }
        // A background process can keep writing after the command exits. Those
        // bytes stay in the archive, but no preview or record described them.
        if from == 1
            && to == usize::MAX
            && let Some(&expected) = recorded.get(stream.index())
            && let Ok(meta) = fs::metadata(&path)
            && meta.len() > expected
        {
            notes.push_str(&format!(
                "[justless: the last {} byte(s) of {} were written after the command exited]\n",
                meta.len() - expected,
                stream.name()
            ));
        }
        if !notes.is_empty() {
            let separator = separator(last);
            eprint!("{separator}{notes}");
            printed += (separator.len() + notes.len()) as u64;
        }
    }
    Ok(printed)
}

/// Replay a stream file, or a range of its lines, and flush it. Returns the last
/// byte printed and how many bytes were printed.
fn replay_file(path: &Path, stream: Stream, from: usize, to: usize) -> Result<(Option<u8>, u64)> {
    let redactor = path.parent().and_then(justless_core::redact::for_archive);
    let mut file =
        justless_core::redact::Reader::new(justless_core::text::open_regular(path)?, redactor);
    if from == 1 && to == usize::MAX {
        return Ok(copy_out(&mut file, stream)?);
    }
    match stream {
        Stream::Stdout => Ok(replay_lines(&mut file, io::stdout().lock(), from, to)?),
        Stream::Stderr => Ok(replay_lines(&mut file, io::stderr().lock(), from, to)?),
    }
}

/// Stream 1-based inclusive line range `from..=to` in O(1) memory without
/// buffering huge single lines into a `Vec<u8>`.
fn replay_lines(
    reader: &mut impl BufRead,
    mut output: impl Write,
    from: usize,
    to: usize,
) -> io::Result<(Option<u8>, u64)> {
    let mut line_no = 1usize;
    let mut last = None;
    let mut printed = 0u64;
    loop {
        let chunk = loop {
            match reader.fill_buf() {
                Ok(buf) => break buf,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        };
        if chunk.is_empty() {
            break;
        }
        let mut consumed = 0usize;
        let mut done = false;
        while consumed < chunk.len() {
            let rest = &chunk[consumed..];
            let nl = rest.iter().position(|&b| b == b'\n');
            let len = nl.map_or(rest.len(), |i| i + 1);
            if line_no >= from {
                let slice = &rest[..len];
                output.write_all(slice)?;
                printed += slice.len() as u64;
                last = slice.last().copied().or(last);
            }
            consumed += len;
            if nl.is_some() {
                if line_no >= to {
                    done = true;
                    break;
                }
                line_no += 1;
            }
        }
        reader.consume(consumed);
        if done {
            break;
        }
    }
    output.flush()?;
    Ok((last, printed))
}

/// Copy a stream to Justless's own stdout or stderr and flush it, so a note that
/// follows on stderr comes after it even when both go to one file. Returns the
/// last byte copied and how many bytes were copied.
fn copy_out(reader: &mut impl Read, stream: Stream) -> io::Result<(Option<u8>, u64)> {
    fn copy(reader: &mut impl Read, mut output: impl Write) -> io::Result<(Option<u8>, u64)> {
        let mut buffer = vec![0; 64 * 1024];
        let mut last = None;
        let mut copied = 0;
        loop {
            let read = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            output.write_all(&buffer[..read])?;
            copied += read as u64;
            last = Some(buffer[read - 1]);
        }
        output.flush()?;
        Ok((last, copied))
    }
    match stream {
        Stream::Stdout => copy(reader, io::stdout().lock()),
        Stream::Stderr => copy(reader, io::stderr().lock()),
    }
}

/// What starts a note on stderr after output that ended with `last`, so a line the
/// archive cut short does not run into the note.
fn separator(last: Option<u8>) -> &'static str {
    match last {
        Some(byte) if byte != b'\n' => "\n",
        _ => "",
    }
}

/// A writer that counts the bytes written through it.
pub struct Counted<W> {
    inner: W,
    pub written: u64,
}

impl<W: Write> Counted<W> {
    pub fn new(inner: W) -> Self {
        Self { inner, written: 0 }
    }
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Lists the lines of a run that contain `needle`, up to `limit`, and ends with a
/// count of the matches it left out. `failed` is whether the run failed.
pub fn search(
    directory: &Path,
    streams: &[Stream],
    needle: &str,
    limit: usize,
    failed: bool,
) -> Result<u64> {
    let found = Found::scan(directory, streams, needle, failed, limit)?;
    let chosen = found.choose(limit);
    let mut tally = found.tally();
    let mut out = Counted::new(io::stdout().lock());
    for &(stream, line, text) in &chosen {
        writeln!(out, "{}:{line}: {text}", stream.name())?;
        tally.show(stream);
    }
    if tally.shown() < tally.total() {
        // MCP takes no `limit` above its cap, so past it the hint narrows the
        // search instead.
        let total = tally.total();
        let hint = if total <= justless_core::text::MCP_MAX_LIMIT {
            format!("--limit {total} shows all")
        } else if Stream::BOTH.iter().all(|&stream| tally.of(stream).1 > 0) {
            "narrow TEXT or pick one --stream".to_owned()
        } else {
            "narrow TEXT".to_owned()
        };
        writeln!(
            out,
            "[{} of {total} matches shown ({tally}); {hint}]",
            tally.shown()
        )?;
    }
    Ok(out.written)
}

/// A word that marks a matching line as a failure wherever it appears, such as
/// `FAILED`, `TimeoutError`, `panicked`, mocha's `2 failing`, a signal such as
/// `Segmentation fault` or `Killed`, or TAP's `not ok`. Matching too much only
/// changes which lines a cut keeps first.
static FAILURE_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:errors?|exceptions?)\b|\b(?:fail(?:s|ed|ing|ure|ures)?|panic(?:s|ked)?|traceback|fatal|segfault|segmentation fault|abort(?:s|ed)?|killed|timed out|not ok)\b",
    )
    .expect("failure word pattern")
});

/// The kinds of matching line, in the order a cut gives them places. Only a
/// failed run has failure and stderr lines; every match of a run that passed
/// is `PLAIN`.
const FAILURE: usize = 0;
const STDERR: usize = 1;
const PLAIN: usize = 2;
const KINDS: usize = 3;

fn kind_of(failed: bool, stream: Stream, text: &str) -> usize {
    if !failed {
        PLAIN
    } else if FAILURE_WORD.is_match(text) || failure_tier(text).is_some() {
        FAILURE
    } else if stream == Stream::Stderr {
        STDERR
    } else {
        PLAIN
    }
}

/// Matching lines shown and found per stream, for the notice that counts what a
/// listing left out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    shown: [usize; 2],
    total: [usize; 2],
}

impl Tally {
    pub fn found(&mut self, stream: Stream, count: usize) {
        self.total[stream.index()] += count;
    }

    pub fn show(&mut self, stream: Stream) {
        self.shown[stream.index()] += 1;
    }

    pub fn add(&mut self, other: &Self) {
        for index in 0..2 {
            self.shown[index] += other.shown[index];
            self.total[index] += other.total[index];
        }
    }

    /// The same counts with every match shown.
    pub fn every_shown(&self) -> Self {
        Self {
            shown: self.total,
            total: self.total,
        }
    }

    pub fn shown(&self) -> usize {
        self.shown.iter().sum()
    }

    pub fn total(&self) -> usize {
        self.total.iter().sum()
    }

    /// Shown and found for one stream.
    pub fn of(&self, stream: Stream) -> (usize, usize) {
        (self.shown[stream.index()], self.total[stream.index()])
    }
}

/// `stdout 19 of 25, stderr 1 of 1`, leaving out a stream without matches.
impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut first = true;
        for stream in Stream::BOTH {
            let (shown, total) = self.of(stream);
            if total == 0 {
                continue;
            }
            if !first {
                f.write_str(", ")?;
            }
            first = false;
            write!(f, "{} {shown} of {total}", stream.name())?;
        }
        Ok(())
    }
}

/// The lines of a run's streams that contain a text. Every match is counted,
/// and the first `keep` of each kind are kept in line order, enough to choose
/// the lines for any limit up to `keep`.
pub struct Found {
    failed: bool,
    streams: Vec<Stream>,
    counts: Vec<[usize; KINDS]>,
    kept: Vec<[Vec<(usize, String)>; KINDS]>,
}

impl Found {
    /// Reads `streams` to the end. `failed` is whether the run failed.
    pub fn scan(
        directory: &Path,
        streams: &[Stream],
        needle: &str,
        failed: bool,
        keep: usize,
    ) -> Result<Self> {
        let mut found = Self {
            failed,
            streams: streams.to_vec(),
            counts: vec![[0; KINDS]; streams.len()],
            kept: streams.iter().map(|_| Default::default()).collect(),
        };
        matches(directory, streams, needle, |stream, line, text, whole| {
            let index = found
                .streams
                .iter()
                .position(|&searched| searched == stream)
                .unwrap_or_default();
            // A failure word can lie outside the excerpt, as `FAILED` does
            // before a long test ID.
            let kind = kind_of(failed, stream, whole);
            found.counts[index][kind] += 1;
            let kept = &mut found.kept[index][kind];
            if kept.len() < keep {
                kept.push((line, text.to_owned()));
            }
            true
        })?;
        Ok(found)
    }

    pub fn total(&self) -> usize {
        self.counts.iter().flatten().sum()
    }

    /// Every match counted, none shown yet.
    pub fn tally(&self) -> Tally {
        let mut tally = Tally::default();
        for (&stream, counts) in self.streams.iter().zip(&self.counts) {
            tally.found(stream, counts.iter().sum());
        }
        tally
    }

    /// The line of `stream` a cut shows first: on a failed run its first
    /// failure line, otherwise its first match.
    pub fn first(&self, stream: Stream) -> Option<(Stream, usize, &str)> {
        let index = self
            .streams
            .iter()
            .position(|&searched| searched == stream)?;
        let (line, text) = self.kept[index].iter().find_map(|kept| kept.first())?;
        Some((stream, *line, text.as_str()))
    }

    /// The lines to show within `limit`, at most the `keep` it was scanned
    /// with, as stream, line number and text. When every match fits, they come
    /// stream by stream in line order. Otherwise each stream with a match keeps
    /// a place. On a failed run, failure lines take the places first, then
    /// stderr lines, and the streams holding them come first. Lines stay in
    /// order within a stream.
    pub fn choose(&self, limit: usize) -> Vec<(Stream, usize, &str)> {
        let cut = self.total() > limit;
        let mut quota = vec![[0usize; KINDS]; self.streams.len()];
        if cut {
            let best = |counts: &[usize; KINDS]| (0..KINDS).find(|&kind| counts[kind] > 0);
            let mut reserved = self
                .counts
                .iter()
                .enumerate()
                .filter_map(|(index, counts)| Some((best(counts)?, index)))
                .collect::<Vec<_>>();
            reserved.sort_unstable();
            let mut left = limit;
            for (kind, index) in reserved.into_iter().take(limit) {
                quota[index][kind] += 1;
                left -= 1;
            }
            for kind in 0..KINDS {
                for (index, counts) in self.counts.iter().enumerate() {
                    let take = (counts[kind] - quota[index][kind]).min(left);
                    quota[index][kind] += take;
                    left -= take;
                }
            }
        } else {
            quota.clone_from(&self.counts);
        }
        let mut order = (0..self.streams.len()).collect::<Vec<_>>();
        if cut && self.failed {
            order.sort_by_key(|&index| {
                let first = (0..KINDS).find(|&kind| quota[index][kind] > 0);
                (first.unwrap_or(KINDS), index)
            });
        }
        let mut chosen = Vec::new();
        for index in order {
            let mut lines = (0..KINDS)
                .flat_map(|kind| self.kept[index][kind].iter().take(quota[index][kind]))
                .map(|(line, text)| (self.streams[index], *line, text.as_str()))
                .collect::<Vec<_>>();
            lines.sort_by_key(|&(_, line, _)| line);
            chosen.extend(lines);
        }
        chosen
    }
}

/// Calls `emit` with the stream, line number, excerpt around the match and the
/// whole line of each line that contains `needle`. Keep one overlapping window so
/// even a single enormous log line is searchable; for such a line, the whole line
/// is the window read so far.
pub fn matches(
    directory: &Path,
    streams: &[Stream],
    needle: &str,
    mut emit: impl FnMut(Stream, usize, &str, &str) -> bool,
) -> Result<()> {
    for &stream in streams {
        let mut file = justless_core::redact::Reader::new(
            justless_core::text::open_regular(&directory.join(stream.name()))?,
            justless_core::redact::for_archive(directory),
        );
        let mut window = Vec::new();
        let mut line_number = 1;
        let mut matched = false;
        loop {
            let read = file
                .by_ref()
                .take(SCAN_LINE_LIMIT as u64)
                .read_until(b'\n', &mut window)?;
            if read == 0 {
                break;
            }
            let newline = window.ends_with(b"\n");
            if !matched {
                let text = String::from_utf8_lossy(&window);
                let text = strip_ansi_cow(&text);
                if let Some(pos) = text.find(needle) {
                    let match_end = pos.saturating_add(needle.len()).min(text.len());
                    let mut start = text.ceil_char_boundary(pos.saturating_sub(100));
                    let mut end = text.floor_char_boundary(
                        start.saturating_add(400).max(match_end).min(text.len()),
                    );
                    // When bare carriage returns overwrite progress frames on the
                    // same line, bound the displayed excerpt to the frame holding
                    // the match so raw `\r` never corrupts `search` output.
                    if !needle.contains('\r') && text[start..end].contains('\r') {
                        if let Some(rel) = text[start..pos].rfind('\r') {
                            start += rel + 1;
                        }
                        if let Some(rel) = text[match_end..end].find('\r') {
                            end = match_end + rel;
                        }
                    }
                    if !emit(stream, line_number, text[start..end].trim_end(), &text) {
                        return Ok(());
                    }
                    matched = true;
                }
            }
            if newline {
                line_number += 1;
                matched = false;
                window.clear();
            } else if matched {
                window.clear();
            } else {
                let mut drop = window
                    .len()
                    .saturating_sub(needle.len().saturating_add(256));
                // Avoid slicing mid-UTF-8 codepoint or mid-CSI ANSI sequence at the
                // start of the retained overlap window.
                while drop > 0 && drop < window.len() && (window[drop] & 0xC0) == 0x80 {
                    drop += 1;
                }
                if drop > 0 {
                    let scan_start = drop.saturating_sub(64);
                    if let Some(esc_rel) = window[scan_start..drop].iter().rposition(|&b| b == 0x1b)
                    {
                        let esc = scan_start + esc_rel;
                        if window.get(esc + 1) == Some(&b'[')
                            && !window[esc + 2..drop]
                                .iter()
                                .any(|&b| (0x40..=0x7e).contains(&b))
                        {
                            drop = esc;
                        }
                    }
                }
                window.drain(..drop);
            }
        }
    }
    Ok(())
}

/// Largest `record.json` kept in memory while scanning or sorting run records.
/// Larger files stream their fields on demand so `resume` and `prune` never
/// buffer huge diagnostic records.
pub(crate) const INLINE_RECORD_CAP: u64 = 64 * 1024;

/// How long a run directory without a record or a lock can still be starting.
/// Justless locks a new run before it writes the run's first record.
const STARTING_MS: u64 = 60 * 1000;
/// How long an unfinished run without a lock file, recorded where locks are
/// unavailable or by an earlier Justless, counts as still in progress.
const UNLOCKED_MS: u64 = 24 * 60 * 60 * 1000;

/// Whether another Justless process is still recording this run. That process
/// holds the run's lock for as long as it lives, so a free lock means it was killed
/// and the run is pruned like any other. A finished run has no lock file.
fn in_flight(directory: &Path, age_ms: u64) -> bool {
    #[derive(Deserialize)]
    struct State {
        #[serde(default)]
        unfinished: bool,
    }
    let record = directory.join("record.json");
    match recording(directory) {
        // The first record is written once the lock is held, so a free lock without
        // a record can belong to a run that is just starting.
        Some(recording) => recording || age_ms < STARTING_MS && !record.exists(),
        // Only a recent run can still be in progress, so older records stay unread.
        None => {
            age_ms < UNLOCKED_MS
                && match open_regular(&record) {
                    Ok(mut file) => {
                        let mut head = Vec::new();
                        if Read::read_to_end(
                            &mut Read::take(&mut file, INLINE_RECORD_CAP),
                            &mut head,
                        )
                        .is_err()
                        {
                            return false;
                        }
                        // Finished records omit `unfinished` (`skip_serializing_if = Not::not`),
                        // so a fast byte check skips JSON parsing for finished runs.
                        if (head.len() as u64) < INLINE_RECORD_CAP {
                            head.windows(12).any(|w| w == b"\"unfinished\"")
                                && serde_json::from_slice::<State>(&head)
                                    .is_ok_and(|state| state.unfinished)
                        } else {
                            open_regular(&record)
                                .ok()
                                .and_then(|f| {
                                    serde_json::from_reader::<_, State>(BufReader::new(f)).ok()
                                })
                                .is_some_and(|state| state.unfinished)
                        }
                    }
                    Err(_) => age_ms < STARTING_MS,
                }
        }
    }
}

struct Stored {
    id: String,
    modified: u64,
    referenced: bool,
    files: Vec<(u64, u64, u64)>,
}

const PRUNE_STATE: &str = "prune-state.json";
/// Small caps (tight budgets or tests) always run an exact full scan, which is
/// already sub-millisecond with only a handful of runs.
const FAST_PRUNE_MIN_RUNS: usize = 16;
const FAST_PRUNE_MIN_BYTES: u64 = 1024 * 1024;
/// Re-audit exact disk usage at least this often even while under the limits.
const PRUNE_AUDIT_INTERVAL: usize = 64;
/// Maximum oldest removable runs cached in `prune-state.json` for O(1) steady-state eviction.
const PRUNE_QUEUE_CAP: usize = PRUNE_AUDIT_INTERVAL;
/// Per-run upper-bound headroom for metadata files (`record.json`, `replays.json`,
/// `recalls.json`) beyond raw stream lengths.
const PRUNE_META_HEADROOM: u64 = 4096;

#[derive(Default, Serialize, Deserialize)]
struct PruneState {
    upper_bytes: u64,
    known_dirs: usize,
    runs_since_audit: usize,
    in_flight: bool,
    /// Bounded tail of oldest removable kept `(id, exclusive_bytes)` from the
    /// last full `prune()`, stored newest-to-oldest so `.pop()` yields the single
    /// oldest removable candidate in O(1). Only non-`current`, non-baseline runs
    /// enter this queue.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    oldest: Vec<(String, u64)>,
}

fn valid_run_dir_name(id: &str) -> bool {
    if !id.starts_with("run-") || id.len() <= "run-".len() {
        return false;
    }
    let mut components = Path::new(id).components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
}

fn load_prune_state(workspace: &Workspace) -> Option<PruneState> {
    let bytes = justless_core::text::read_regular(&workspace.state.join(PRUNE_STATE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_prune_state(workspace: &Workspace, state: &PruneState) {
    let _ = justless_core::workspace::write_json(&workspace.state.join(PRUNE_STATE), state);
}

/// Amortized retention check called after recording a single run under
/// `capture.lock`. Skips the O(N_runs + N_baselines) disk scan when:
/// - `dir_count <= max_runs` and `next_bytes <= max_bytes`, or
/// - `dir_count == max_runs + 1` and `next_bytes <= max_bytes`, evicting the
///   single oldest cached removable run in O(1) syscalls after verifying it is
///   not `current`, is a real directory, and is not in-flight (non-baseline was
///   verified at the last audit, and `capture` only ever points baselines at
///   newly created runs).
///
/// Falls back to a full `prune()` every `PRUNE_AUDIT_INTERVAL` runs, whenever
/// the cached queue empties, or whenever any bound or check cannot be verified.
pub fn prune_after_run(
    workspace: &Workspace,
    current: &str,
    added_bytes: u64,
    drained: bool,
    max_runs: usize,
    max_bytes: u64,
) -> usize {
    let runs = workspace.state.join("runs");
    if !drained
        && max_runs >= FAST_PRUNE_MIN_RUNS
        && max_bytes >= FAST_PRUNE_MIN_BYTES
        && let Some(mut state) = load_prune_state(workspace)
        && !state.in_flight
        && state.runs_since_audit < PRUNE_AUDIT_INTERVAL
        && let Ok(entries) = fs::read_dir(&runs)
    {
        let dir_count = entries
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("run-"))
                    && entry.file_type().is_ok_and(|t| t.is_dir())
            })
            .count();
        let added = added_bytes.saturating_add(PRUNE_META_HEADROOM);
        let next_bytes = state.upper_bytes.saturating_add(added);
        if dir_count <= max_runs
            && dir_count == state.known_dirs.saturating_add(1)
            && next_bytes <= max_bytes
        {
            state.upper_bytes = next_bytes;
            state.known_dirs = dir_count;
            state.runs_since_audit += 1;
            save_prune_state(workspace, &state);
            return 0;
        }
        if dir_count == max_runs.saturating_add(1)
            && dir_count == state.known_dirs.saturating_add(1)
            && next_bytes <= max_bytes
            && let Some((evict_id, evict_bytes)) = state.oldest.pop()
            && evict_id != current
            && valid_run_dir_name(&evict_id)
        {
            let candidate = runs.join(&evict_id);
            if fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.is_dir()) {
                let now = now_ms();
                let modified = fs::metadata(candidate.join("record.json"))
                    .or_else(|_| fs::metadata(&candidate))
                    .and_then(|meta| meta.modified())
                    .map_or(now, millis);
                if !in_flight(&candidate, now.saturating_sub(modified))
                    && fs::remove_dir_all(&candidate).is_ok()
                {
                    state.upper_bytes = next_bytes.saturating_sub(evict_bytes);
                    state.known_dirs = max_runs;
                    state.runs_since_audit += 1;
                    save_prune_state(workspace, &state);
                    return 1;
                }
            }
        }
    }
    prune(workspace, current, max_runs, max_bytes)
}

/// Delete the oldest runs beyond `max_runs` or `max_bytes`. The current run and runs
/// that another live Justless process is still recording are always kept, and runs
/// that a rerun compares against go last. The caller holds the capture lock.
/// Returns the number of deleted runs.
pub fn prune(workspace: &Workspace, current: &str, max_runs: usize, max_bytes: u64) -> usize {
    let runs = workspace.state.join("runs");
    let Ok(entries) = fs::read_dir(&runs) else {
        return 0;
    };
    let baselines: BTreeMap<String, Vec<PathBuf>> = fs::read_dir(workspace.state.join("baselines"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let id = io::read_to_string(open_regular(&entry.path()).ok()?).ok()?;
            Some((id.trim().to_owned(), entry.path()))
        })
        .fold(BTreeMap::new(), |mut map, (id, path)| {
            map.entry(id).or_default().push(path);
            map
        });
    let now = now_ms();
    let mut stored = Vec::new();
    let mut in_flight_count = 0usize;
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        if !id.starts_with("run-") || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let directory = entry.path();
        let modified = fs::metadata(directory.join("record.json"))
            .or_else(|_| fs::metadata(&directory))
            .and_then(|meta| meta.modified())
            .map_or(now, millis);
        if id != current && in_flight(&directory, now.saturating_sub(modified)) {
            in_flight_count += 1;
            continue;
        }
        let files = fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|file| file.metadata().ok())
            .map(|meta| file_identity(&meta))
            .collect();
        stored.push(Stored {
            referenced: baselines.contains_key(&id),
            id,
            modified,
            files,
        });
    }
    // Keep the current run, then runs that reruns compare against, then the newest.
    stored.sort_by_key(|run| {
        (
            run.id != current,
            !run.referenced,
            std::cmp::Reverse(run.modified),
        )
    });
    // Files that kept runs hold. A file shared through hard links stays on disk while
    // any kept run links it, so it counts once, against the first run kept with it.
    // A deleted run holds nothing, so an older run that shares its file pays for it.
    let mut held = std::collections::BTreeSet::new();
    let mut removable = Vec::new();
    let (mut count, mut bytes, mut deleted) = (0usize, 0u64, 0usize);
    for run in stored {
        let added: Vec<_> = run
            .files
            .iter()
            .filter(|(device, inode, _)| *inode == 0 || !held.contains(&(*device, *inode)))
            .collect();
        let size: u64 = added.iter().map(|(_, _, size)| size).sum();
        let keep =
            run.id == current || (count < max_runs && bytes.saturating_add(size) <= max_bytes);
        if !keep && fs::remove_dir_all(runs.join(&run.id)).is_ok() {
            deleted += 1;
            for baseline in baselines.get(&run.id).into_iter().flatten() {
                let _ = fs::remove_file(baseline);
            }
            continue;
        }
        count += 1;
        bytes = bytes.saturating_add(size);
        held.extend(added.iter().map(|(device, inode, _)| (*device, *inode)));
        if keep && run.id != current && !run.referenced {
            removable.push((run.id, size));
        }
    }
    let start = removable.len().saturating_sub(PRUNE_QUEUE_CAP);
    let oldest = removable.split_off(start);
    save_prune_state(
        workspace,
        &PruneState {
            upper_bytes: bytes,
            known_dirs: count + in_flight_count,
            runs_since_audit: 0,
            in_flight: in_flight_count > 0,
            oldest,
        },
    );
    deleted
}

fn file_identity(meta: &fs::Metadata) -> (u64, u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino(), meta.len())
    }
    #[cfg(not(unix))]
    {
        (0, 0, meta.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Stream::{Stderr, Stdout};

    #[test]
    fn a_record_over_the_cap_leaves_the_streams_replayable() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("stdout"), b"upload failed\n").unwrap();
        // Sparse, so the test writes no data; the size alone refuses the read.
        File::create(dir.path().join("record.json"))
            .unwrap()
            .set_len(MAX_RECORD_BYTES + 1)
            .unwrap();
        let run = read_record(dir.path(), "run-big").unwrap();
        assert_eq!(
            (run.id.as_str(), run.family.as_str()),
            ("run-big", "unknown")
        );
    }

    fn found(failed: bool, lines: &[(Stream, usize, &str)]) -> Found {
        let mut found = Found {
            failed,
            streams: Stream::BOTH.to_vec(),
            counts: vec![[0; KINDS]; 2],
            kept: vec![Default::default(), Default::default()],
        };
        for &(stream, line, text) in lines {
            let kind = kind_of(failed, stream, text);
            found.counts[stream.index()][kind] += 1;
            found.kept[stream.index()][kind].push((line, text.to_owned()));
        }
        found
    }

    #[test]
    fn a_cut_keeps_a_place_for_each_stream_and_lines_in_order() {
        let lines = [
            (Stdout, 1, "a"),
            (Stdout, 2, "b"),
            (Stdout, 3, "c"),
            (Stderr, 1, "warning d"),
        ];
        // Within the limit, streams and lines keep their order.
        assert_eq!(found(true, &lines).choose(4), lines);
        // A run that passed keeps stdout first.
        assert_eq!(
            found(false, &lines).choose(2),
            [(Stdout, 1, "a"), (Stderr, 1, "warning d")]
        );
        assert_eq!(found(false, &lines).choose(1), [(Stdout, 1, "a")]);
        // A failed run gives stderr the first place.
        assert_eq!(
            found(true, &lines).choose(3),
            [(Stderr, 1, "warning d"), (Stdout, 1, "a"), (Stdout, 2, "b")]
        );
        assert_eq!(found(true, &lines).choose(1), [(Stderr, 1, "warning d")]);
        // A failure line outranks stderr, and stays in line order.
        let lines = [
            (Stdout, 1, "a"),
            (Stdout, 2, "b"),
            (Stdout, 3, "test result: FAILED. 1 failed"),
            (Stderr, 1, "warning d"),
        ];
        assert_eq!(
            found(true, &lines).choose(2),
            [
                (Stdout, 3, "test result: FAILED. 1 failed"),
                (Stderr, 1, "warning d")
            ]
        );
        assert_eq!(
            found(true, &lines).choose(3),
            [
                (Stdout, 1, "a"),
                (Stdout, 3, "test result: FAILED. 1 failed"),
                (Stderr, 1, "warning d")
            ]
        );
    }

    #[test]
    fn failure_words_signals_and_timeouts_count_anywhere_in_a_failed_runs_line() {
        for text in [
            "order-42 FAILED at settlement",
            "raised TimeoutError: slow",
            "thread 'main' panicked at src/lib.rs:3:5",
            "found 2 errors",
            "Traceback (most recent call last):",
            "fatal: not a repository",
            "  2 failing",
            "Segmentation fault (core dumped)",
            "segfault at 0 ip 0000",
            "Aborted (core dumped)",
            "process killed by signal 9",
            "Killed",
            "request timed out after 30s",
            "not ok 3 - settles order",
        ] {
            assert_eq!(kind_of(true, Stdout, text), FAILURE, "{text}");
        }
        for text in [
            "order-42 progress 3",
            "fail_fast = true",
            "passed",
            "killed_count = 0",
            "nothing failing_here",
        ] {
            assert_eq!(kind_of(true, Stdout, text), PLAIN, "{text}");
        }
        assert_eq!(kind_of(true, Stderr, "Compiling demo"), STDERR);
        assert_eq!(kind_of(false, Stderr, "error: demo"), PLAIN);
    }

    #[test]
    fn a_tally_names_only_streams_with_matches() {
        let mut tally = Tally::default();
        tally.found(Stdout, 25);
        assert_eq!(tally.to_string(), "stdout 0 of 25");
        tally.found(Stderr, 1);
        tally.show(Stderr);
        assert_eq!(tally.to_string(), "stdout 0 of 25, stderr 1 of 1");
        assert_eq!(
            tally.every_shown().to_string(),
            "stdout 25 of 25, stderr 1 of 1"
        );
    }

    #[test]
    fn fit_lines_cuts_at_a_line_end_or_inside_a_long_first_line() {
        for (preview, expected) in [
            ("short\n".to_owned(), "short\n".to_owned()),
            (
                format!("! flag\n{}\n", "x".repeat(60)),
                "! flag\n[more in full log]\n".to_owned(),
            ),
            // The cut falls inside the `é`, so it moves before it.
            (
                format!("! {}é{}\n", "f".repeat(25), "g".repeat(30)),
                format!("! {}\n[more in full log]\n", "f".repeat(25)),
            ),
        ] {
            let mut bytes = preview.clone().into_bytes();
            fit_lines(&mut bytes, 48);
            assert_eq!(String::from_utf8(bytes).unwrap(), expected, "{preview:?}");
        }
    }

    #[test]
    fn failure_tier_recognizes_nextest_and_go_test_failures() {
        let log = concat!(
            "        PASS [   0.004s] demo::unit test_ok\n",
            "        FAIL [   0.012s] demo::unit test_bad\n",
            "     TIMEOUT [  60.001s] demo::unit test_hang\n",
            "--- FAIL: TestOrder (0.01s)\n",
            "FAIL\tgithub.com/example/demo\t0.123s\n",
            "ok  \tgithub.com/example/other\t0.010s\n",
        );
        assert_eq!(
            failure_lines(log),
            vec![false, true, true, true, true, false]
        );
    }

    fn test_workspace(root: &Path) -> Workspace {
        Workspace {
            root: root.to_path_buf(),
            cwd: root.to_path_buf(),
            state: root.join(".justless"),
            origin: root.to_path_buf(),
        }
    }

    #[cfg(unix)]
    fn fake_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn merged_docker_logs_gets_logview_folding_and_valid_stdout_replay() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let docker = fake_script(
            dir.path(),
            "docker",
            r#"i=1
while [ $i -le 45 ]; do
    echo "2026-11-25T10:00:$(printf '%02d' $((i % 60)))Z INFO api: handled GET /healthz status=200 latency=1ms req_id=req-$i"
    i=$((i + 1))
done
echo "2026-11-25T10:01:00Z ERROR api: ConnectionRefusedError: dial tcp 10.0.0.5:5432 failed" >&2
echo "    at pool.connect (/app/db.js:42:11)" >&2
i=46
while [ $i -le 90 ]; do
    echo "2026-11-25T10:01:$(printf '%02d' $((i % 60)))Z INFO api: handled GET /healthz status=200 latency=2ms req_id=req-$i"
    i=$((i + 1))
done"#,
        );
        let args = vec![
            docker.as_os_str().to_os_string(),
            OsString::from("logs"),
            OsString::from("api"),
            OsString::from("--tail"),
            OsString::from("500"),
        ];
        let words: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        let settings = ws.settings().unwrap();
        let selection =
            justless_shell::filters::Selection::for_run(&args, &settings.filters).unwrap();
        assert_eq!(
            selection.profile,
            Some(justless_shell::filters::Profile::Logs)
        );
        let merged = justless_shell::merge::joins(true, selection.profile);
        assert!(merged, "docker logs --merge must join streams");

        let budget = crate::adaptive::preview_budget(&ws, &args).unwrap();
        let explicit_budget = !crate::adaptive::take_advised(&ws, &args, budget);
        assert!(!explicit_budget);

        let family = family_of(&args, &selection);
        let mut archive = Archive::create(&ws, &family, &label::label(&words), true).unwrap();
        let mut cmd = Command::new(&args[0]);
        cmd.current_dir(&ws.cwd).args(&args[1..]);
        let status = exit_code(
            archive
                .run(&mut cmd, settings.max_run_bytes, merged)
                .unwrap()
                .unwrap(),
        );
        let capture = Capture {
            workspace: &ws,
            args: &args,
            words: &words,
            selection: &selection,
            max_bytes: budget,
            explicit_budget,
            session: "merged-log-test",
            subagent: None,
            fresh: true,
            window: false,
            hook: true,
            agent_footer: true,
            merge: true,
            merged,
            redactor: None,
            retention: (settings.max_runs, settings.max_archive_bytes),
            origin: None,
            pieces: &[],
            json_grouping: settings.json_grouping,
            lossless_only: settings.lossless_only,
            ends_early: false,
        };
        let ((previews, report), _footer, run) =
            capture.record(&mut archive, family, status, None).unwrap();

        assert!(report, "merged docker logs should use logview report");
        assert_eq!(run.replaced.as_deref(), Some("both"));
        assert_eq!(run.budget_bytes, Some(budget));
        assert!(!run.explicit_budget);
        assert_eq!(run.stream_bytes.get(1).copied(), Some(0));
        assert!(previews[1].1.is_empty());

        let shown = String::from_utf8(previews[0].1.clone()).unwrap();
        assert!(
            shown.len() * 3 < run.raw_bytes as usize,
            "expected strong folding, got {} of {} bytes:\n{shown}",
            shown.len(),
            run.raw_bytes
        );
        assert!(
            shown.contains("ConnectionRefusedError"),
            "error from merged stderr must be preserved:\n{shown}"
        );
        assert!(
            !shown.contains("[stderr:"),
            "merged logview must emit only stdout pointers:\n{shown}"
        );

        // Verify every [stdout:A] or [stdout:A-B] pointer resolves cleanly in the archived stdout.
        let archived =
            fs::read_to_string(ws.state.join("runs").join(&run.id).join("stdout")).unwrap();
        let archived_lines: Vec<&str> = archived.lines().collect();
        let ptr_re = Regex::new(r"\[stdout:(\d+)(?:-(\d+))?\]").unwrap();
        let mut pointer_count = 0;
        let mut error_replayed = false;
        for cap in ptr_re.captures_iter(&shown) {
            pointer_count += 1;
            let from: usize = cap[1].parse().unwrap();
            let to: usize = cap.get(2).map_or(from, |m| m.as_str().parse().unwrap());
            assert!(
                from >= 1 && to >= from && to <= archived_lines.len(),
                "invalid pointer [stdout:{from}-{to}] for {} lines",
                archived_lines.len()
            );
            let slice = archived_lines[from - 1..to].join("\n");
            if slice.contains("ConnectionRefusedError") {
                error_replayed = true;
            }
        }
        assert!(pointer_count >= 2, "expected stdout pointers:\n{shown}");
        assert!(
            error_replayed,
            "error line pointer must replay exact ConnectionRefusedError line:\n{shown}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn record_persists_replaced_budget_and_explicit_flag_across_views() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let latest_run = |ws: &Workspace| -> Run {
            let mut entries: Vec<_> = fs::read_dir(ws.state.join("runs"))
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("run-"))
                .collect();
            entries.sort_by_key(|e| {
                serde_json::from_slice::<Run>(&fs::read(e.path().join("record.json")).unwrap())
                    .unwrap()
                    .completed_ms
            });
            let path = entries.last().unwrap().path().join("record.json");
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
        };

        // 1. Adaptive vs explicit budget handoff via execute().
        let noisy = fake_script(
            dir.path(),
            "noisy",
            "i=0; while [ $i -lt 300 ]; do echo \"line $i of verbose output payload\"; i=$((i+1)); done",
        );
        let noisy_args = vec![noisy.as_os_str().to_os_string()];
        let advised = crate::adaptive::preview_budget(&ws, &noisy_args).unwrap();
        assert_eq!(
            execute(
                &ws,
                &noisy_args,
                advised,
                false,
                ("s", None),
                (true, false),
                true,
                false
            )
            .unwrap(),
            0
        );
        let adaptive_run = latest_run(&ws);
        assert_eq!(adaptive_run.replaced, None);
        assert_eq!(adaptive_run.budget_bytes, Some(advised));
        assert!(!adaptive_run.explicit_budget);

        // Calling execute directly (as `run --max-bytes 3500` does) sets explicit_budget = true.
        assert_eq!(
            execute(
                &ws,
                &noisy_args,
                3500,
                false,
                ("s", None),
                (true, false),
                true,
                false
            )
            .unwrap(),
            0
        );
        let explicit_run = latest_run(&ws);
        assert_eq!(explicit_run.budget_bytes, Some(3500));
        assert!(explicit_run.explicit_budget);

        // 2. json_view sets replaced = Some("stdout").
        let mut rows = String::from("[");
        for i in 0..80 {
            if i > 0 {
                rows.push(',');
            }
            rows.push_str(&format!(
                "{{\"id\":{i},\"service\":\"api-{i}\",\"status\":\"running\",\"region\":\"us-east-1\"}}"
            ));
        }
        rows.push(']');
        let json_cmd = fake_script(
            dir.path(),
            "emit_json",
            &format!("printf '%s\\n' '{}'", rows),
        );
        let json_args = vec![json_cmd.as_os_str().to_os_string()];
        let budget = crate::adaptive::preview_budget(&ws, &json_args).unwrap();
        assert_eq!(
            execute(
                &ws,
                &json_args,
                budget,
                false,
                ("s", None),
                (true, false),
                true,
                false
            )
            .unwrap(),
            0
        );
        let json_run = latest_run(&ws);
        assert_eq!(json_run.replaced.as_deref(), Some("stdout"));
        assert_eq!(json_run.budget_bytes, Some(budget));
        assert!(!json_run.explicit_budget);

        // 3. Stderr-heavy jest summary (covers_stderr == true) sets replaced = Some("both").
        let mut jest_err = String::new();
        for i in 0..80 {
            jest_err.push_str(&format!("PASS src/mod_{i:02}.test.ts\n"));
        }
        jest_err.push_str(
            "\nTest Suites: 80 passed, 80 total\nTests:       240 passed, 240 total\nSnapshots:   0 total\nTime:        2.41 s\n",
        );
        let jest_file = dir.path().join("jest.err");
        fs::write(&jest_file, &jest_err).unwrap();
        let jest = fake_script(
            dir.path(),
            "jest",
            &format!("cat '{}' >&2", jest_file.display()),
        );
        let jest_args = vec![jest.as_os_str().to_os_string()];
        let budget = crate::adaptive::preview_budget(&ws, &jest_args).unwrap();
        assert_eq!(
            execute(
                &ws,
                &jest_args,
                budget,
                false,
                ("s", None),
                (true, false),
                true,
                false
            )
            .unwrap(),
            0
        );
        let jest_run = latest_run(&ws);
        assert_eq!(jest_run.replaced.as_deref(), Some("both"));
        assert_eq!(jest_run.budget_bytes, Some(budget));
        assert!(!jest_run.explicit_budget);
    }

    #[test]
    fn known_lint_tool_recognizes_dart_and_flutter_analyze() {
        for words in [
            &["dart", "analyze"][..],
            &["dart", "analyze", "lib/"][..],
            &["flutter", "analyze"][..],
            &["flutter", "analyze", "--no-pub", "--fatal-infos"][..],
            &["/usr/local/bin/flutter", "analyze"][..],
        ] {
            assert_eq!(
                justless_reports::lint::known_tool_for_words(words),
                Some(justless_reports::lint::Tool::DartAnalyze),
                "expected DartAnalyze for {words:?}"
            );
        }
        for words in [
            &["dart", "analyze", "--format=json"][..],
            &["dart", "analyze", "--format", "json"][..],
            &["dart", "analyze", "--format=machine"][..],
            &["dart", "analyze", "--format", "machine"][..],
            &["flutter", "analyze", "--write=report.txt"][..],
            &["flutter", "analyze", "--write", "report.txt"][..],
            &["flutter", "analyze", "--watch"][..],
            &["dart", "analyze", "--help"][..],
            &["flutter", "analyze", "-h"][..],
            &["dart", "test"][..],
            &["flutter", "test"][..],
        ] {
            assert_eq!(
                justless_reports::lint::known_tool_for_words(words),
                None,
                "expected None for {words:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn lossless_only_preserves_raw_logs_while_compacting_bijective_json() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        fs::write(ws.root.join(".justless.toml"), "lossless_only = true\n").unwrap();
        let settings = ws.settings().unwrap();
        assert!(settings.lossless_only);

        // 1. Oversized lossy logs (> max_bytes) stay 100% raw & untruncated while archiving cleanly.
        let mut raw_logs = String::new();
        for i in 0..120 {
            raw_logs.push_str(&format!(
                "2026-11-26T10:00:{:02}Z INFO worker=api req_id={i} status=200 ok\n",
                i % 60
            ));
        }
        assert!(raw_logs.len() > 2048);
        let origin_logs = Origin {
            command: "docker logs api".into(),
            label: "docker logs".into(),
            note: String::new(),
            outline: None,
        };
        let log_args = vec![
            OsString::from("docker"),
            OsString::from("logs"),
            OsString::from("api"),
        ];
        let rec_logs = record_cut(
            &ws,
            &log_args,
            raw_logs.as_bytes(),
            0,
            1024,
            "lossless-test",
            (&origin_logs, &[], false),
        )
        .unwrap();
        assert_eq!(rec_logs.previews[0].1, raw_logs.as_bytes());
        assert_eq!(rec_logs.run.replaced, None);
        assert!(
            ws.state
                .join("runs")
                .join(&rec_logs.run.id)
                .join("stdout")
                .is_file()
        );

        // 2. Bijective JSON still compacts losslessly (even when the bijective view exceeds max_bytes).
        let mut rows = String::from("[");
        for i in 0..80 {
            if i > 0 {
                rows.push(',');
            }
            rows.push_str(&format!(
                "{{\"id\":{i},\"service\":\"api-{i}\",\"status\":\"running\",\"region\":\"us-east-1\"}}"
            ));
        }
        rows.push_str("]\n");
        let origin_json = Origin {
            command: "gh api /services".into(),
            label: "gh api".into(),
            note: String::new(),
            outline: None,
        };
        let json_args = vec![
            OsString::from("gh"),
            OsString::from("api"),
            OsString::from("/services"),
        ];
        let rec_json = record_cut(
            &ws,
            &json_args,
            rows.as_bytes(),
            0,
            1024,
            "lossless-test",
            (&origin_json, &[], false),
        )
        .unwrap();
        let shown = String::from_utf8(rec_json.previews[0].1.clone()).unwrap();
        assert_eq!(rec_json.run.replaced.as_deref(), Some("stdout"));
        assert!(
            shown.len() < rows.len(),
            "bijective JSON view must shrink output"
        );
        assert!(
            !shown.contains("more lines of this view"),
            "lossless_only must never clip bijective JSON:\n{shown}"
        );
        assert!(
            shown.contains("api-0") && shown.contains("api-79"),
            "{shown}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn xcodebuild_combined_capture_dedups_stderr_handles_merged_and_fails_closed_on_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let settings = ws.settings().unwrap();

        let mut stdout_body = String::from("note: Using new build system\n");
        for i in 1..=60 {
            stdout_body.push_str(&format!(
                "CompileSwift normal arm64 /Users/dev/App/Sources/File{i}.swift (in target 'MyApp' from project 'MyApp')\n"
            ));
        }
        stdout_body.push_str(concat!(
            "/Users/dev/App/Sources/Auth.swift:42:10: error: cannot find 'tokenStore' in scope\n",
            "The following build commands failed:\n",
            "\tSwiftCompile normal arm64 Compiling\\ Auth.swift\n",
            "(1 failure)\n",
            "** BUILD FAILED **\n",
        ));
        let mut stderr_body = String::new();
        for i in 1..=15 {
            stderr_body.push_str(&format!(
                "ld: warning: ignoring duplicate libraries: '-lfoo{i}'\n"
            ));
        }
        stderr_body.push_str("ld: error: Undefined symbol: _legacy_init\n");

        let out_file = dir.path().join("xb.out");
        let err_file = dir.path().join("xb.err");
        fs::write(&out_file, &stdout_body).unwrap();
        fs::write(&err_file, &stderr_body).unwrap();

        let script = fake_script(
            dir.path(),
            "xcodebuild",
            &format!(
                "cat '{}'; cat '{}' >&2; exit 65",
                out_file.display(),
                err_file.display()
            ),
        );
        let args = vec![
            script.as_os_str().to_os_string(),
            OsString::from("-scheme"),
            OsString::from("MyApp"),
            OsString::from("build"),
        ];
        let words: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        let selection =
            justless_shell::filters::Selection::for_run(&args, &settings.filters).unwrap();
        let family = family_of(&args, &selection);
        assert_eq!(family, "xcodebuild");

        let run_case = |merged: bool, cap: u64, session: &str| {
            let mut archive = Archive::create(&ws, &family, &label::label(&words), true).unwrap();
            let mut cmd = Command::new(&args[0]);
            cmd.current_dir(&ws.cwd).args(&args[1..]);
            let status = exit_code(archive.run(&mut cmd, cap, merged).unwrap().unwrap());
            let capture = Capture {
                workspace: &ws,
                args: &args,
                words: &words,
                selection: &selection,
                max_bytes: 8192,
                explicit_budget: true,
                session,
                subagent: None,
                fresh: true,
                window: false,
                hook: true,
                agent_footer: true,
                merge: merged,
                merged,
                redactor: None,
                retention: (settings.max_runs, settings.max_archive_bytes),
                origin: None,
                pieces: &[],
                json_grouping: settings.json_grouping,
                lossless_only: settings.lossless_only,
                ends_early: false,
            };
            capture
                .record(&mut archive, family.clone(), status, None)
                .unwrap()
        };

        // 1. Separate stdout + stderr: summary covers both streams and clears raw stderr preview.
        let ((previews, report), _footer, run) =
            run_case(false, settings.max_run_bytes, "xb-split");
        assert!(report, "expected xcodebuild summary report");
        assert_eq!(run.replaced.as_deref(), Some("both"));
        assert!(
            previews[1].1.is_empty(),
            "stderr preview must be cleared so warnings are not duplicated raw: {:?}",
            String::from_utf8_lossy(&previews[1].1)
        );
        let shown = String::from_utf8(previews[0].1.clone()).unwrap();
        assert!(
            shown.contains("ld: error: Undefined symbol: _legacy_init [stderr:16-16]"),
            "{shown}"
        );
        assert!(
            shown.contains("15 warning(s)"),
            "stderr warnings must be folded into the summary count:\n{shown}"
        );
        assert!(
            !shown.contains("ignoring duplicate libraries"),
            "raw stderr warning lines must not appear in summary:\n{shown}"
        );

        // 2. Merged (`2>&1`): `whole` allows merged runs to route through XcodebuildScan.
        let ((merged_previews, merged_report), _footer, merged_run) =
            run_case(true, settings.max_run_bytes, "xb-merged");
        assert!(merged_report, "merged xcodebuild must still summarize");
        assert_eq!(merged_run.replaced.as_deref(), Some("both"));
        assert!(merged_previews[1].1.is_empty());
        let merged_shown = String::from_utf8(merged_previews[0].1.clone()).unwrap();
        assert!(
            merged_shown.contains("ld: error: Undefined symbol: _legacy_init"),
            "{merged_shown}"
        );

        // 3. Truncated archive (`!run.produced_bytes.is_empty()`): clears `summary.xcodebuild` and fails closed.
        let ((_trunc_previews, trunc_report), _footer, trunc_run) =
            run_case(false, 512, "xb-truncated");
        assert!(!trunc_run.produced_bytes.is_empty());
        assert!(
            trunc_run.summary.xcodebuild.is_none(),
            "truncated xcodebuild log must invalidate summary.xcodebuild"
        );
        assert!(!trunc_report, "truncated xcodebuild log must fail closed");
    }

    #[test]
    fn q16_lockdiff_redacts_before_fit_truncation_and_rev_slicing() {
        let dir = tempfile::tempdir().unwrap();
        let git_ok = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git_ok(&["init", "-q"]);

        let tok = concat!("ghp", "_", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let long_old_url = format!("git+https://old.example/{}/repo.git", "a".repeat(320));
        let evil_new_url = format!("git+https://{tok}@evil.example/repo.git");
        let cargo_old = format!(
            "version = 4\n\n[[package]]\nname = \"p\"\nversion = \"1.0.0\"\nsource = \"{long_old_url}\"\nchecksum = \"111\"\n"
        );
        let cargo_new = format!(
            "version = 4\n\n[[package]]\nname = \"p\"\nversion = \"1.0.0\"\nsource = \"{evil_new_url}\"\nchecksum = \"111\"\n"
        );
        let flake_old = concat!(
            "{\n  \"nodes\": {\n    \"nixpkgs\": {\n      \"locked\": {\n",
            "        \"type\": \"github\",\n        \"owner\": \"NixOS\",\n",
            "        \"repo\": \"nixpkgs\",\n        \"rev\": \"111111111111aaaa\",\n",
            "        \"narHash\": \"sha256-old=\"\n      }\n    },\n",
            "    \"root\": { \"inputs\": { \"nixpkgs\": \"nixpkgs\" } }\n  },\n",
            "  \"root\": \"root\",\n  \"version\": 7\n}\n"
        );
        let flake_new = flake_old
            .replace("111111111111aaaa", tok)
            .replace("sha256-old=", "sha256-new=");

        fs::write(dir.path().join("Cargo.lock"), &cargo_old).unwrap();
        fs::write(dir.path().join("flake.lock"), flake_old).unwrap();
        fs::write(dir.path().join("src.txt"), "line1\nline2\n").unwrap();
        git_ok(&["add", "Cargo.lock", "flake.lock", "src.txt"]);
        git_ok(&["commit", "-q", "-m", "init"]);

        fs::write(dir.path().join("Cargo.lock"), &cargo_new).unwrap();
        fs::write(dir.path().join("flake.lock"), &flake_new).unwrap();
        fs::write(dir.path().join("src.txt"), "line1\nchanged\n").unwrap();

        let ws = test_workspace(dir.path());
        let settings = ws.settings().unwrap();
        let redactor = justless_core::redact::for_run(&ws).unwrap();
        assert!(redactor.is_some());

        let run_git_diff = |extra_args: &[&str], max_bytes: usize, session: &str| {
            let mut args = vec![OsString::from("git"), OsString::from("diff")];
            args.extend(extra_args.iter().map(OsString::from));
            let words: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
            let selection =
                justless_shell::filters::Selection::for_run(&args, &settings.filters).unwrap();
            let family = family_of(&args, &selection);
            let mut archive = Archive::create(&ws, &family, &label::label(&words), true).unwrap();
            let mut cmd = Command::new(&args[0]);
            cmd.current_dir(&ws.cwd).args(&args[1..]);
            let status = exit_code(
                archive
                    .run(&mut cmd, settings.max_run_bytes, false)
                    .unwrap()
                    .unwrap(),
            );
            let capture = Capture {
                workspace: &ws,
                args: &args,
                words: &words,
                selection: &selection,
                max_bytes,
                explicit_budget: true,
                session,
                subagent: None,
                fresh: true,
                window: false,
                hook: true,
                agent_footer: true,
                merge: false,
                merged: false,
                redactor,
                retention: (settings.max_runs, settings.max_archive_bytes),
                origin: None,
                pieces: &[],
                json_grouping: settings.json_grouping,
                lossless_only: settings.lossless_only,
                ends_early: false,
            };
            let ((previews, _), _, _) = capture.record(&mut archive, family, status, None).unwrap();
            String::from_utf8(previews[0].1.clone()).unwrap()
        };

        // 1. Tight `--max-bytes 512` truncating Cargo.lock source-changed flag mid-line
        //    must NEVER leak any raw GitHub token prefix.
        let tight = run_git_diff(&["--", "Cargo.lock", "src.txt"], 512, "q16-tight");
        assert!(tight.contains("! Cargo.lock:"), "{tight}");
        assert!(
            !tight.contains(&tok[..4]) && !tight.contains(&tok[4..12]),
            "raw secret prefix leaked under tight max_bytes:\n{tight}"
        );

        // 2. Default `--max-bytes 8192` on flake.lock rev must redact before `short_slice(rev, 12)`.
        let flake_out = run_git_diff(&["--", "flake.lock"], 8192, "q16-flake");
        assert!(
            flake_out.contains("[redacted:github-token]")
                || flake_out.contains("[redacted:github-token:"),
            "{flake_out}"
        );
        assert!(
            !flake_out.contains(&tok[..4]) && !flake_out.contains(&tok[4..12]),
            "raw secret prefix leaked via flake.lock rev slicing:\n{flake_out}"
        );

        // 3. `fit` and `fit_lines` must never chop a `[redacted:...]` marker mid-tag.
        let sample = format!(
            "prefix {} [redacted:url-password:01be] suffix\n",
            "x".repeat(40)
        );
        for budget in 45..95 {
            let cut = fit(sample.clone(), budget);
            assert!(
                !cut.contains("[redac") || cut.contains("[redacted:url-password:01be]"),
                "fit chopped marker at budget {budget}:\n{cut}"
            );
            let mut buf = sample.as_bytes().to_vec();
            fit_lines(&mut buf, budget);
            let cut_lines = String::from_utf8(buf).unwrap();
            assert!(
                !cut_lines.contains("[redac") || cut_lines.contains("[redacted:url-password:01be]"),
                "fit_lines chopped marker at budget {budget}:\n{cut_lines}"
            );
        }
    }

    #[test]
    fn floor_cuts_noise_and_says_what_it_cut() {
        let base64: String = (0..300)
            .map(|i| ["Qm", "x9", "aZ", "k+", "P0"][i % 5])
            .collect();
        let hex = "0123456789abcdef".repeat(12);
        let frames: String = (0..=50).map(|i| format!("\r{:>3}%", i * 2)).collect();
        for (input, expected) in [
            (
                format!("Downloading{frames}\n"),
                "100% [51 earlier progress frame(s) cut]\n".to_owned(),
            ),
            ("ok\r\nok 2\r\n".to_owned(), "ok\r\nok 2\r\n".to_owned()),
            (
                format!("data: {base64} end\n"),
                format!(
                    "data: {}[… 576 base64 characters cut …]{} end\n",
                    &base64[..12],
                    &base64[588..]
                ),
            ),
            (
                format!("{hex}\n"),
                format!(
                    "{}[… 168 hex characters cut …]{}\n",
                    &hex[..12],
                    &hex[180..]
                ),
            ),
            (
                format!("checksum {}\n", "ab".repeat(64)),
                format!("checksum {}\n", "ab".repeat(64)),
            ),
            (
                format!("/{}\n", "dir/".repeat(80)),
                format!("/{}\n", "dir/".repeat(80)),
            ),
            (
                "tick\n".repeat(30),
                "tick\n[last line repeated 29 more time(s)]\n".to_owned(),
            ),
            ("a\na\nb\n".to_owned(), "a\na\nb\n".to_owned()),
            ("error: x\n".repeat(3), "error: x\n".repeat(3)),
            (format!("error{frames}\n"), format!("error{frames}\n")),
            (
                format!("@@ -1 +1 @@\n{}", "+x\n".repeat(30)),
                format!("@@ -1 +1 @@\n{}", "+x\n".repeat(30)),
            ),
        ] {
            assert_eq!(
                compact_floor(&input).unwrap_or_else(|| input.clone()),
                expected,
                "{input:?}"
            );
        }
    }

    #[test]
    fn failure_blocks_and_every_patch_stay_whole() {
        let base64: String = (0..150)
            .map(|i| ["Qm", "x9", "aZ", "k+", "P0"][i % 5])
            .collect();
        let hex: String = (0..200)
            .map(|i| char::from(b"0123456789abcdef"[i * 7 % 16]))
            .collect();
        let e = "\u{1b}";
        for input in [
            format!(
                "thread 'tests::digest' panicked at src/lib.rs:10:5:\nunexpected digest {hex}\n"
            ),
            format!(
                "Traceback (most recent call last):\n  File \"a.py\", line 3, in <module>\n    load('{base64}')\n    load('{base64}')\nValueError: bad\n"
            ),
            format!(
                "E       AssertionError: assert left == right\nE         + {base64}\n{}",
                "E\n".repeat(30)
            ),
            format!(
                "@@@ -1,3 -1,3 +1,30 @@@\n+ {base64}\n{}",
                "+ same line\n".repeat(25)
            ),
            format!(
                "{e}[36m@@ -1,3 +1,12 @@{e}[m\n{e}[32m+{base64}{e}[m\n{}",
                format!("{e}[32m+same line{e}[m\n").repeat(10)
            ),
        ] {
            assert_eq!(compact_floor(&input), None, "{input:?}");
        }
    }

    #[test]
    fn floor_folds_consecutive_timestamped_repeats_without_touching_errors() {
        let mut log = String::new();
        for s in 1..=10 {
            log.push_str(&format!(
                "2026-11-25T14:01:{s:02}.000Z INFO heartbeat ok worker=1\n"
            ));
        }
        log.push_str("2026-11-25T14:01:11.000Z ERROR db down\n");
        log.push_str("2026-11-25T14:01:12.000Z ERROR db down\n");
        let out = compact_floor(&log).unwrap();
        assert!(
            out.contains("2026-11-25T14:01:01.000Z INFO heartbeat ok worker=1\n[similar line repeated 9 more time(s) with different timestamps]\n"),
            "{out}"
        );
        assert_eq!(out.matches("ERROR db down").count(), 2, "{out}");
    }

    #[test]
    fn floor_collapses_external_stack_frames_while_preserving_archive_line_numbers() {
        let mut log = String::new();
        for _ in 0..20 {
            log.push_str("waiting\n");
        }
        log.push_str("Error: connection lost\n");
        log.push_str("    at throwSite (node:net:1495:16)\n");
        for i in 0..8 {
            log.push_str(&format!(
                "    at Client.step{i} (/work/node_modules/pg/lib/client.js:{}:10)\n",
                100 + i
            ));
        }
        log.push_str("    at settle (/work/src/orders.ts:42:9)\n");
        let out = compact_floor_stream(&log, std::path::Path::new("/work"), "stderr").unwrap();
        assert!(
            out.contains("[last line repeated 19 more time(s)]\n"),
            "{out}"
        );
        assert!(
            out.contains("    [… 8 runtime/dependency frames (node_modules/pg) in stderr:23-30]\n"),
            "{out}"
        );
        assert!(
            out.contains("    at settle (/work/src/orders.ts:42:9)\n"),
            "{out}"
        );
    }

    #[test]
    fn floor_preserves_multibyte_utf8_across_progress_elision_and_ansi() {
        let hex = "0123456789abcdef".repeat(12);
        let frames: String = (0..=40)
            .map(|i| format!("\r進捗🚀 {:>3}%", i * 2))
            .collect();
        let e = "\u{1b}";
        let mut input = format!("開始{frames}\n日本語データ: {hex} 完了✨\n{e}[32m緑の行{e}[0m\n");
        for s in 1..=8 {
            input.push_str(&format!(
                "2026-11-26T10:00:{s:02}.000Z INFO 同期完了✨ node=α\n"
            ));
        }
        let out = compact_floor(&input).expect("compacted");
        assert!(
            out.contains("進捗🚀  80% [41 earlier progress frame(s) cut]\n"),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "日本語データ: {}[… 168 hex characters cut …]{} 完了✨\n",
                &hex[..12],
                &hex[180..]
            )),
            "{out}"
        );
        assert!(out.contains(&format!("{e}[32m緑の行{e}[0m\n")), "{out}");
        assert!(
            out.contains(
                "2026-11-26T10:00:01.000Z INFO 同期完了✨ node=α\n[similar line repeated 7 more time(s) with different timestamps]\n"
            ),
            "{out}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_capture_mode_compacts_csv_via_csvview_and_fails_closed_on_prose() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        assert!(!ws.settings().unwrap().lossless_only);

        // 1. Tier 1 bijective CSV compaction under budget (default mode, not lossless_only).
        let mut csv_t1 = String::from("id,service,region,env,status\n");
        for i in 1..=25 {
            csv_t1.push_str(&format!(
                "{i},\"api-{i:02}\",\"us-east-1\",\"prod\",\"ok\"\n"
            ));
        }
        assert!(csv_t1.len() < 4096);
        let origin_t1 = Origin {
            command: "export-csv --small".into(),
            label: "export-csv".into(),
            note: String::new(),
            outline: None,
        };
        let args = vec![OsString::from("export-csv")];
        let rec_t1 = record_cut(
            &ws,
            &args,
            csv_t1.as_bytes(),
            0,
            4096,
            "csv-default-t1",
            (&origin_t1, &[], false),
        )
        .unwrap();
        let shown_t1 = String::from_utf8(rec_t1.previews[0].1.clone()).unwrap();
        assert_eq!(rec_t1.run.replaced.as_deref(), Some("stdout"));
        assert!(shown_t1.len() + 64 < csv_t1.len(), "{shown_t1}");
        assert!(
            shown_t1.contains("region=us-east-1") && shown_t1.contains("env=prod"),
            "expected constant columns hoisted in Tier 1:\n{shown_t1}"
        );
        assert!(
            shown_t1.contains("api-01") && shown_t1.contains("api-25"),
            "Tier 1 must preserve every row:\n{shown_t1}"
        );

        // 2. Tier 2 bounded CSV compaction over budget preserves exact [stdout:A-B] pointer.
        let mut csv_t2 = String::from("id,service,region,env,latency_ms,status\n");
        for i in 1..=200 {
            csv_t2.push_str(&format!(
                "{i},\"api-{i:03}\",\"us-east-1\",\"prod\",{},\"ok\"\n",
                10 + (i % 50)
            ));
        }
        assert!(csv_t2.len() > 2048);
        let origin_t2 = Origin {
            command: "export-csv --large".into(),
            label: "export-csv".into(),
            note: String::new(),
            outline: None,
        };
        let rec_t2 = record_cut(
            &ws,
            &args,
            csv_t2.as_bytes(),
            0,
            1536,
            "csv-default-t2",
            (&origin_t2, &[], false),
        )
        .unwrap();
        let shown_t2 = String::from_utf8(rec_t2.previews[0].1.clone()).unwrap();
        assert_eq!(rec_t2.run.replaced.as_deref(), Some("stdout"));
        assert!(shown_t2.len() <= 1536, "len={}: {shown_t2}", shown_t2.len());
        assert!(shown_t2.contains("[CSV 200 rows"), "{shown_t2}");
        assert!(shown_t2.contains("[stdout:"), "{shown_t2}");

        // 3. Non-CSV prose fails closed untouched.
        let prose = "The quick brown fox jumps over the lazy dog, and then rests.\n".repeat(12);
        let origin_prose = Origin {
            command: "emit-prose".into(),
            label: "emit-prose".into(),
            note: String::new(),
            outline: None,
        };
        let rec_prose = record_cut(
            &ws,
            &[OsString::from("emit-prose")],
            prose.as_bytes(),
            0,
            4096,
            "csv-default-prose",
            (&origin_prose, &[], false),
        )
        .unwrap();
        assert_eq!(rec_prose.run.replaced, None);
    }

    #[cfg(unix)]
    #[test]
    fn task_runners_auto_detect_lint_and_test_reports_and_fail_closed_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());

        // `just` and `task` stay unrouted in hooks while still recognized by capture's task runner fallback.
        assert!(!justless_shell::known::routes(&["just", "lint"]));
        assert!(!justless_shell::known::routes(&["task", "test"]));
        assert_eq!(justless_shell::filters::profile(&["just", "lint"]), None);
        assert_eq!(justless_shell::filters::profile(&["task", "test"]), None);
        assert_eq!(
            task_runner_kind(&["just", "lint"]),
            Some(TaskRunnerKind::LintOnly)
        );
        assert_eq!(
            task_runner_kind(&["task", "test"]),
            Some(TaskRunnerKind::TestOrLint)
        );

        // 1. `pnpm lint` auto-detects ESLint findings and groups them by rule.
        let mut eslint_out = String::from("\n/repo/src/a.ts\n");
        for i in 1..=20 {
            eslint_out.push_str(&format!(
                "  {i}:5  error  'x{i}' is assigned a value but never used  @typescript-eslint/no-unused-vars\n"
            ));
        }
        eslint_out.push_str("\n✖ 20 problems (20 errors, 0 warnings)\n");
        let rec_lint = record_cut(
            &ws,
            &[OsString::from("pnpm"), OsString::from("lint")],
            eslint_out.as_bytes(),
            1,
            4096,
            "task-lint",
            (
                &Origin {
                    command: "pnpm lint".into(),
                    label: "pnpm lint".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(
            rec_lint.report,
            "pnpm lint must produce grouped lint report"
        );
        let lint_shown = std::str::from_utf8(&rec_lint.previews[0].1).unwrap();
        assert!(lint_shown.len() < eslint_out.len(), "{lint_shown}");
        assert!(
            lint_shown.contains("@typescript-eslint/no-unused-vars ×20"),
            "{lint_shown}"
        );
        assert!(lint_shown.contains("[stdout:"), "{lint_shown}");

        // 2. `npm run typecheck` auto-detects `tsc` diagnostics and groups them by TS code.
        let mut tsc_out = String::from("\n> app@1.0.0 typecheck\n> tsc --noEmit\n\n");
        for i in 1..=18 {
            tsc_out.push_str(&format!(
                "src/mod_{i:02}.ts({i},5): error TS2322: Type 'string' is not assignable to type 'number'.\n"
            ));
        }
        let rec_tsc = record_cut(
            &ws,
            &[
                OsString::from("npm"),
                OsString::from("run"),
                OsString::from("typecheck"),
            ],
            tsc_out.as_bytes(),
            2,
            4096,
            "task-tsc",
            (
                &Origin {
                    command: "npm run typecheck".into(),
                    label: "npm run typecheck".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(rec_tsc.report, "npm run typecheck must group tsc findings");
        let tsc_shown = std::str::from_utf8(&rec_tsc.previews[0].1).unwrap();
        assert!(tsc_shown.len() < tsc_out.len(), "{tsc_shown}");
        assert!(tsc_shown.contains("TS2322 ×18"), "{tsc_shown}");

        // 3. `turbo run test` auto-detects Vitest output into a structured test report.
        let mut vitest_out =
            String::from("• Packages in scope: @acme/web\n• Running test in 1 packages\n\n");
        for i in 1..=35 {
            vitest_out.push_str(&format!(" ✓ src/mod_{i:02}.test.ts (4 tests) 10ms\n"));
        }
        vitest_out.push_str(concat!(
            " ❯ src/checkout.test.ts (2 tests | 1 failed) 15ms\n",
            "   × applies coupon discount 4ms\n",
            "\n",
            " FAIL  src/checkout.test.ts > applies coupon discount\n",
            "AssertionError: expected 100 to be 80\n",
            " ❯ src/checkout.test.ts:24:17\n",
            "\n",
            " Test Files  1 failed | 35 passed (36)\n",
            "      Tests  1 failed | 141 passed (142)\n",
            "   Duration  1.84s\n",
        ));
        let rec_turbo = record_cut(
            &ws,
            &[
                OsString::from("turbo"),
                OsString::from("run"),
                OsString::from("test"),
            ],
            vitest_out.as_bytes(),
            1,
            4096,
            "task-turbo-test",
            (
                &Origin {
                    command: "turbo run test".into(),
                    label: "turbo run".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(
            rec_turbo.report,
            "turbo run test must compact Vitest report"
        );
        let turbo_shown = std::str::from_utf8(&rec_turbo.previews[0].1).unwrap();
        assert!(turbo_shown.len() < vitest_out.len(), "{turbo_shown}");
        assert!(
            turbo_shown.contains("applies coupon discount"),
            "{turbo_shown}"
        );
        assert!(
            turbo_shown.contains("Test Files  1 failed | 35 passed (36)"),
            "{turbo_shown}"
        );
        assert!(turbo_shown.contains("[stdout:"), "{turbo_shown}");

        // 4. `nx test` running pytest auto-detects polyglot pytest output.
        let mut pytest_out = String::from(
            "============================= test session starts ==============================\n",
        );
        for i in 1..=40 {
            pytest_out.push_str(&format!("tests/test_api.py::test_endpoint_{i:02} PASSED\n"));
        }
        pytest_out.push_str(concat!(
            "tests/test_billing.py::test_charge FAILED\n",
            "=================================== FAILURES ===================================\n",
            "_________________________________ test_charge __________________________________\n",
            "tests/test_billing.py:18: AssertionError: assert 500 == 200\n",
            "=========================== short test summary info ============================\n",
            "FAILED tests/test_billing.py::test_charge - AssertionError: assert 500 == 200\n",
            "========================= 1 failed, 40 passed in 0.42s =========================\n",
        ));
        let rec_nx = record_cut(
            &ws,
            &[
                OsString::from("nx"),
                OsString::from("test"),
                OsString::from("api"),
            ],
            pytest_out.as_bytes(),
            1,
            4096,
            "task-nx-pytest",
            (
                &Origin {
                    command: "nx test api".into(),
                    label: "nx test".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(rec_nx.report, "nx test must compact pytest report");
        let nx_shown = std::str::from_utf8(&rec_nx.previews[0].1).unwrap();
        assert!(nx_shown.len() < pytest_out.len(), "{nx_shown}");
        assert!(nx_shown.contains("test_charge"), "{nx_shown}");
        assert!(nx_shown.contains("[stdout:"), "{nx_shown}");

        // 4b. `npm run test:unit` routes through Profile::JsTests -> structured Jest report.
        let mut jest_out = String::new();
        for i in 1..=30 {
            jest_out.push_str(&format!("PASS src/unit_{i:02}.test.ts\n"));
        }
        jest_out.push_str(
            "\nTest Suites: 30 passed, 30 total\nTests:       90 passed, 90 total\nSnapshots:   0 total\nTime:        1.12 s\n",
        );
        let rec_unit = record_cut(
            &ws,
            &[
                OsString::from("npm"),
                OsString::from("run"),
                OsString::from("test:unit"),
            ],
            jest_out.as_bytes(),
            0,
            4096,
            "task-npm-test-unit",
            (
                &Origin {
                    command: "npm run test:unit".into(),
                    label: "npm run".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(
            rec_unit.report,
            "npm run test:unit must compact Jest report"
        );
        let unit_shown = std::str::from_utf8(&rec_unit.previews[0].1).unwrap();
        assert!(unit_shown.len() < jest_out.len(), "{unit_shown}");
        assert!(
            unit_shown.contains("Test Suites: 30 passed, 30 total"),
            "{unit_shown}"
        );

        // 5. Unrecognized output from a task runner fails closed untouched.
        let plain = "Running custom build step...\nWrote dist/bundle.js\nDone in 0.4s\n";
        let rec_plain = record_cut(
            &ws,
            &[OsString::from("pnpm"), OsString::from("build")],
            plain.as_bytes(),
            0,
            4096,
            "task-plain",
            (
                &Origin {
                    command: "pnpm build".into(),
                    label: "pnpm build".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(!rec_plain.report);
        assert_eq!(rec_plain.previews[0].1, plain.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn custom_filters_enforce_exit_code_outcomes_and_never_mask_failures_with_on_empty() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        fs::write(
            ws.root.join(".justless.toml"),
            r#"
[[filters]]
command = ["mytool"]
omit = "^DEBUG "
on_empty = "all green"

[filters.on_success]
head = 2

[filters.on_failure]
tail = 2
"#,
        )
        .unwrap();

        let args = vec![
            OsString::from("uv"),
            OsString::from("run"),
            OsString::from("mytool"),
        ];

        // 1. Exit 0 with only omitted lines emits base `on_empty`.
        let only_debug = "DEBUG step 1\nDEBUG step 2\nDEBUG step 3\nDEBUG step 4\n";
        let ok_empty = record_cut(
            &ws,
            &args,
            only_debug.as_bytes(),
            0,
            4096,
            "filter-ok-empty",
            (
                &Origin {
                    command: "uv run mytool".into(),
                    label: "uv run".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert_eq!(
            std::str::from_utf8(&ok_empty.previews[0].1).unwrap(),
            "all green\n"
        );

        // 2. Exit 1 with only omitted lines suppresses base `on_empty` and shows raw output.
        let fail_empty = record_cut(
            &ws,
            &args,
            only_debug.as_bytes(),
            1,
            4096,
            "filter-fail-empty",
            (
                &Origin {
                    command: "uv run mytool".into(),
                    label: "uv run".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        let fail_empty_text = std::str::from_utf8(&fail_empty.previews[0].1).unwrap();
        assert!(
            !fail_empty_text.contains("all green"),
            "nonzero exit must never emit base on_empty:\n{fail_empty_text}"
        );
        assert!(
            fail_empty_text.contains("DEBUG step 1"),
            "failing output must stay visible:\n{fail_empty_text}"
        );

        // 3. Exit 0 vs exit 1 applies `on_success.head` vs `on_failure.tail`.
        let mut many_lines = String::new();
        for i in 1..=12 {
            many_lines.push_str(&format!(
                "payload line {i:02} with plenty of context text\n"
            ));
        }
        let ok_head = record_cut(
            &ws,
            &args,
            many_lines.as_bytes(),
            0,
            4096,
            "filter-ok-head",
            (
                &Origin {
                    command: "uv run mytool".into(),
                    label: "uv run".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        let ok_head_text = std::str::from_utf8(&ok_head.previews[0].1).unwrap();
        assert!(
            ok_head_text.contains("payload line 01") && ok_head_text.contains("payload line 02"),
            "{ok_head_text}"
        );
        assert!(!ok_head_text.contains("payload line 12"), "{ok_head_text}");
        assert!(
            ok_head_text.contains("[… 10 more lines omitted …]"),
            "{ok_head_text}"
        );

        let fail_tail = record_cut(
            &ws,
            &args,
            many_lines.as_bytes(),
            1,
            4096,
            "filter-fail-tail",
            (
                &Origin {
                    command: "uv run mytool".into(),
                    label: "uv run".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        let fail_tail_text = std::str::from_utf8(&fail_tail.previews[0].1).unwrap();
        assert!(
            fail_tail_text.contains("payload line 11")
                && fail_tail_text.contains("payload line 12"),
            "{fail_tail_text}"
        );
        assert!(
            !fail_tail_text.contains("payload line 01"),
            "{fail_tail_text}"
        );
        assert!(
            fail_tail_text.contains("[… 10 earlier lines omitted …]"),
            "{fail_tail_text}"
        );
    }

    /// Pruning read the record of each recent run without a lock, which blocked
    /// every `justless run` for good when that record was a named pipe.
    #[cfg(unix)]
    #[test]
    fn prune_skips_a_run_record_that_is_a_named_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let record = ws.state.join("runs/run-fifo/record.json");
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        let made = Command::new("mkfifo").arg(&record).status().unwrap();
        assert!(made.success());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(prune(&ws, "run-current", 0, 0));
        });
        let pruned = receiver.recv_timeout(std::time::Duration::from_secs(30));
        if pruned.is_err() {
            // A writer releases the blocked open, so the thread ends.
            drop(fs::OpenOptions::new().write(true).open(&record));
            panic!("prune blocked on a named pipe");
        }
    }

    #[test]
    fn prune_after_run_evicts_steady_state_in_o1_and_respects_baselines_and_invariants() {
        use std::time::SystemTime;

        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        ws.prepare_state().unwrap();
        let runs = ws.state.join("runs");
        let baselines = ws.state.join("baselines");
        fs::create_dir_all(&runs).unwrap();
        fs::create_dir_all(&baselines).unwrap();

        let max_runs = 20usize;
        let max_bytes = 2 * 1024 * 1024u64;
        let make_run = |idx: usize, payload_len: usize| -> String {
            let id = format!("run-{idx:04}");
            let dir = runs.join(&id);
            fs::create_dir_all(&dir).unwrap();
            let rec = dir.join("record.json");
            fs::write(&rec, format!(r#"{{"id":"{id}","status":0}}"#)).unwrap();
            fs::write(dir.join("stdout"), vec![b'a'; payload_len]).unwrap();
            // Space mtimes distinctly (oldest first) using filetime via touch-like order:
            // use File::set_modified (std in Rust 1.75+) for deterministic oldest ordering.
            let stamp =
                SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + idx as u64);
            File::options()
                .write(true)
                .open(&rec)
                .unwrap()
                .set_modified(stamp)
                .unwrap();
            id
        };

        // Populate exactly `max_runs` runs, marking run-0001 as a baseline so it
        // must never be queued or evicted before unreferenced runs.
        for i in 1..=max_runs {
            make_run(i, 1024);
        }
        fs::write(baselines.join("b1"), "run-0001\n").unwrap();

        // Seed PruneState with a full audit.
        assert_eq!(prune(&ws, "run-0020", max_runs, max_bytes), 0);
        let state = load_prune_state(&ws).expect("prune state saved");
        assert_eq!(state.known_dirs, max_runs);
        assert_eq!(state.runs_since_audit, 0);
        // run-0001 (baseline) and run-0020 (current) must not be in the queue;
        // oldest removable at the back of `oldest` must be run-0002.
        assert!(!state.oldest.iter().any(|(id, _)| id == "run-0001"));
        assert!(!state.oldest.iter().any(|(id, _)| id == "run-0020"));
        assert_eq!(state.oldest.last().unwrap().0, "run-0002");

        // 1. Steady-state 1-for-1 eviction: adding 1 run hits `max_runs + 1`,
        //    evicts run-0002 via the O(1) fast path (runs_since_audit -> 1), and
        //    preserves baseline run-0001.
        let r21 = make_run(21, 1024);
        assert_eq!(
            prune_after_run(&ws, &r21, 1024, false, max_runs, max_bytes),
            1
        );
        assert!(!runs.join("run-0002").exists());
        assert!(runs.join("run-0001").exists());
        let state = load_prune_state(&ws).unwrap();
        assert_eq!(state.runs_since_audit, 1);
        assert_eq!(state.known_dirs, max_runs);
        assert_eq!(state.oldest.last().unwrap().0, "run-0003");

        // 2. If the next queued candidate is now in-flight (unfinished recent
        //    record), fast eviction refuses to delete it and falls back to full
        //    `prune()` (which resets `runs_since_audit` to 0 and protects it).
        let now_stamp = SystemTime::now();
        let rec3 = runs.join("run-0003/record.json");
        fs::write(&rec3, r#"{"id":"run-0003","unfinished":true}"#).unwrap();
        File::options()
            .write(true)
            .open(&rec3)
            .unwrap()
            .set_modified(now_stamp)
            .unwrap();
        let r22 = make_run(22, 1024);
        // With 1 in-flight run + 20 finished runs, fast eviction refuses to
        // delete `run-0003` and falls back to full `prune()`, which protects
        // `run-0003`, keeps the 20 finished runs, and records `in_flight = true`.
        assert_eq!(
            prune_after_run(&ws, &r22, 1024, false, max_runs, max_bytes),
            0
        );
        assert!(runs.join("run-0003").exists(), "in-flight run must be kept");
        let state = load_prune_state(&ws).unwrap();
        assert_eq!(state.runs_since_audit, 0);
        assert!(state.in_flight);

        // Finish run-0003 and re-audit so all 21 are finished (1 evicted -> 20 kept).
        fs::write(&rec3, r#"{"id":"run-0003","status":0}"#).unwrap();
        File::options()
            .write(true)
            .open(&rec3)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_003))
            .unwrap();
        assert_eq!(prune(&ws, &r22, max_runs, max_bytes), 1);
        assert!(!runs.join("run-0003").exists());

        // 3. Audit interval trigger: when `runs_since_audit == PRUNE_AUDIT_INTERVAL`,
        //    `prune_after_run` falls back to full `prune()` and resets to 0.
        let mut st = load_prune_state(&ws).unwrap();
        st.runs_since_audit = PRUNE_AUDIT_INTERVAL;
        save_prune_state(&ws, &st);
        let r23 = make_run(23, 1024);
        assert_eq!(
            prune_after_run(&ws, &r23, 1024, false, max_runs, max_bytes),
            1
        );
        let st = load_prune_state(&ws).unwrap();
        assert_eq!(st.runs_since_audit, 0);
        assert_eq!(st.known_dirs, max_runs);

        // 4. Empty queue trigger: falls back to full `prune()` and refills queue.
        let mut st = load_prune_state(&ws).unwrap();
        st.oldest.clear();
        st.runs_since_audit = 5;
        save_prune_state(&ws, &st);
        let r24 = make_run(24, 1024);
        assert_eq!(
            prune_after_run(&ws, &r24, 1024, false, max_runs, max_bytes),
            1
        );
        let st = load_prune_state(&ws).unwrap();
        assert_eq!(st.runs_since_audit, 0);
        assert!(!st.oldest.is_empty());

        // 5. Exceeding `max_bytes` forces full `prune()` so byte cap always holds.
        let r25 = make_run(25, 1_500_000);
        let removed = prune_after_run(&ws, &r25, 1_500_000, false, max_runs, 1_510_000);
        assert!(removed >= 1);
        let st = load_prune_state(&ws).unwrap();
        assert_eq!(st.runs_since_audit, 0);
        assert!(st.upper_bytes <= 1_510_000);
        assert!(st.known_dirs <= max_runs);
    }

    #[test]
    fn replay_lines_preserves_exact_bytes_across_binary_cr_no_lf_and_huge_lines() {
        let huge = format!("{}END_HUGE\n", "x".repeat(300_000));
        let mut payload = Vec::new();
        payload.extend_from_slice(huge.as_bytes());
        payload.extend_from_slice(b"line2\0with\xff\xfe\r\n");
        payload.extend_from_slice(b"step 1\rstep 2\rfinal\n");
        payload.extend_from_slice(b"last-line-no-newline\0");

        let slice = |from: usize, to: usize| -> (Vec<u8>, Option<u8>, u64) {
            let mut out = Vec::new();
            let mut reader = BufReader::with_capacity(4096, &payload[..]);
            let (last, printed) = replay_lines(&mut reader, &mut out, from, to).unwrap();
            (out, last, printed)
        };

        let (out, last, printed) = slice(1, 1);
        assert_eq!(out, huge.as_bytes());
        assert_eq!(last, Some(b'\n'));
        assert_eq!(printed, huge.len() as u64);

        let (out, last, printed) = slice(2, 3);
        assert_eq!(out, b"line2\0with\xff\xfe\r\nstep 1\rstep 2\rfinal\n");
        assert_eq!(last, Some(b'\n'));
        assert_eq!(printed, out.len() as u64);

        let (out, last, printed) = slice(4, usize::MAX);
        assert_eq!(out, b"last-line-no-newline\0");
        assert_eq!(last, Some(0));
        assert_eq!(printed, 21);

        let (out, last, printed) = slice(99, 100);
        assert!(out.is_empty());
        assert_eq!((last, printed), (None, 0));
    }

    #[test]
    fn matches_and_capture_harden_ansi_cr_long_utf8_nul_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let ws = Workspace {
            root: root.clone(),
            cwd: root.clone(),
            state: root.join(".justless"),
            origin: root,
        };
        fs::create_dir_all(ws.root.join("src")).unwrap();
        fs::write(ws.root.join("src/lib.rs"), "pub fn run() {}\n").unwrap();

        // 1. Carriage-return progress overwrites before failures, warnings, and source locations.
        let cr_error = "Downloading 10%\rDownloading 90%\rerror: failed to fetch manifest";
        assert_eq!(failure_tier(cr_error), Some(Tier::Failure));
        assert_eq!(
            parse_source_line("Building 50%\rsrc/lib.rs:1:5: error: mismatched types\r\n"),
            Some(("src/lib.rs", 1))
        );
        let mut locs = Locations::default();
        let loc = source_location(
            &ws,
            &mut locs,
            "Building 50%\rsrc/lib.rs:1:5: error: mismatched types\n",
        )
        .expect("resolved location after CR");
        assert_eq!((loc.file.as_str(), loc.start), ("src/lib.rs", 1));

        // 2. Excerpt::push and Excerpt::push_end never chop `[redacted:...]` markers.
        let marker = "[redacted:github-token:01ab]";
        let line = format!("{} {marker} {}\n", "a".repeat(30), "b".repeat(40));
        for limit in 35..85 {
            let mut head = Excerpt::new(limit);
            head.push(&line);
            assert!(
                !head.text.contains("[redac") || head.text.contains(marker),
                "head Excerpt chopped marker at limit {limit}: {:?}",
                head.text
            );
            let mut tail = Excerpt::new(limit);
            tail.push_end(&line, true);
            assert!(
                !tail.text.contains("github-token:") || tail.text.contains(marker),
                "tail Excerpt chopped marker at limit {limit}: {:?}",
                tail.text
            );
        }

        // 3. `matches()` across huge (> 256 KiB) UTF-8 + ANSI lines, `\r` overwrites,
        //    NUL/binary bytes, and secret redaction preserves exact 1-based line numbers.
        let run_dir = ws.state.join("runs/run-edgecase01");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("record.json"),
            r#"{"id":"run-edgecase01","status":1,"raw_bytes":0,"preview_bytes":0,"diagnostics":[],"source_digests":{}}"#,
        )
        .unwrap();

        let token = format!("{}{}", "gh", "p_") + "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8";
        let mut stream_bytes = Vec::new();
        // Line 1: > 262 KiB UTF-8 line with ANSI color right at the boundary + target near the end.
        let pad_utf8 = "日本🚀".repeat(29_500); // ~295 KB (> SCAN_LINE_LIMIT = 262,144)
        stream_bytes.extend_from_slice(pad_utf8.as_bytes());
        stream_bytes.extend_from_slice(b"\x1b[31mBOUNDARY_NEEDLE_L1\x1b[0m tail\n");
        // Line 2: bare `\r` carriage-return progress frames before an error.
        stream_bytes
            .extend_from_slice(b"Downloading 10%\rDownloading 50%\rerror: CR_NEEDLE_L2 failed\r\n");
        // Line 3: binary/NUL bytes around a needle.
        stream_bytes.extend_from_slice(b"bin\0\xff\xfe prefix NUL_NEEDLE_L3 \0suffix\n");
        // Line 4: secret token that must be redacted before search matching.
        stream_bytes.extend_from_slice(format!("export TOKEN={token} SECRET_LINE_L4\n").as_bytes());
        fs::write(run_dir.join("stdout"), &stream_bytes).unwrap();
        fs::write(run_dir.join("stderr"), b"").unwrap();

        // Line 1 found past SCAN_LINE_LIMIT with exact line number 1 and clean ANSI stripping.
        let f1 = Found::scan(&run_dir, &[Stdout], "BOUNDARY_NEEDLE_L1", true, 10).unwrap();
        let c1 = f1.choose(10);
        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0].1, 1);
        assert!(c1[0].2.contains("BOUNDARY_NEEDLE_L1") && !c1[0].2.contains('\x1b'));

        // Line 2 matches both the final frame (without raw `\r`) and an earlier frame.
        let f2 = Found::scan(&run_dir, &[Stdout], "CR_NEEDLE_L2", true, 10).unwrap();
        let c2 = f2.choose(10);
        assert_eq!(c2, vec![(Stdout, 2, "error: CR_NEEDLE_L2 failed")]);
        let f2_early = Found::scan(&run_dir, &[Stdout], "Downloading 10%", true, 10).unwrap();
        assert_eq!(f2_early.choose(10), vec![(Stdout, 2, "Downloading 10%")]);

        // Line 3 with NUL and invalid UTF-8 keeps exact line number 3 and never panics.
        let f3 = Found::scan(&run_dir, &[Stdout], "NUL_NEEDLE_L3", true, 10).unwrap();
        assert_eq!(f3.choose(10).len(), 1);
        assert_eq!(f3.choose(10)[0].1, 3);

        // Line 4 redacts the token before matching: searching raw token finds nothing;
        // searching line label shows the redacted marker at line 4.
        let f4_raw = Found::scan(&run_dir, &[Stdout], &token, true, 10).unwrap();
        assert_eq!(f4_raw.total(), 0);
        let f4_red = Found::scan(&run_dir, &[Stdout], "SECRET_LINE_L4", true, 10).unwrap();
        let c4 = f4_red.choose(10);
        assert_eq!(c4.len(), 1);
        assert_eq!(c4[0].1, 4);
        assert!(c4[0].2.contains("[redacted:github-token") && !c4[0].2.contains(&token));

        // 4. Recording a stream containing huge (>262 KiB) minified UTF-8, CR errors,
        //    and NUL/binary bytes never panics, keeps archive exact, and avoids U+FFFD
        //    at the start of a valid UTF-8 minified tail.
        let huge_utf8 = format!("{}FINAL_TOKEN\n", "あいうえお".repeat(20_000)); // 300 KB
        let origin = Origin {
            command: "emit-edge".into(),
            label: "emit-edge".into(),
            note: String::new(),
            outline: None,
        };
        let rec = record_cut(
            &ws,
            &[OsString::from("emit-edge")],
            huge_utf8.as_bytes(),
            0,
            1024,
            "edge-huge-utf8",
            (&origin, &[], false),
        )
        .unwrap();
        let shown = String::from_utf8(rec.previews[0].1.clone()).unwrap();
        assert!(shown.contains("FINAL_TOKEN"), "{shown}");
        assert!(
            !shown.contains('\u{FFFD}'),
            "valid UTF-8 minified tail must not contain replacement char:\n{shown}"
        );
        let archived = fs::read(ws.state.join("runs").join(&rec.run.id).join("stdout")).unwrap();
        assert_eq!(archived, huge_utf8.as_bytes());
    }

    #[test]
    fn wave27_28_29_views_wire_through_capture_with_redaction_before_compaction_and_exact_recall() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let secret = format!("{}{}", "gh", "p_") + "R1s2T3u4V5w6X7y8Z9a0B1c2D3e4F5g6H7i8";

        // 1. `pip-audit` (Wave 28-6 cli_views) with redaction BEFORE compaction + exact archive recall
        let mut pip_raw = String::from(
            "Name            Version  ID                  Fix Versions  Aliases        Description\n\
             --------------  -------  ------------------  ------------  -------------  ------------------------------------------------------------------\n",
        );
        for i in 1..=25 {
            let _ = writeln!(
                pip_raw,
                "low-pkg-{i:02}      1.0.{i:<3}  PYSEC-2025-{i:04}     1.0.{:<8}  CVE-2025-{i:04}  Minor issue in package {i} with verbose remediation guidance text",
                i + 1
            );
        }
        let _ = writeln!(
            pip_raw,
            "cryptography    41.0.1   GHSA-xxxx-yyyy-9999 42.0.5        CVE-2024-9999  Critical remote auth bypass when token={secret} is reused"
        );
        let pip_rec = record_cut(
            &ws,
            &[
                OsString::from("pip-audit"),
                OsString::from("--desc"),
                OsString::from("--aliases"),
            ],
            pip_raw.as_bytes(),
            1,
            1536,
            "w31-pip-audit",
            (
                &Origin {
                    command: "pip-audit --desc --aliases".into(),
                    label: "pip-audit".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(pip_rec.report, "pip-audit must compact via cli_views");
        let pip_view = String::from_utf8(pip_rec.previews[0].1.clone()).unwrap();
        assert!(
            pip_view.len() <= 1536 && pip_view.len() < pip_raw.len(),
            "{pip_view}"
        );
        assert!(pip_view.contains("cryptography"), "{pip_view}");
        assert!(pip_view.contains("[stdout:"), "{pip_view}");
        assert!(!pip_view.contains(&secret), "secret leaked:\n{pip_view}");
        assert!(
            pip_view.contains("[redacted:github-token:")
                || pip_view.contains("[redacted:github-token]"),
            "{pip_view}"
        );
        assert_eq!(
            fs::read(ws.state.join("runs").join(&pip_rec.run.id).join("stdout")).unwrap(),
            pip_raw.as_bytes()
        );

        // 2. `bundle-audit` / `bundle audit` (Wave 28-6 cli_views) with redaction BEFORE compaction
        let mut ba_raw = String::new();
        for i in 1..=18 {
            let _ = write!(
                ba_raw,
                "Name: gem-low-{i:02}\nVersion: 1.0.{i}\nCVE: CVE-2025-{i:04}\nCriticality: Low\nURL: https://nvd.nist.gov/vuln/detail/CVE-2025-{i:04}\nTitle: Minor warning in gem {i} during parsing\nSolution: upgrade to >= 1.0.{}\n\n",
                i + 1
            );
        }
        let _ = write!(
            ba_raw,
            "Name: actionpack\nVersion: 7.0.4\nCVE: CVE-2024-55555\nCriticality: Critical\nURL: https://nvd.nist.gov/vuln/detail/CVE-2024-55555\nTitle: Critical XSS leaking token={secret}\nSolution: upgrade to ~> 7.0.8\n\nVulnerabilities found!\n"
        );
        let ba_rec = record_cut(
            &ws,
            &[OsString::from("bundle"), OsString::from("audit")],
            ba_raw.as_bytes(),
            1,
            1024,
            "w31-bundle-audit",
            (
                &Origin {
                    command: "bundle audit".into(),
                    label: "bundle audit".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(ba_rec.report, "bundle audit must compact via cli_views");
        let ba_view = String::from_utf8(ba_rec.previews[0].1.clone()).unwrap();
        assert!(
            ba_view.len() <= 1024 && ba_view.len() < ba_raw.len(),
            "{ba_view}"
        );
        assert!(ba_view.contains("actionpack"), "{ba_view}");
        assert!(ba_view.contains("[stdout:"), "{ba_view}");
        assert!(!ba_view.contains(&secret), "secret leaked:\n{ba_view}");
        assert!(
            ba_view.contains("[redacted:github-token:")
                || ba_view.contains("[redacted:github-token]"),
            "{ba_view}"
        );
        assert_eq!(
            fs::read(ws.state.join("runs").join(&ba_rec.run.id).join("stdout")).unwrap(),
            ba_raw.as_bytes()
        );

        // 3. `terraform validate` / `tofu validate` (Wave 27-7 cloud_views) on stdout AND stderr!
        let mut tf_raw = String::new();
        for i in 1..=14 {
            let _ = write!(
                tf_raw,
                "╷\n│ Error: Missing required argument\n│ \n│   on main.tf line {}, in resource \"aws_instance\" \"web_{i}\":\n│   {}: resource \"aws_instance\" \"web_{i}\" {{\n│ \n│ The argument \"ami\" is required, but no definition was found. ref={secret}\n╵\n",
                i * 10,
                i * 10
            );
        }
        let tf_rec = record_cut(
            &ws,
            &[OsString::from("tofu"), OsString::from("validate")],
            tf_raw.as_bytes(),
            1,
            1024,
            "w31-tofu-validate",
            (
                &Origin {
                    command: "tofu validate".into(),
                    label: "tofu validate".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(tf_rec.report, "tofu validate must compact via cloud_views");
        let tf_view = String::from_utf8(tf_rec.previews[0].1.clone()).unwrap();
        assert!(tf_view.starts_with("tofu validate:"), "{tf_view}");
        assert!(
            tf_view.contains("Missing required argument ×14"),
            "{tf_view}"
        );
        assert!(tf_view.contains("[stdout:"), "{tf_view}");
        assert!(!tf_view.contains(&secret), "secret leaked:\n{tf_view}");
        assert!(
            tf_view.contains("[redacted:github-token:")
                || tf_view.contains("[redacted:github-token]"),
            "{tf_view}"
        );

        // 4. `kubectl rollout history` & `aws ec2 describe-instances` (Wave 27-7 cloud_views)
        let mut rollout_raw = String::from("deployment.apps/api\nREVISION  CHANGE-CAUSE\n");
        for i in 1..=50 {
            if i == 50 {
                let _ = writeln!(rollout_raw, "{i}        deploy sha-abc123 token={secret}");
            } else {
                let _ = writeln!(rollout_raw, "{i}        <none>");
            }
        }
        let rollout_rec = record_cut(
            &ws,
            &[
                OsString::from("kubectl"),
                OsString::from("rollout"),
                OsString::from("history"),
                OsString::from("deploy/api"),
            ],
            rollout_raw.as_bytes(),
            0,
            1024,
            "w31-rollout-history",
            (
                &Origin {
                    command: "kubectl rollout history deploy/api".into(),
                    label: "kubectl rollout".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(rollout_rec.report);
        let rollout_view = String::from_utf8(rollout_rec.previews[0].1.clone()).unwrap();
        assert!(
            rollout_view.contains("kubectl rollout history: deployment.apps/api (50 revisions"),
            "{rollout_view}"
        );
        assert!(!rollout_view.contains(&secret), "{rollout_view}");
        assert!(
            rollout_view.contains("[redacted:github-token:")
                || rollout_view.contains("[redacted:github-token]"),
            "{rollout_view}"
        );

        let mut ec2_raw = String::new();
        for i in 1..=35 {
            let id = format!("i-{i:017x}");
            let state = if i == 35 { "stopped" } else { "running" };
            let _ = writeln!(
                ec2_raw,
                "INSTANCES\t0\t{id}\tm6i.large\t10.0.1.{i}\t2026-12-27T00:00:00Z"
            );
            let _ = writeln!(ec2_raw, "STATE\t16\t{state}");
            let _ = writeln!(ec2_raw, "TAGS\tName\tweb-{i:02}");
        }
        let ec2_rec = record_cut(
            &ws,
            &[
                OsString::from("aws"),
                OsString::from("ec2"),
                OsString::from("describe-instances"),
                OsString::from("--output"),
                OsString::from("text"),
            ],
            ec2_raw.as_bytes(),
            0,
            1536,
            "w31-ec2",
            (
                &Origin {
                    command: "aws ec2 describe-instances --output text".into(),
                    label: "aws ec2".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(ec2_rec.report);
        let ec2_view = String::from_utf8(ec2_rec.previews[0].1.clone()).unwrap();
        assert!(
            ec2_view.contains("aws ec2 describe-instances: 35 instance(s)"),
            "{ec2_view}"
        );
        assert!(ec2_view.contains("stopped"), "{ec2_view}");
        assert_eq!(
            fs::read(ws.state.join("runs").join(&ec2_rec.run.id).join("stdout")).unwrap(),
            ec2_raw.as_bytes()
        );

        // 5. Wave 29-3 `logview` (tracing + uvicorn + OTel JSON) via `kubectl logs` + secret redaction
        let mut logs_raw = String::new();
        for i in 1..=50 {
            let _ = writeln!(
                logs_raw,
                "2026-12-27T10:00:{:02}.{i:06}Z  INFO orders_svc::http: handled GET /api/orders/{i} status=200",
                i % 60
            );
            let _ = writeln!(
                logs_raw,
                "INFO:     127.0.0.1:{} - \"GET /health HTTP/1.1\" 200 OK",
                50000 + i
            );
        }
        let _ = writeln!(
            logs_raw,
            r#"{{"timeUnixNano":"1766829645000000000","severityText":"ERROR","severityNumber":17,"body":{{"stringValue":"exporter failed auth={secret}"}},"resource":{{"service.name":"otel-ingest"}}}}"#
        );
        let log_rec = record_cut(
            &ws,
            &[
                OsString::from("kubectl"),
                OsString::from("logs"),
                OsString::from("deploy/api"),
            ],
            logs_raw.as_bytes(),
            0,
            2048,
            "w31-wave29-logs",
            (
                &Origin {
                    command: "kubectl logs deploy/api".into(),
                    label: "kubectl logs".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        assert!(log_rec.report);
        let log_view = String::from_utf8(log_rec.previews[0].1.clone()).unwrap();
        assert!(log_view.contains("exporter failed"), "{log_view}");
        assert!(log_view.contains("×50"), "{log_view}");
        assert!(!log_view.contains(&secret), "{log_view}");
        assert!(
            log_view.contains("[redacted:github-token:")
                || log_view.contains("[redacted:github-token]"),
            "{log_view}"
        );

        // 6. Wave 29-3 Swift/Apple & ASan backtraces in clipped `[diagnostics]`
        let mut asan_clip = String::new();
        for i in 1..=60 {
            let _ = writeln!(
                asan_clip,
                "step {i:03} build_and_run_padding_0123456789abcdefghijklmnopqrstuvwxyz"
            );
        }
        asan_clip.push_str(
            "==12345==ERROR: AddressSanitizer: heap-use-after-free on address 0x602000000010\n\
             READ of size 8 at 0x602000000010 thread T0\n\
                 #0 0x55a123456789 in OrderService::create() /workspace/src/orders.cpp:42:5\n\
                 #1 0x7f8a12345001 in std::__invoke_impl<void> (/usr/lib/x86_64-linux-gnu/libstdc++.so.6+0x12301)\n\
                 #2 0x7f8a12345002 in std::__invoke_impl<void> (/usr/lib/x86_64-linux-gnu/libstdc++.so.6+0x12302)\n\
                 #3 0x7f8a12345003 in std::__invoke_impl<void> (/usr/lib/x86_64-linux-gnu/libstdc++.so.6+0x12303)\n\
                 #4 0x7f8a12345004 in __libc_start_call_main (/lib/x86_64-linux-gnu/libc.so.6+0x29d90)\n\
                 #5 0x55a123450001 in main /workspace/src/main.cpp:18:3\n",
        );
        for i in 1..=60 {
            let _ = writeln!(
                asan_clip,
                "after {i:03} post_crash_padding_0123456789abcdefghijklmnopqrstuvwxyz"
            );
        }
        let asan_rec = record_cut(
            &ws,
            &[OsString::from("./a.out")],
            asan_clip.as_bytes(),
            1,
            2048,
            "w31-asan-diag",
            (
                &Origin {
                    command: "./a.out".into(),
                    label: "./a.out".into(),
                    note: String::new(),
                    outline: None,
                },
                &[],
                false,
            ),
        )
        .unwrap();
        let asan_view = String::from_utf8(asan_rec.previews[0].1.clone()).unwrap();
        assert!(asan_view.contains("[diagnostics]"), "{asan_view}");
        assert!(
            asan_view.contains("==12345==ERROR: AddressSanitizer: heap-use-after-free"),
            "{asan_view}"
        );
        assert!(
            asan_view.contains("runtime/dependency frames (libstdc++, libc)"),
            "{asan_view}"
        );
        assert!(
            asan_view.contains("/workspace/src/orders.cpp:42:5"),
            "{asan_view}"
        );

        // Helper test: trailing stdout->stderr tag rewrite never corrupts literal body text.
        assert_eq!(
            rewrite_trailing_stdout_tags_to_stderr(
                "terraform validate: 2 diagnostic(s) [stdout:1-20]\n  detail mentions [stdout:foo] [stdout:3-9]\n"
            ),
            "terraform validate: 2 diagnostic(s) [stderr:1-20]\n  detail mentions [stdout:foo] [stderr:3-9]\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn terraform_validate_on_stderr_and_merged_pip_audit_compact_with_exact_archive_recall() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());
        let settings = ws.settings().unwrap();
        let redactor = justless_core::redact::for_run(&ws).unwrap();
        let secret = format!("{}{}", "gh", "p_") + "T9u8V7w6X5y4Z3a2B1c0D9e8F7g6H5i4J3k2";

        // 1. Real `terraform validate` writes error boxes to stderr with empty stdout.
        let mut tf_err = String::new();
        for i in 1..=12 {
            let _ = write!(
                tf_err,
                "╷\n│ Error: Unsupported argument\n│ \n│   on infra.tf line {}, in resource \"aws_s3_bucket\" \"b_{i}\":\n│   {}:   bad_key = \"{secret}\"\n│ \n│ An argument named \"bad_key\" is not expected here.\n╵\n",
                i * 10,
                i * 10
            );
        }
        let tf_fixture = dir.path().join("tf_stderr.txt");
        fs::write(&tf_fixture, &tf_err).unwrap();
        let tf_stub = fake_script(
            dir.path(),
            "terraform",
            &format!("cat '{}' >&2\nexit 1", tf_fixture.display()),
        );
        let args = vec![OsString::from("terraform"), OsString::from("validate")];
        let words: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
        let selection =
            justless_shell::filters::Selection::for_run(&args, &settings.filters).unwrap();
        let mut archive = Archive::create(&ws, "other", "terraform validate", true).unwrap();
        let mut cmd = Command::new(&tf_stub);
        cmd.current_dir(&ws.cwd);
        let status = exit_code(
            archive
                .run(&mut cmd, settings.max_run_bytes, false)
                .unwrap()
                .unwrap(),
        );
        assert_eq!(status, 1);
        let capture = Capture {
            workspace: &ws,
            args: &args,
            words: &words,
            selection: &selection,
            max_bytes: 1024,
            explicit_budget: true,
            session: "w31-tf-stderr",
            subagent: None,
            fresh: true,
            window: false,
            hook: true,
            agent_footer: true,
            merge: false,
            merged: false,
            redactor,
            retention: (settings.max_runs, settings.max_archive_bytes),
            origin: None,
            pieces: &[],
            json_grouping: false,
            lossless_only: false,
            ends_early: false,
        };
        let ((previews, report), _footer, run) = capture
            .record(&mut archive, "other".into(), status, None)
            .unwrap();
        assert!(report, "stderr terraform validate must compact");
        assert_eq!(run.replaced.as_deref(), Some("both"));
        assert!(previews[0].1.is_empty());
        let shown_err = String::from_utf8(previews[1].1.clone()).unwrap();
        assert!(shown_err.starts_with("terraform validate:"), "{shown_err}");
        assert!(
            shown_err.contains("[stderr:"),
            "must link to stderr:\n{shown_err}"
        );
        assert!(
            !shown_err.contains("[stdout:"),
            "must not emit stdout tags:\n{shown_err}"
        );
        assert!(!shown_err.contains(&secret), "{shown_err}");
        assert_eq!(
            fs::read(ws.state.join("runs").join(&run.id).join("stderr")).unwrap(),
            tf_err.as_bytes()
        );

        // 2. Merged `pip-audit 2>&1` (`merged = true`) still compacts via `cli_views`.
        let mut pip_out = String::from(
            "Name            Version  ID                  Fix Versions  Description\n\
             --------------  -------  ------------------  ------------  ------------------------------------------------------\n",
        );
        for i in 1..=20 {
            let _ = writeln!(
                pip_out,
                "pkg-{i:02}          1.0.{i:<3}  PYSEC-2025-{i:04}     1.0.{:<8}  Long verbose advisory description for package {i}",
                i + 1
            );
        }
        let pip_fixture = dir.path().join("pip_merged.txt");
        fs::write(&pip_fixture, &pip_out).unwrap();
        let pip_stub = fake_script(
            dir.path(),
            "pip-audit",
            &format!(
                "cat '{}'\necho 'Found 20 known vulnerabilities in 20 packages' >&2\nexit 1",
                pip_fixture.display()
            ),
        );
        let pip_args = vec![OsString::from("pip-audit"), OsString::from("--desc")];
        let pip_words: Vec<&str> = pip_args.iter().map(|a| a.to_str().unwrap()).collect();
        let pip_sel =
            justless_shell::filters::Selection::for_run(&pip_args, &settings.filters).unwrap();
        let merged = justless_shell::merge::joins(true, pip_sel.profile);
        assert!(merged);
        let mut pip_archive = Archive::create(&ws, "other", "pip-audit", true).unwrap();
        let mut pip_cmd = Command::new(&pip_stub);
        pip_cmd.current_dir(&ws.cwd);
        let pip_status = exit_code(
            pip_archive
                .run(&mut pip_cmd, settings.max_run_bytes, merged)
                .unwrap()
                .unwrap(),
        );
        assert_eq!(pip_status, 1);
        let pip_cap = Capture {
            workspace: &ws,
            args: &pip_args,
            words: &pip_words,
            selection: &pip_sel,
            max_bytes: 1024,
            explicit_budget: true,
            session: "w31-pip-merged",
            subagent: None,
            fresh: true,
            window: false,
            hook: true,
            agent_footer: true,
            merge: true,
            merged,
            redactor,
            retention: (settings.max_runs, settings.max_archive_bytes),
            origin: None,
            pieces: &[],
            json_grouping: false,
            lossless_only: false,
            ends_early: false,
        };
        let ((pip_previews, pip_report), _footer, pip_run) = pip_cap
            .record(&mut pip_archive, "other".into(), pip_status, None)
            .unwrap();
        assert!(pip_report, "merged pip-audit must compact");
        assert_eq!(pip_run.replaced.as_deref(), Some("both"));
        let pip_shown = String::from_utf8(pip_previews[0].1.clone()).unwrap();
        assert!(pip_shown.contains("pip-audit:"), "{pip_shown}");
        assert!(pip_shown.contains("[stdout:"), "{pip_shown}");
    }

    #[test]
    fn wave31_8_compose_ps_helm_cloud_and_audit_wire_through_capture() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());

        let record_cmd = |cmd: &[&str], out: &str, status: i32, max_bytes: usize| {
            let args: Vec<OsString> = cmd.iter().map(OsString::from).collect();
            let joined = cmd.join(" ");
            record_cut(
                &ws,
                &args,
                out.as_bytes(),
                status,
                max_bytes,
                "w33-5-views",
                (
                    &Origin {
                        command: joined.clone(),
                        label: joined,
                        note: String::new(),
                        outline: None,
                    },
                    &[],
                    false,
                ),
            )
            .unwrap()
        };

        // 1. `podman compose ps` (`CONTAINER ID ... NAMES` format with `Profile::ComposeContainers`!)
        let mut podman_raw = String::from(
            "CONTAINER ID  IMAGE                  COMMAND           CREATED       STATUS                     PORTS      NAMES\n",
        );
        for i in 1..=12 {
            let _ = writeln!(
                podman_raw,
                "a1b2c3d4e5{i:02}  ghcr.io/acme/api:1.4   \"./api-server\"    2 hours ago   Up 2 hours (healthy)       8080/tcp   app_api_{i}"
            );
        }
        podman_raw.push_str(
            "f9e8d7c6b5a4  ghcr.io/acme/cron:1.4  \"./cron-runner\"   1 hour ago    Exited (137) 4 minutes ago            app_cron_1\n",
        );
        let podman_rec = record_cmd(&["podman", "compose", "ps", "-a"], &podman_raw, 0, 1024);
        assert!(
            podman_rec.report,
            "podman compose ps must fall through to cli_views::compose_ps"
        );
        let podman_view = String::from_utf8(podman_rec.previews[0].1.clone()).unwrap();
        assert!(
            podman_view.contains("podman compose ps: 13 containers (1 need attention, 12 healthy)"),
            "{podman_view}"
        );
        assert!(podman_view.contains("app_cron_1"), "{podman_view}");
        assert!(podman_view.contains("[stdout:14]"), "{podman_view}");

        // 2. `docker compose ps` with Compose v2 `running` status (rejected by Inventory,
        //    so capture must route through `cli_views::compose_ps`!).
        let mut compose_raw = String::from(
            "NAME                 IMAGE                  COMMAND                   SERVICE     CREATED       STATUS                       PORTS\n",
        );
        for i in 1..=10 {
            let _ = writeln!(
                compose_raw,
                "shop-edge-{i:<2}         ghcr.io/acme/edge:1.4  \"nginx -g 'daemon off;'\"  edge        3 hours ago   running                      0.0.0.0:808{i}->80/tcp"
            );
        }
        compose_raw.push_str(
            "shop-migrate-1       ghcr.io/acme/api:1.4   \"./migrate up\"            migrate     6 min ago     Exited (1) 5 minutes ago\n",
        );
        let compose_rec = record_cmd(&["docker", "compose", "ps", "-a"], &compose_raw, 0, 1024);
        assert!(compose_rec.report, "docker compose ps running must compact");
        let compose_view = String::from_utf8(compose_rec.previews[0].1.clone()).unwrap();
        assert!(
            compose_view
                .contains("docker compose ps: 11 containers (1 need attention, 10 healthy)"),
            "{compose_view}"
        );
        assert!(compose_view.contains("shop-migrate-1"), "{compose_view}");
        assert!(compose_view.contains("[stdout:12]"), "{compose_view}");

        // 3. `helm history` & `helm status` (plus fail-closed `-o json`).
        let mut helm_hist = String::from(
            "REVISION\tUPDATED                 \tSTATUS    \tCHART        \tAPP VERSION\tDESCRIPTION\n",
        );
        for r in 1..=20 {
            let _ = writeln!(
                helm_hist,
                "{r}\tMon Dec 01 10:00:{:02} 2026\tsuperseded\tweb-1.0.{r}\t1.0.{r}\tUpgrade complete",
                r % 60
            );
        }
        helm_hist.push_str(
            "21\tMon Dec 02 11:00:00 2026\tfailed\tweb-1.0.21\t1.0.21\tUpgrade failed: context deadline exceeded\n",
        );
        helm_hist.push_str(
            "22\tMon Dec 02 11:05:00 2026\tdeployed\tweb-1.0.22\t1.0.22\tRollback to 20\n",
        );
        let hist_rec = record_cmd(&["helm", "history", "web"], &helm_hist, 0, 1024);
        assert!(hist_rec.report, "helm history must compact");
        let hist_view = String::from_utf8(hist_rec.previews[0].1.clone()).unwrap();
        assert!(
            hist_view.contains("helm history: 22 revisions"),
            "{hist_view}"
        );
        assert!(hist_view.contains("#21  failed"), "{hist_view}");
        assert!(hist_view.contains("[stdout:"), "{hist_view}");

        let hist_json = "[{\"revision\":1,\"status\":\"deployed\"}]\n";
        let hist_json_rec = record_cmd(
            &["helm", "history", "web", "-o", "json"],
            hist_json,
            0,
            1024,
        );
        assert!(!hist_json_rec.report);
        assert_eq!(hist_json_rec.previews[0].1, hist_json.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn rerun_deltas_handle_audit_polyglot_and_never_falsely_match_exit_or_stderr_changes() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        // `load` matches run directories by canonical path (macOS temp dirs
        // sit behind the `/var` -> `/private/var` symlink).
        let root = dir.path().canonicalize().unwrap();
        let ws = test_workspace(&root);
        let settings = ws.settings().unwrap();
        let run_capture = |args: &[OsString], stub: &Path, session: &str| {
            let words: Vec<&str> = args.iter().map(|a| a.to_str().unwrap()).collect();
            let selection =
                justless_shell::filters::Selection::for_run(args, &settings.filters).unwrap();
            let family = family_of(args, &selection);
            let mut archive = Archive::create(&ws, &family, &label::label(&words), true).unwrap();
            let mut cmd = Command::new(stub);
            cmd.current_dir(&ws.cwd);
            let status = exit_code(
                archive
                    .run(&mut cmd, settings.max_run_bytes, false)
                    .unwrap()
                    .unwrap(),
            );
            let capture = Capture {
                workspace: &ws,
                args,
                words: &words,
                selection: &selection,
                max_bytes: 2048,
                explicit_budget: true,
                session,
                subagent: None,
                fresh: false,
                window: false,
                hook: true,
                agent_footer: true,
                merge: false,
                merged: false,
                redactor: None,
                retention: (settings.max_runs, settings.max_archive_bytes),
                origin: None,
                pieces: &[],
                json_grouping: false,
                lossless_only: false,
                ends_early: false,
            };
            capture.record(&mut archive, family, status, None).unwrap()
        };

        // 1. Identical stdout + different exit status OR different stderr NEVER matches unchanged.
        let body = "row payload line for unchanged threshold verification 0123456789\n".repeat(4);
        let out_file = dir.path().join("probe.out");
        let err_file = dir.path().join("probe.err");
        let code_file = dir.path().join("probe.code");
        fs::write(&out_file, &body).unwrap();
        fs::write(&err_file, "").unwrap();
        fs::write(&code_file, "0").unwrap();
        let probe_stub = fake_script(
            dir.path(),
            "probe_cmd",
            &format!(
                "cat '{}'; cat '{}' >&2; exit $(cat '{}')",
                out_file.display(),
                err_file.display(),
                code_file.display()
            ),
        );
        let probe_args = vec![OsString::from("probe_cmd")];
        let ((_, _), _, r1) = run_capture(&probe_args, &probe_stub, "unchanged-check");
        assert!(!r1.unchanged);
        // Exact repeat -> unchanged!
        let ((p2, _), _, r2) = run_capture(&probe_args, &probe_stub, "unchanged-check");
        assert!(r2.unchanged);
        assert_eq!(
            String::from_utf8(p2[0].1.clone()).unwrap(),
            format!("Output unchanged since {}.\n", r1.id)
        );
        // Flip exit code 0 -> 1 with identical stdout/stderr -> NOT unchanged!
        fs::write(&code_file, "1").unwrap();
        let ((p3, _), _, r3) = run_capture(&probe_args, &probe_stub, "unchanged-check");
        assert!(!r3.unchanged);
        assert_eq!(r3.status, 1);
        let shown3 = String::from_utf8(p3[0].1.clone()).unwrap();
        assert!(!shown3.contains("Output unchanged"), "{shown3}");
        assert!(shown3.starts_with(body.lines().next().unwrap()), "{shown3}");
        // Change stderr while keeping stdout & exit code identical -> NOT unchanged!
        fs::write(&err_file, "warning: cache miss\n").unwrap();
        let ((p4, _), _, r4) = run_capture(&probe_args, &probe_stub, "unchanged-check");
        assert!(!r4.unchanged);
        assert_eq!(
            String::from_utf8(p4[1].1.clone()).unwrap(),
            "warning: cache miss\n"
        );

        // 2. `pip-audit` rerun emits a concrete `Compared with` delta when
        //    advisories change. Wide, padded columns (as pip-audit pads them for
        //    long package names) let the view plus its delta beat the raw preview.
        let pip_table = |rows: &[(String, String, String, String, String)]| {
            let mut out = format!(
                "{:<40}  {:<10}  {:<36}  {:<14}  {}\n{}  {}  {}  {}  {}\n",
                "Name",
                "Version",
                "ID",
                "Fix Versions",
                "Description",
                "-".repeat(40),
                "-".repeat(10),
                "-".repeat(36),
                "-".repeat(14),
                "-".repeat(20),
            );
            for (name, version, id, fix, desc) in rows {
                let _ = writeln!(
                    out,
                    "{name:<40}  {version:<10}  {id:<36}  {fix:<14}  {desc}"
                );
            }
            out
        };
        let pkg_row = |i: usize| {
            (
                format!("pkg-{i:02}"),
                format!("1.0.{i}"),
                format!("PYSEC-2025-{i:04}"),
                format!("1.0.{}", i + 1),
                format!("Advisory {i}"),
            )
        };
        let pip1 = pip_table(&(1..=10).map(pkg_row).collect::<Vec<_>>());
        let mut rows2: Vec<_> = (2..=10).map(pkg_row).collect();
        rows2.push((
            "urllib3".to_owned(),
            "2.0.0".to_owned(),
            "CVE-2025-9999".to_owned(),
            "2.2.3".to_owned(),
            "Header injection".to_owned(),
        ));
        let pip2 = pip_table(&rows2);
        let pip_file = dir.path().join("pip.out");
        fs::write(&pip_file, &pip1).unwrap();
        let pip_stub = fake_script(
            dir.path(),
            "pip-audit",
            &format!("cat '{}'\nexit 1", pip_file.display()),
        );
        let pip_args = vec![OsString::from("pip-audit"), OsString::from("--desc")];
        let ((_, rep1), _, pa1) = run_capture(&pip_args, &pip_stub, "audit-rerun");
        assert!(rep1);
        assert_eq!(pa1.summary.kind, "audit");
        assert_eq!(pa1.summary.items.len(), 10);

        fs::write(&pip_file, &pip2).unwrap();
        let ((pp2, rep2), _, pa2) = run_capture(&pip_args, &pip_stub, "audit-rerun");
        assert!(rep2);
        let shown2 = String::from_utf8(pp2[0].1.clone()).unwrap();
        assert!(
            shown2.contains(&format!("Compared with {}:\n", pa1.id)),
            "{shown2}"
        );
        assert!(
            shown2.contains("\n+ [vulnerability] urllib3 2.0.0 (CVE-2025-9999) ")
                && shown2.contains("[stdout:12-12]\n"),
            "{shown2}"
        );
        assert!(
            shown2.contains("\n- [vulnerability] pkg-01 1.0.1 (PYSEC-2025-0001) ")
                && shown2.contains("[prior stdout:3-3]\n"),
            "{shown2}"
        );
        assert_eq!(pa2.summary.kind, "audit");
        assert_eq!(pa2.summary.items.len(), 10);
        // The archive keeps the exact raw stream and the child's exit status.
        assert_eq!(pa2.status, 1);
        assert_eq!(
            fs::read(ws.state.join("runs").join(&pa2.id).join("stdout")).unwrap(),
            pip2.as_bytes()
        );
    }

    #[test]
    fn helm_diff_wires_through_extra_inventory_view_and_save_prune_state_is_atomic() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let ws = test_workspace(dir.path());

        let record_cmd = |cmd: &[&str], out: &str, status: i32, max_bytes: usize| {
            let args: Vec<OsString> = cmd.iter().map(OsString::from).collect();
            let joined = cmd.join(" ");
            record_cut(
                &ws,
                &args,
                out.as_bytes(),
                status,
                max_bytes,
                "helm-diff-test",
                (
                    &Origin {
                        command: joined.clone(),
                        label: joined,
                        note: String::new(),
                        outline: None,
                    },
                    &[],
                    false,
                ),
            )
            .unwrap()
        };

        let mut diff_raw = String::new();
        diff_raw.push_str("prod, canary-worker, Deployment (apps) has been added:\n");
        for i in 1..=18 {
            let _ = writeln!(diff_raw, "+   field_{i:02}: value_{i:02}");
        }
        diff_raw.push_str("prod, api-web, Deployment (apps) has changed:\n");
        for i in 1..=20 {
            let _ = writeln!(diff_raw, "    unchanged_meta_{i:02}: keep_{i:02}");
        }
        diff_raw.push_str("-   replicas: 3\n+   replicas: 5\n");
        diff_raw.push_str("prod, legacy-worker, Deployment (apps) has been removed:\n");
        for i in 1..=12 {
            let _ = writeln!(diff_raw, "-   old_spec_{i:02}: gone_{i:02}");
        }
        diff_raw.push_str("-   db_password: (sensitive value)\n");

        // Display-oriented `helm diff upgrade|release|revision|rollback` (including global
        // flags and `--detailed-exitcode` exit 2) compact risk-first via `inventory::helm_diff`.
        for (cmd, exit_code) in [
            (&["helm", "diff", "upgrade", "web", "./charts/web"][..], 0),
            (
                &[
                    "helm",
                    "-n",
                    "prod",
                    "diff",
                    "upgrade",
                    "web",
                    "./charts/web",
                    "--detailed-exitcode",
                ][..],
                2,
            ),
            (&["helm", "diff", "release", "web", "web-canary"][..], 0),
            (&["helm", "diff", "revision", "web", "1", "2"][..], 0),
            (&["helm", "diff", "rollback", "web", "1"][..], 0),
        ] {
            let rec = record_cmd(cmd, &diff_raw, exit_code, 1024);
            assert!(rec.report, "expected helm diff to compact for {cmd:?}");
            let view = String::from_utf8(rec.previews[0].1.clone()).unwrap();
            assert!(
                view.starts_with("helm diff: 3 resource(s) (1 destroy, 1 update, 1 create)\n"),
                "{cmd:?}:\n{view}"
            );
            let p_destroy = view
                .find("- prod/legacy-worker (Deployment (apps))")
                .expect(&view);
            let p_create = view
                .find("+ prod/canary-worker (Deployment (apps))")
                .expect(&view);
            assert!(p_destroy < p_create, "{cmd:?}:\n{view}");
            assert!(view.contains("[stdout:"), "{cmd:?}:\n{view}");
        }

        // Non-display invocations fail closed (raw output preserved, no report).
        for blocked in [
            &["helm", "diff", "upgrade", "web", "./c", "--json"][..],
            &["helm", "diff", "upgrade", "web", "./c", "-o", "json"][..],
            &["helm", "diff", "upgrade", "web", "./c", "-o=yaml"][..],
            &["helm", "diff", "upgrade", "web", "./c", "-ojson"][..],
            &["helm", "diff", "upgrade", "web", "./c", "--output", "json"][..],
            &["helm", "diff", "upgrade", "web", "./c", "--output=template"][..],
            &["helm", "diff", "upgrade", "--help"][..],
            &["helm", "diff", "upgrade", "-h"][..],
            &["helm", "diff", "upgrade", "web", "./c", "--debug"][..],
            &["helm", "--debug", "diff", "upgrade", "web", "./c"][..],
            &["helm", "diff", "version"][..],
        ] {
            assert!(
                !is_helm_diff_display(blocked),
                "must reject non-display {blocked:?}"
            );
            let rec = record_cmd(blocked, &diff_raw, 0, 4096);
            assert!(!rec.report, "blocked {blocked:?} must not compact");
            assert_eq!(rec.previews[0].1, diff_raw.as_bytes());
        }

        // `save_prune_state` writes atomically via `write_json` and round-trips cleanly.
        ws.prepare_state().unwrap();
        let st = PruneState {
            upper_bytes: 123_456,
            known_dirs: 7,
            runs_since_audit: 3,
            in_flight: false,
            oldest: vec![("run-abc".to_owned(), 4096)],
        };
        save_prune_state(&ws, &st);
        let loaded = load_prune_state(&ws).expect("prune state loaded");
        assert_eq!(loaded.upper_bytes, 123_456);
        assert_eq!(loaded.known_dirs, 7);
        assert_eq!(loaded.runs_since_audit, 3);
        assert_eq!(loaded.oldest, vec![("run-abc".to_owned(), 4096)]);
    }

    #[cfg(unix)]
    #[test]
    fn signals_install_and_reraise_reset_received_and_pending() {
        signals::install();
        assert_eq!(signals::state(), (0, 0));
        signals::restore();
        signals::reraise(None);
        assert_eq!(signals::state(), (0, 0));
    }
}
