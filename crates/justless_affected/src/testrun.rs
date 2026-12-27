//! `justless test`: runs the full suite, or with `--affected` the tests that
//! reach the current Git changes, through the same capture as `justless run`.
//! A subset is always labeled as one and never reported as the whole suite.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgMatches, Command};
use serde_json::{Value, json};

use crate::runners::{self, Kind, Tally};
use crate::selection::{self, Mode, Plan, Reason, RunnerPlan, Step, StepKind};
use justless_core::workspace::{Workspace, write_json};
use justless_graph::index::Index;
use justless_state::capture;

mod compare;

/// Bytes of the step command echoed before each run.
const ECHO: usize = 200;
/// Failing tests explained in the verdict.
const EVIDENCE: usize = 3;
/// Bytes per evidence line.
const EVIDENCE_BYTES: usize = 160;
/// Largest selection record kept with a run.
const RECORD_BYTES: usize = 256 * 1024;

pub fn command() -> Command<'static> {
    Command::new("test")
        .about("Run the project's tests, or with --affected only those that reach the current Git changes")
        .arg(
            Arg::new("affected")
                .long("affected")
                .help("Run only the tests that can reach the current Git changes, labeled as a subset"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .visible_alias("plan")
                .help("Print the selection, the reasons and the commands without running them"),
        )
        .arg(
            Arg::new("json")
                .long("json")
                .requires("dry-run")
                .help("Print the plan as JSON"),
        )
        .arg(
            Arg::new("no-fallback")
                .long("no-fallback")
                .requires("affected")
                .help("Keep the subset when confidence is low instead of running the full suite"),
        )
        .arg(justless_core::cli_args::base_arg().requires("affected"))
        .arg(
            Arg::new("compare")
                .long("compare")
                .value_name("REF")
                .help("Rerun the failing tests at the merge base of REF and HEAD and group them as new, already failing or changed"),
        )
        .arg(
            Arg::new("why")
                .long("why")
                .value_name("RUN_ID")
                .conflicts_with_all(&["affected", "dry-run", "command", "compare"])
                .help("Show why a recorded run selected its tests"),
        )
        .arg(
            Arg::new("test")
                .long("test")
                .value_name("TEST")
                .requires("why")
                .help("With --why, only the tests whose name contains TEST"),
        )
        .arg(
            Arg::new("session")
                .long("session")
                .takes_value(true)
                .help("Scope repeat comparisons to this session"),
        )
        .arg(
            Arg::new("fresh")
                .long("fresh")
                .help("Show fresh previews without comparing previous runs"),
        )
        .arg(
            Arg::new("max-bytes")
                .long("max-bytes")
                .value_name("N")
                .help("Maximum preview bytes per stream (default 4096)"),
        )
        .arg(justless_core::cli_args::budget())
        .arg(
            Arg::new("command")
                .multiple_values(true)
                .allow_invalid_utf8(true)
                .last(true)
                .value_name("RUNNER [ARGS]")
                .help("The command that runs the full suite, such as cargo test --offline"),
        )
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<i32> {
    let budget = justless_core::cli_args::context_budget(workspace, matches)?;
    if let Some(id) = matches.value_of("why") {
        why(workspace, id, matches.value_of("test"), budget)?;
        return Ok(0);
    }
    let command = matches
        .values_of_os("command")
        .map(|values| {
            values
                .map(|value| {
                    value
                        .to_str()
                        .map(str::to_owned)
                        .context("the test command must be UTF-8")
                })
                .collect::<Result<Vec<String>>>()
        })
        .transpose()?;
    if let Some(command) = &command {
        ensure!(!command.is_empty(), "expected a command after --");
    }
    // A ref that names no commit stops here, before anything runs.
    let compare = matches
        .value_of("compare")
        .map(|reference| compare::resolve(workspace, reference))
        .transpose()?;
    let settings = workspace.settings()?;
    let affected = matches.is_present("affected");
    // Without the index no subset can be chosen and no runner found, but a command
    // that was given still runs, as the full suite with the reason.
    let (index, unavailable) = match Index::open(workspace) {
        Ok(index) => (index, None),
        Err(error) if command.is_some() => {
            let why = format!(
                "the code index could not open ({})",
                compare::one_line(&format!("{error:#}"), 300)
            );
            (Index::empty(workspace), Some(why))
        }
        Err(error) => {
            return Err(error.context(format!(
                "the code index could not open, so Justless cannot find the test runners; \
                 give the command after --, as in `{} test{} -- cargo test`",
                workspace.justless(),
                if affected { " --affected" } else { "" }
            )));
        }
    };
    let runners = runners::detect(workspace, &index, command.as_deref())?;
    let plan = if let Some(why) = &unavailable {
        selection::without_index(
            workspace,
            &runners,
            why,
            affected.then(|| matches.value_of("base")).flatten(),
        )?
    } else if affected {
        selection::plan(
            workspace,
            &index,
            runners,
            &settings.test,
            matches.is_present("no-fallback"),
            matches.value_of("base"),
        )?
    } else {
        selection::full_suite(&runners)
    };
    if matches.is_present("dry-run") {
        if matches.is_present("json") {
            println!("{}", serde_json::to_string_pretty(&plan)?);
        } else {
            print!("{}", render(&plan, affected, budget));
            if let Some(base) = &compare {
                println!(
                    "With --compare, failing tests rerun by name at {} in a temporary worktree.",
                    base.label
                );
            }
        }
        return Ok(0);
    }
    let max_bytes = if matches.is_present("max-bytes") {
        justless_core::cli_args::read_num(matches, "max-bytes", 512)?
    } else {
        settings.max_output_bytes
    };
    let default_session = std::env::var("JUSTLESS_SESSION").unwrap_or_else(|_| "terminal".into());
    // The command that runs the full suite of the same runners in the same workspace.
    let mut full_suite = format!("{} test", workspace.justless());
    if let Some(command) = &command {
        full_suite.push_str(" --");
        for word in command {
            full_suite.push(' ');
            full_suite.push_str(&quote(word));
        }
    }
    let options = Options {
        justless: workspace.justless(),
        full_suite,
        max_bytes,
        session: matches
            .value_of("session")
            .unwrap_or(&default_session)
            .to_owned(),
        fresh: matches.is_present("fresh"),
        affected,
        compare,
    };
    execute(workspace, &plan, &options)
}

struct Options {
    /// How a printed command starts. See [`Workspace::justless`].
    justless: String,
    /// The printed command for the full suite.
    full_suite: String,
    max_bytes: usize,
    session: String,
    fresh: bool,
    affected: bool,
    /// `--compare REF`: the base the failing tests rerun at.
    compare: Option<compare::Base>,
}

use justless_core::text::plural_s as plural;

/// The noun alone, plural unless the count is one.
fn units(count: usize, noun: &str) -> String {
    if count == 1 {
        noun.to_owned()
    } else {
        selection::plural_noun(noun)
    }
}

fn codes(plan: &RunnerPlan) -> String {
    let mut codes: Vec<&str> = plan.reasons.iter().map(|reason| reason.code).collect();
    codes.dedup();
    codes.join(", ")
}

/// One line per runner: what runs and why.
fn runner_line(plan: &RunnerPlan) -> String {
    let who = if plan.root.is_empty() {
        plan.runner.label().to_owned()
    } else {
        format!("{} ({})", plan.runner.label(), plan.root)
    };
    let counts = || {
        let mut text = format!(
            "{} of {} indexed {}",
            plan.selected,
            plan.indexed,
            units(plan.indexed, plan.unit)
        );
        if let Some((chosen, total)) = plan.targets {
            text.push_str(&format!(" in {chosen} of {total} test targets"));
        }
        text
    };
    let first_reason = || {
        plan.reasons
            .first()
            .map(|reason| reason.message.clone())
            .unwrap_or_default()
    };
    match plan.mode {
        Mode::Subset => format!("{who} · subset · {}", counts()),
        Mode::LowConfidence => format!(
            "{who} · low-confidence subset ({}) · {}",
            codes(plan),
            counts()
        ),
        Mode::BuildOnly if !plan.reasons.is_empty() => format!(
            "{who} · build only, low confidence ({}) · no test reaches the changed code",
            codes(plan)
        ),
        Mode::BuildOnly => format!("{who} · build only · no test reaches the changed code"),
        // Kept by --no-fallback: the change could not be traced, not ruled out.
        Mode::Nothing if !plan.reasons.is_empty() => format!(
            "{who} · nothing to run, low confidence ({}) · no test is known to reach the change",
            codes(plan)
        ),
        Mode::Nothing => format!("{who} · nothing to run · no change reaches its tests"),
        Mode::Command => format!("{who} · command as given · {}", first_reason()),
        Mode::Full if !plan.reasons.is_empty() => {
            let extra = plan.reasons.len() - 1;
            format!(
                "{who} · full suite · {}{}",
                first_reason(),
                if extra > 0 {
                    format!(" (+{} more)", extra)
                } else {
                    String::new()
                }
            )
        }
        Mode::Full => format!("{who} · full suite"),
    }
}

/// The step command as echoed before it runs: test names collapse to a count.
fn echo(step: &Step) -> String {
    let names: BTreeSet<&str> = step.names.values().flatten().map(String::as_str).collect();
    let mut words = Vec::new();
    let mut collapsed = 0;
    for word in &step.argv {
        if names.contains(word.as_str()) || (step.kind == StepKind::Filtered && word.contains("::"))
        {
            collapsed += 1;
            continue;
        }
        if collapsed > 0 {
            words.push(format!("<{}>", plural(collapsed, "test name")));
            collapsed = 0;
        }
        words.push(quote(word));
    }
    if collapsed > 0 {
        words.push(format!("<{}>", plural(collapsed, "test name")));
    }
    let text = words.join(" ");
    if text.len() > ECHO {
        format!("{}…", &text[..text.floor_char_boundary(ECHO)])
    } else {
        text
    }
}

fn quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./:=@%+,-".contains(&byte))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

fn header(plan: &Plan, affected: bool) -> String {
    if !affected {
        return "Tests · full suite".into();
    }
    if plan.base == selection::NO_INDEX {
        return "Affected tests · no code index, so the full suite runs".into();
    }
    let symbols = plan
        .seeds
        .iter()
        .filter(|note| !note.detail.starts_with("removed from"))
        .count();
    format!(
        "Affected tests · working tree vs {} · {} · {}",
        plan.base,
        plural(plan.changed_files(), "changed file"),
        plural(symbols, "starting symbol")
    )
}

/// The `--dry-run` text, bounded by the budget.
fn render(plan: &Plan, affected: bool, budget: usize) -> String {
    let mut lines = vec![header(plan, affected)];
    lines.extend(plan.note.clone());
    let mut details = Vec::new();
    for note in &plan.changes {
        details.push(format!("Changed {} · {}", note.subject, note.detail));
    }
    for note in &plan.ignored {
        details.push(format!("{} · {}", note.subject, note.detail));
    }
    for note in &plan.seeds {
        details.push(format!("Start {} · {}", note.subject, note.detail));
    }
    let mut runner_blocks = Vec::new();
    for runner in &plan.runners {
        let mut block = vec![runner_line(runner)];
        for reason in &runner.reasons {
            block.push(format!("  {}: {}", reason.code, reason.message));
        }
        for step in &runner.steps {
            block.push(format!(
                "  Run ({}): {}",
                step_label(step.kind),
                step.argv
                    .iter()
                    .map(|word| quote(word))
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
        let mut tail = Vec::new();
        for test in &runner.tests {
            tail.push(format!(
                "  {} · {} · {} · {}",
                test.id, test.target, test.confidence, test.why
            ));
        }
        for note in &runner.skipped {
            tail.push(format!("  {} · {}", note.subject, note.detail));
        }
        runner_blocks.push((block, tail));
    }
    // Runner lines and steps first, then changes, then per-test evidence.
    let mut used: usize = lines.iter().map(|line| line.len() + 1).sum();
    let mut omitted = 0;
    let mut push = |lines: &mut Vec<String>, line: String, used: &mut usize| {
        if *used + line.len() < budget {
            *used += line.len() + 1;
            lines.push(line);
        } else {
            omitted += 1;
        }
    };
    let mut head = Vec::new();
    for (block, _) in &runner_blocks {
        for line in block {
            push(&mut head, line.clone(), &mut used);
        }
    }
    let mut middle = Vec::new();
    for line in details {
        push(&mut middle, line, &mut used);
    }
    lines.extend(middle);
    lines.extend(head);
    for (_, tail) in &runner_blocks {
        for line in tail {
            push(&mut lines, line.clone(), &mut used);
        }
    }
    if omitted > 0 {
        lines.push(format!(
            "… {} not shown; raise --budget or add --json",
            plural(omitted, "line")
        ));
    }
    if affected {
        lines.push("Nothing ran (dry run).".into());
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

fn step_label(kind: StepKind) -> &'static str {
    match kind {
        StepKind::Package => "whole packages",
        StepKind::Filtered => "selected tests",
        StepKind::Unfiltered => "whole targets",
        StepKind::Doctests => "doctests",
        StepKind::Build => "build only",
        StepKind::Full => "full suite",
    }
}

fn run_ids(workspace: &Workspace) -> BTreeSet<String> {
    fs::read_dir(workspace.state.join("runs"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("run-"))
        .collect()
}

/// What one step left behind.
struct Outcome {
    status: i32,
    run: Option<String>,
    tally: Tally,
    elapsed_ms: u64,
    shown: u64,
    raw: u64,
    /// Why the runner itself could not start, which is no test result.
    unavailable: Option<String>,
}

/// Why a step's runner could not start: the program is missing, or Python
/// lacks pytest.
fn unavailable(kind: Kind, program: &str, status: i32, stderr: &str) -> Option<String> {
    if status == 127 {
        return Some(format!("{program} could not be started"));
    }
    (kind == Kind::Pytest && status != 0 && stderr.contains("No module named pytest"))
        .then(|| "No module named pytest".to_owned())
}

fn step_workspace(workspace: &Workspace, cwd: &str) -> Workspace {
    Workspace {
        root: workspace.root.clone(),
        cwd: selection::runner_dir(workspace, cwd),
        state: workspace.state.clone(),
        origin: workspace.origin.clone(),
    }
}

/// Runs one step through capture and reads back what it recorded. `mode` is
/// what the step runs as, which a fallback after the plan can change.
#[allow(clippy::too_many_arguments)]
fn run_and_record(
    result: &mut RunnerResult,
    workspace: &Workspace,
    plan: &RunnerPlan,
    mode: Mode,
    argv: &[String],
    label: &str,
    options: &Options,
) -> Result<()> {
    let outcome = run_step(workspace, plan, mode, argv, &echoed(argv), options)?;
    result.record(outcome, label, argv, true);
    Ok(())
}

fn run_step(
    workspace: &Workspace,
    plan: &RunnerPlan,
    mode: Mode,
    argv: &[String],
    echoed: &str,
    options: &Options,
) -> Result<Outcome> {
    println!("Run: {echoed}");
    std::io::stdout().flush()?;
    let before = run_ids(workspace);
    // Maven and Gradle write JUnit XML reports, which say what ran when the
    // console does not, as Gradle's when every test passes.
    let reports = runners::report_dir(plan.runner).map(|directory| {
        let path = selection::runner_dir(workspace, &plan.cwd).join(directory);
        let stamps = runners::report_stamps(&path);
        (path, stamps)
    });
    let started = Instant::now();
    let args: Vec<OsString> = argv.iter().map(OsString::from).collect();
    let status = match capture::execute(
        &step_workspace(workspace, &plan.cwd),
        &args,
        options.max_bytes,
        false,
        (&options.session, None),
        (options.fresh, false),
        false,
        false,
    ) {
        Ok(status) => status,
        // A runner that cannot start fails its step like a missing command in a
        // shell; steps that already ran keep their results.
        Err(error) => {
            eprintln!("justless: {error:#}");
            127
        }
    };
    std::io::stdout().flush()?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let program = argv.first().map_or("", String::as_str);
    let mut outcome = Outcome {
        status,
        run: None,
        tally: Tally::default(),
        elapsed_ms,
        shown: 0,
        raw: 0,
        unavailable: unavailable(plan.runner, program, status, ""),
    };
    // The run this step recorded: the newest directory that did not exist before.
    let mut fresh: Vec<(u64, String)> = run_ids(workspace)
        .difference(&before)
        .filter_map(|id| {
            let (_, run) = capture::load(workspace, id).ok()?;
            Some((run.completed_ms, id.clone()))
        })
        .collect();
    fresh.sort();
    if let Some((_, id)) = fresh.pop()
        && let Ok((directory, mut run)) = capture::load(workspace, &id)
    {
        let stdout =
            justless_core::text::read_regular(&directory.join("stdout")).unwrap_or_default();
        let stderr =
            justless_core::text::read_regular(&directory.join("stderr")).unwrap_or_default();
        let stderr = String::from_utf8_lossy(&stderr);
        outcome.tally = runners::tally(plan.runner, &String::from_utf8_lossy(&stdout), &stderr);
        outcome.unavailable = unavailable(plan.runner, program, status, &stderr);
        outcome.shown = (run.preview_bytes + run.footer_bytes) as u64;
        outcome.raw = run.raw_bytes;
        // Label the record so history, resume and stats show it as a subset.
        let family = match (mode, plan.runner) {
            (_, Kind::Command) => None,
            (Mode::Subset, kind) => Some(format!("{} (affected subset)", kind.family())),
            (Mode::LowConfidence, kind) => Some(format!(
                "{} (affected low-confidence subset)",
                kind.family()
            )),
            (Mode::BuildOnly, kind) => Some(format!("{} (affected build only)", kind.family())),
            (Mode::Full | Mode::Command | Mode::Nothing, kind) => Some(kind.family().to_owned()),
        };
        if let Some(family) = family {
            run.label = plan.runner.family().to_owned();
            run.family = family;
            if let Err(error) = write_json(&directory.join("record.json"), &run) {
                eprintln!("justless: could not label run {id}: {error:#}");
            }
        }
        outcome.run = Some(id);
    }
    if let Some((path, stamps)) = &reports {
        runners::merge_reports(&mut outcome.tally, path, stamps);
    }
    Ok(outcome)
}

/// Names a filtered step selected that no result line reported. Quiet output
/// names no tests, so there a target's summary must count at least as many.
fn missing_names(step: &Step, tally: &Tally) -> BTreeMap<String, Vec<String>> {
    let mut missing = BTreeMap::new();
    let anywhere: BTreeSet<&String> = tally.names.values().flatten().collect();
    // `cargo test -q` also drops the `Running` lines that say which target a
    // summary belongs to; then only the total can be checked.
    let selected: usize = step.names.values().map(Vec::len).sum();
    let total_reported = tally.names.is_empty()
        && tally
            .counts
            .get("*")
            .is_some_and(|&count| count >= selected);
    for (target, names) in &step.names {
        let reported = tally.names.get(target);
        if reported.is_none_or(BTreeSet::is_empty)
            && (total_reported
                || tally
                    .counts
                    .get(target)
                    .is_some_and(|&count| count >= names.len()))
        {
            continue;
        }
        let reported = reported.filter(|list| !list.is_empty());
        let absent: Vec<String> = names
            .iter()
            .filter(|name| {
                // A substring filter can report a longer name, such as a generated case.
                let seen = |list: &BTreeSet<String>| {
                    list.iter()
                        .any(|ran| ran == *name || ran.starts_with(&format!("{name}::")))
                };
                match reported {
                    Some(list) => !seen(list),
                    None if tally.names.contains_key("*") => {
                        !anywhere.iter().any(|ran| *ran == *name)
                    }
                    None => true,
                }
            })
            .cloned()
            .collect();
        if !absent.is_empty() {
            missing.insert(target.clone(), absent);
        }
    }
    missing
}

struct RunnerResult {
    status: i32,
    ran: usize,
    failed: Vec<String>,
    /// Failing tests with their target and message.
    failures: Vec<runners::Failure>,
    known: bool,
    runs: Vec<String>,
    elapsed_ms: u64,
    shown: u64,
    raw: u64,
    notes: Vec<String>,
    doctests: usize,
    cached: usize,
    packages: usize,
    steps: Vec<Value>,
    /// What the runner ran as, once a fallback after the plan has changed it.
    mode: Mode,
    /// Fallback reasons found while running, such as runner-mismatch.
    reasons: Vec<Reason>,
    /// Why the runner could not start.
    unavailable: Option<String>,
}

impl RunnerResult {
    fn new(mode: Mode) -> Self {
        Self {
            status: 0,
            ran: 0,
            failed: Vec::new(),
            failures: Vec::new(),
            known: false,
            runs: Vec::new(),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            notes: Vec::new(),
            doctests: 0,
            cached: 0,
            packages: 0,
            steps: Vec::new(),
            mode,
            reasons: Vec::new(),
            unavailable: None,
        }
    }

    /// Adds a step's results. A step that only showed the selection was wrong,
    /// and that a wider step replaces, does not set the status.
    fn record(&mut self, outcome: Outcome, kind: &str, argv: &[String], counted: bool) {
        if counted && self.status == 0 && outcome.status != 0 {
            self.status = outcome.status;
        }
        self.ran += outcome.tally.ran;
        self.failed.extend(outcome.tally.failed.iter().cloned());
        for failure in &outcome.tally.failures {
            if !self
                .failures
                .iter()
                .any(|known| known.target == failure.target && known.name == failure.name)
            {
                self.failures.push(failure.clone());
            }
        }
        self.known |= outcome.tally.known;
        self.elapsed_ms += outcome.elapsed_ms;
        self.shown += outcome.shown;
        self.raw += outcome.raw;
        self.doctests += outcome.tally.doctests;
        self.cached += outcome.tally.cached;
        self.packages += outcome.tally.packages;
        if self.unavailable.is_none() {
            self.unavailable = outcome.unavailable;
        }
        self.steps.push(json!({
            "kind": kind,
            "argv": argv,
            "run": outcome.run,
            "status": outcome.status,
            "counted": counted,
            "ran": outcome.tally.ran,
            "failed": outcome.tally.failed,
            "elapsed_ms": outcome.elapsed_ms,
        }));
        if let Some(id) = outcome.run {
            self.runs.push(id);
        }
    }

    fn note(&mut self, note: String) {
        println!("{note}");
        self.notes.push(note);
    }
}

/// The command that reruns a filtered step's targets or packages whole for
/// the names it selected that did not report.
fn widening(runner: &RunnerPlan, step: &Step, outcome: &Outcome) -> Option<(usize, Vec<String>)> {
    if step.kind != StepKind::Filtered
        || !matches!(runner.runner, Kind::Cargo | Kind::Nextest | Kind::Go)
    {
        return None;
    }
    // `cargo nextest run` exits with code 4 (`NO_TESTS_RUN`) when filters match
    // zero tests; treat that as all selected names missing so their targets run
    // unfiltered instead of failing the subset.
    let nextest_no_tests = runner.runner == Kind::Nextest
        && outcome.status == 4
        && outcome.tally.ran == 0
        && outcome.tally.failed.is_empty()
        && outcome.tally.errors == 0
        && (outcome.tally.no_tests_matched || outcome.tally.known);
    if !nextest_no_tests && (outcome.status != 0 || !outcome.tally.known) {
        return None;
    }
    let missing = missing_names(step, &outcome.tally);
    let count: usize = missing.values().map(Vec::len).sum();
    if count == 0 {
        return None;
    }
    if runner.runner == Kind::Go {
        let packages: Vec<String> = missing
            .keys()
            .filter_map(|key| step.widen.get(key))
            .flatten()
            .cloned()
            .collect();
        return Some((count, selection::go_argv(&runner.base, &packages)));
    }
    let mut flags = Vec::new();
    let mut packages = BTreeSet::new();
    let mut target_flags = Vec::new();
    for key in missing.keys() {
        if let Some(list) = step.widen.get(key) {
            let mut words = list.iter();
            while let Some(word) = words.next() {
                if word == "-p" {
                    if let Some(name) = words.next() {
                        packages.insert(name.clone());
                    }
                } else if word.starts_with("--") {
                    let mut flag = vec![word.clone()];
                    if word != "--lib"
                        && let Some(value) = words.next()
                    {
                        flag.push(value.clone());
                    }
                    if !target_flags.contains(&flag) {
                        target_flags.push(flag);
                    }
                }
            }
        }
    }
    for package in packages {
        flags.push("-p".into());
        flags.push(package);
    }
    flags.extend(target_flags.into_iter().flatten());
    Some((count, selection::cargo_argv(&runner.base, &flags, &[])))
}

fn pytest_collected_none(outcome: &Outcome) -> bool {
    if outcome.unavailable.is_some()
        || !outcome.tally.failed.is_empty()
        || outcome.tally.errors > 0
        || outcome.tally.ran > 0
        || outcome.tally.ignored > 0
    {
        return false;
    }
    outcome.status == 5 || (outcome.status == 0 && outcome.tally.no_tests_matched)
}

/// Whether a filtered JS/TS, Mocha, Deno, Dart/Flutter, RSpec, Minitest, Zig,
/// or Bazel step matched zero tests (and had no failures or suite/build errors),
/// requiring a conservative fallback to the full suite.
fn file_runner_ran_zero(runner: &RunnerPlan, step: &Step, outcome: &Outcome) -> bool {
    if step.kind != StepKind::Filtered || outcome.unavailable.is_some() {
        return false;
    }
    if !matches!(
        runner.runner,
        Kind::Jest
            | Kind::Vitest
            | Kind::Bun
            | Kind::NodeTest
            | Kind::Playwright
            | Kind::Mocha
            | Kind::Rspec
            | Kind::Minitest
            | Kind::DenoTest
            | Kind::DartTest
            | Kind::ZigTest
            | Kind::BazelTest
    ) {
        return false;
    }
    let tally = &outcome.tally;
    if tally.ran > 0 || tally.ignored > 0 || !tally.failed.is_empty() || tally.errors > 0 {
        return false;
    }
    (outcome.status == 0 && tally.known) || tally.no_tests_matched
}

/// Why a filtered step of a C#, Java, Kotlin, Scala, PHP, Elixir, Swift, or
/// CTest runner says nothing about the tests it selected: the runner reported
/// that the filter matched nothing, ran no test or left a selected class/test
/// out, or it passed without a count Justless could read. A failing test or a
/// build error is a result, and stands.
fn polyglot_mismatch(runner: &RunnerPlan, step: &Step, outcome: &Outcome) -> Option<String> {
    if step.kind != StepKind::Filtered
        || outcome.unavailable.is_some()
        || (!runner.runner.is_polyglot() && runner.runner != Kind::Ctest)
    {
        return None;
    }
    let tally = &outcome.tally;
    let label = runner.runner.label();
    if !tally.failed.is_empty() || tally.errors > 0 {
        return None;
    }
    if tally.no_tests_matched {
        return Some(format!(
            "{label} reported that no test matched the selection"
        ));
    }
    if outcome.status != 0 {
        return None;
    }
    if !tally.known {
        return Some(format!(
            "{label} passed without a test count Justless could read"
        ));
    }
    if tally.ran == 0 && tally.ignored == 0 {
        return Some(format!("{label} ran no tests for the selection"));
    }
    let reported: Vec<&String> = tally.names.get("*").into_iter().flatten().collect();
    if reported.is_empty() {
        return None;
    }
    let missing: Vec<&String> = step
        .names
        .get("*")
        .into_iter()
        .flatten()
        .filter(|selected| {
            !reported
                .iter()
                .any(|name| ran_as(runner.runner, name, selected))
        })
        .collect();
    let first = missing.first()?;
    let noun = if runner.runner == Kind::Ctest {
        "tests"
    } else {
        "classes"
    };
    Some(format!(
        "{label} reported no result for {} of the selected {noun}, such as {first}",
        missing.len()
    ))
}

/// Whether a class or test a runner reported is the selected one (or nested in
/// it: Java `Outer$Inner`, C# `Outer+Inner`). SwiftPM selects `Target.Type`
/// and sbt selects `pkg.Suite`, which XCTest on Linux and ScalaTest report by
/// the simple type name alone. CTest matches exact test names.
fn ran_as(kind: Kind, reported: &str, selected: &str) -> bool {
    if kind == Kind::Ctest {
        return reported == selected;
    }
    reported == selected
        || reported
            .strip_prefix(selected)
            .is_some_and(|rest| rest.starts_with(['.', '$', '+', '/']))
        || (matches!(kind, Kind::Swift | Kind::Sbt)
            && selected.rsplit('.').next() == Some(reported))
}

/// A passing filtered Jest, Vitest, Bun, or Bazel step that reported running
/// fewer test files/targets than it was given, as `(ran, selected)`: a selected
/// file or target did not run, so the step's pass says nothing about it.
fn file_runner_missed(
    runner: &RunnerPlan,
    step: &Step,
    outcome: &Outcome,
) -> Option<(usize, usize)> {
    if step.kind != StepKind::Filtered
        || outcome.unavailable.is_some()
        || outcome.status != 0
        || outcome.tally.errors > 0
        || !outcome.tally.failed.is_empty()
        || !matches!(
            runner.runner,
            Kind::Jest | Kind::Vitest | Kind::Bun | Kind::BazelTest
        )
    {
        return None;
    }
    let selected = if runner.runner == Kind::BazelTest {
        runner.selected
    } else {
        step.argv.len().saturating_sub(runner.base.len())
    };
    let ran = outcome.tally.files?;
    (selected > 0 && ran < selected).then_some((ran, selected))
}

/// Filters of a passing doctest step that matched no doctest it reported.
/// rustdoc can name an item otherwise than the index does, as for one a macro
/// generates; such a step reruns its crates' doctests whole.
fn doc_misses(step: &Step, outcome: &Outcome) -> Vec<String> {
    if step.kind != StepKind::Doctests
        || step.filters.is_empty()
        || outcome.status != 0
        || !outcome.tally.known
    {
        return Vec::new();
    }
    let doc = |key: &String| key.starts_with("doc:") || key == "*";
    let reported: Vec<&String> = outcome
        .tally
        .names
        .iter()
        .filter(|(key, _)| doc(key))
        .flat_map(|(_, names)| names)
        .collect();
    if reported.is_empty() {
        // Quiet output names no test, and filters may match the same one,
        // so only a step that ran no doctest at all is known to have missed.
        let counted: usize = outcome
            .tally
            .counts
            .iter()
            .filter(|(key, _)| doc(key))
            .map(|(_, count)| count)
            .sum();
        return if counted > 0 {
            Vec::new()
        } else {
            step.filters.clone()
        };
    }
    step.filters
        .iter()
        .filter(|filter| !reported.iter().any(|name| name.contains(filter.as_str())))
        .cloned()
        .collect()
}

fn echoed(argv: &[String]) -> String {
    argv.iter()
        .map(|word| quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

fn execute(workspace: &Workspace, plan: &Plan, options: &Options) -> Result<i32> {
    match &options.compare {
        Some(base) => println!(
            "{} · failures compared with {}",
            header(plan, options.affected),
            base.label
        ),
        None => println!("{}", header(plan, options.affected)),
    }
    if let Some(note) = &plan.note {
        println!("{note}");
    }
    let mut status = 0;
    let mut verdicts = Vec::new();
    let mut first_run = None;
    let mut modes = Vec::new();
    let mut results = Vec::new();
    for runner in &plan.runners {
        println!("{}", runner_line(runner));
        let mut result = RunnerResult::new(runner.mode);
        for step in &runner.steps {
            let outcome = run_step(
                workspace,
                runner,
                result.mode,
                &step.argv,
                &echo(step),
                options,
            )?;
            let kind = serde_json::to_value(step.kind)?
                .as_str()
                .unwrap_or_default()
                .to_owned();
            // Selected names that never reported rerun with their whole target or
            // package. Only a passing step is checked (except nextest exit 4,
            // where nextest reports `no tests to run` for an unmatched filter).
            let widen = widening(runner, step, &outcome);
            let nextest_rejected =
                runner.runner == Kind::Nextest && outcome.status == 4 && widen.is_some();
            let missed = doc_misses(step, &outcome);
            // pytest: unknown node IDs (exit 4) widen to their files, and an empty
            // collection (exit 5) means the selection did not match what pytest
            // collects, so the full suite runs. Either way the wider run's status
            // replaces the rejected selection's.
            let pytest = runner.runner == Kind::Pytest && step.kind == StepKind::Filtered;
            let selected = &step.argv[runner.base.len().min(step.argv.len())..];
            let rejected =
                pytest && outcome.status == 4 && selected.iter().any(|id| id.contains("::"));
            let mut collected_none = pytest && pytest_collected_none(&outcome);
            let file_zero_ran = file_runner_ran_zero(runner, step, &outcome);
            let file_missed = if file_zero_ran {
                None
            } else {
                file_runner_missed(runner, step, &outcome)
            };
            let not_found = outcome.tally.not_found.len();
            let mismatch = polyglot_mismatch(runner, step, &outcome);
            result.record(
                outcome,
                &kind,
                &step.argv,
                !(rejected
                    || collected_none
                    || nextest_rejected
                    || file_zero_ran
                    || file_missed.is_some()
                    || mismatch.is_some()),
            );
            if let Some(message) = mismatch {
                // The full suite replaces the subset: its status and counts
                // are the result, and no later subset step needs to run.
                result.note(format!(
                    "runner-mismatch: {message}; running the full suite"
                ));
                result.mode = Mode::Full;
                result.reasons.push(Reason {
                    code: "runner-mismatch",
                    message,
                });
                result.status = 0;
                result.ran = 0;
                result.known = false;
                result.failed.clear();
                result.failures.clear();
                run_and_record(
                    &mut result,
                    workspace,
                    runner,
                    Mode::Full,
                    &runner.base,
                    "full",
                    options,
                )?;
                break;
            }
            if let Some((count, argv)) = widen {
                result.note(format!(
                    "widened: {} reported no result under their test names; running their {} in full",
                    plural(count, "selected test"),
                    if runner.runner == Kind::Go {
                        "packages"
                    } else {
                        "targets"
                    }
                ));
                let mode = result.mode;
                run_and_record(
                    &mut result,
                    workspace,
                    runner,
                    mode,
                    &argv,
                    "widened",
                    options,
                )?;
            }
            if file_zero_ran || file_missed.is_some() {
                let label = runner.runner.label();
                let unit = if runner.runner == Kind::BazelTest {
                    "targets"
                } else {
                    "files"
                };
                let message = match file_missed {
                    Some((ran, selected)) => {
                        format!("{label} ran {ran} of {selected} selected test {unit}")
                    }
                    None => format!("{label} ran no tests for the selected {unit}"),
                };
                result.note(format!(
                    "runner-mismatch: {message}; running the full suite"
                ));
                result.mode = Mode::Full;
                result.reasons.push(Reason {
                    code: "runner-mismatch",
                    message,
                });
                result.status = 0;
                result.ran = 0;
                result.known = false;
                result.failed.clear();
                result.failures.clear();
                run_and_record(
                    &mut result,
                    workspace,
                    runner,
                    Mode::Full,
                    &runner.base,
                    "full",
                    options,
                )?;
                break;
            }
            if !missed.is_empty()
                && let Some(flags) = step.widen.get("--doc")
            {
                let argv = selection::cargo_argv(&runner.base, flags, &[]);
                let filters: Vec<String> = missed.iter().map(|filter| quote(filter)).collect();
                result.note(format!(
                    "widened: no doctest matched {}; running the crates' doctests in full",
                    filters.join(", ")
                ));
                let mode = result.mode;
                run_and_record(
                    &mut result,
                    workspace,
                    runner,
                    mode,
                    &argv,
                    "widened",
                    options,
                )?;
            }
            if rejected {
                let mut argv = runner.base.clone();
                let files: BTreeSet<String> = selected
                    .iter()
                    .map(|id| id.split("::").next().unwrap_or(id).to_owned())
                    .collect();
                argv.extend(files);
                result.note(if not_found == 0 {
                    "widened: pytest rejected the selection (exit 4); running the selected files"
                        .to_owned()
                } else {
                    format!(
                        "widened: pytest did not find {}; running their files",
                        plural(not_found, "node ID")
                    )
                });
                let outcome = run_step(
                    workspace,
                    runner,
                    result.mode,
                    &argv,
                    &echoed(&argv),
                    options,
                )?;
                collected_none = pytest_collected_none(&outcome);
                result.record(outcome, "widened", &argv, !collected_none);
            }
            if collected_none {
                result.note(
                    "runner-mismatch: pytest collected none of the selected tests; running the full suite"
                        .to_owned(),
                );
                result.mode = Mode::Full;
                result.reasons.push(Reason {
                    code: "runner-mismatch",
                    message: "pytest collected none of the selected tests".into(),
                });
                result.status = 0;
                result.ran = 0;
                result.known = false;
                result.failed.clear();
                result.failures.clear();
                run_and_record(
                    &mut result,
                    workspace,
                    runner,
                    Mode::Full,
                    &runner.base,
                    "full",
                    options,
                )?;
                break;
            }
        }
        if status == 0 && result.status != 0 {
            status = result.status;
        }
        if first_run.is_none() {
            first_run = result.runs.first().cloned();
        }
        // Archive the plan and verdict with every run this runner made.
        let verdict = verdict(workspace, runner, &result, options.affected);
        let archived = archive(workspace, plan, runner, &result, &verdict);
        for id in &result.runs {
            if let Ok((directory, _)) = capture::load(workspace, id)
                && let Err(error) = write_json(&directory.join("selection.json"), &archived)
            {
                eprintln!("justless: could not record the selection for {id}: {error:#}");
            }
        }
        verdicts.push(verdict);
        modes.push(result.mode);
        results.push(result);
    }
    if let Some(base) = &options.compare {
        // One checkout serves every runner; dropping it removes the worktree.
        let mut checkout = None;
        for ((runner, result), verdict) in plan.runners.iter().zip(&results).zip(&mut verdicts) {
            let text = compare::runner(workspace, base, &mut checkout, runner, result);
            verdict.push('\n');
            verdict.push_str(&text);
        }
    }
    let mut text = String::new();
    for verdict in &verdicts {
        text.push_str(verdict);
        text.push('\n');
    }
    let subset = modes
        .iter()
        .any(|mode| matches!(mode, Mode::Subset | Mode::LowConfidence | Mode::BuildOnly));
    if subset {
        text.push_str(&format!("Full suite: {}", options.full_suite));
        if let Some(id) = &first_run {
            text.push_str(&format!(" · Why: {} test --why {id}", options.justless));
        }
        text.push('\n');
    } else if modes.iter().all(|mode| *mode == Mode::Nothing) {
        text.push_str(&format!("Full suite: {}\n", options.full_suite));
    }
    eprint!("{text}");
    Ok(status)
}

/// `text` with the secrets a replay of the run hides. `test` takes test names and
/// failure messages from the raw logs, so whatever it prints or records from them
/// passes through the project's redaction first, before any cut.
pub(super) fn hide(workspace: &Workspace, text: &str) -> String {
    justless_core::redact::for_workspace(workspace).map_or_else(
        || text.to_owned(),
        |redactor| redactor.text(text).into_owned(),
    )
}

/// [`hide`] for each string of a JSON array.
fn hide_strings(workspace: &Workspace, list: &mut Value) {
    for item in list.as_array_mut().into_iter().flatten() {
        if let Some(text) = item.as_str() {
            *item = Value::String(hide(workspace, text));
        }
    }
}

fn seconds(ms: u64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}

/// Fallback codes, from the plan and from the run.
fn all_codes(plan: &RunnerPlan, result: &RunnerResult) -> String {
    let mut codes: Vec<&str> = plan
        .reasons
        .iter()
        .chain(&result.reasons)
        .map(|reason| reason.code)
        .collect();
    codes.dedup();
    codes.join(", ")
}

/// The closing lines for one runner. A subset says so; it never claims the suite passed.
fn verdict(
    workspace: &Workspace,
    plan: &RunnerPlan,
    result: &RunnerResult,
    affected: bool,
) -> String {
    let who = plan.runner.label();
    let time = seconds(result.elapsed_ms);
    let status = result.status;
    let failed = result.failed.len();
    // What ran: tests, or for Go without names only the packages.
    let ran = if result.ran == 0 && result.packages > 0 {
        format!("tests in {}", plural(result.packages, "package"))
    } else {
        plural(result.ran, "test")
    };
    let mut lines = Vec::new();
    if let Some(why) = &result.unavailable {
        lines.push(format!(
            "Runner not available ({who}): {why}; exit {status}. Its tests did not run; this is not a test result ({time})."
        ));
        for note in &result.notes {
            lines.push(format!("  {note}"));
        }
        return lines.join("\n");
    }
    match result.mode {
        Mode::Nothing => {
            lines.push(format!("Nothing ran for {who}; this is not a test result."));
        }
        Mode::BuildOnly => {
            let built: Vec<&str> = plan
                .steps
                .iter()
                .flat_map(|step| step.built.iter().map(String::as_str))
                .collect();
            let built = if built.is_empty() {
                "the changed targets".to_owned()
            } else {
                built.join(", ")
            };
            lines.push(if status == 0 {
                format!("Build only ({who}): {built} compiled ({time}). No tests ran; this is not a test result.")
            } else {
                format!("Build only ({who}) failed with exit {status} building {built} ({time}). No tests ran.")
            });
        }
        Mode::Subset | Mode::LowConfidence => {
            let label = if result.mode == Mode::Subset {
                "Subset".to_owned()
            } else {
                format!("Low-confidence subset ({})", all_codes(plan, result))
            };
            let not_run = plan.indexed.saturating_sub(plan.selected);
            let scope = format!(
                "{} of {} indexed {} selected, {not_run} not run",
                plan.selected,
                plan.indexed,
                units(plan.indexed, plan.unit),
            );
            if !result.known {
                lines.push(format!(
                    "{label} ({who}): exit {status}; Justless could not count the tests that ran ({scope}); the full suite was not run ({time})."
                ));
            } else if status == 0 && failed == 0 {
                lines.push(format!(
                    "{label} passed ({who}): ran {ran} reachable from your changes ({scope}); the full suite was not run ({time})."
                ));
            } else if failed == 0 {
                lines.push(format!(
                    "{label} failed ({who}): exit {status} with no failing test reported, such as a build error; ran {ran} ({scope}); the full suite was not run ({time})."
                ));
            } else {
                lines.push(format!(
                    "{label} failed ({who}): {failed} of {ran} that ran failed, exit {status} ({scope}); the full suite was not run ({time})."
                ));
                let selected = |name: &str| {
                    // Doctests report as `src/tax.rs - tax::vat (line 3)`.
                    let doctest = name
                        .split_once(" - ")
                        .and_then(|(_, item)| item.rsplit_once(" (line "))
                        .map(|(item, _)| format!("{item} (doctest)"));
                    plan.tests.iter().find(|test| {
                        test.id == name
                            || doctest.as_deref() == Some(test.id.as_str())
                            || name.ends_with(&format!("::{}", test.id))
                            || test.id.ends_with(&format!("::{name}"))
                            // Go names a suite method `TestCartSuite/TestCountTwo`.
                            || (plan.runner == Kind::Go
                                && name.ends_with(&format!("/{}", test.id)))
                    })
                };
                // Failures with the most direct evidence first; runners report in
                // parallel order, so sort for a stable verdict.
                let rank = |name: &str| match selected(name).map(|test| test.confidence) {
                    Some("exact" | "changed-test") => 0,
                    Some("possible" | "mention") => 1,
                    Some(_) => 2,
                    None => 3,
                };
                let mut failing: Vec<&String> = result.failed.iter().collect();
                failing.sort_by(|a, b| (rank(a), *a).cmp(&(rank(b), *b)));
                for name in failing.into_iter().take(EVIDENCE) {
                    // Hidden before the cut below, which would leave a key's prefix.
                    let shown = hide(workspace, name);
                    let evidence = selected(name)
                        .map(|test| {
                            // The first link says how it was chosen; --why has the chain.
                            let first = test.why.split(" · ").next().unwrap_or(&test.why);
                            format!("  {shown} · {} · {first}", test.confidence)
                        })
                        .unwrap_or_else(|| format!("  {shown}"));
                    let end = evidence.floor_char_boundary(evidence.len().min(EVIDENCE_BYTES));
                    lines.push(evidence[..end].to_owned());
                }
                if failed > EVIDENCE {
                    lines.push(format!("  … {} more in the run logs", failed - EVIDENCE));
                }
            }
        }
        Mode::Full | Mode::Command => {
            let label = match result.mode {
                Mode::Command => "Command as given".to_owned(),
                _ if affected && (!plan.reasons.is_empty() || !result.reasons.is_empty()) => {
                    format!(
                        "Full suite (fallback from --affected: {})",
                        all_codes(plan, result)
                    )
                }
                _ => "Full suite".to_owned(),
            };
            let counted = if plan.runner == Kind::Go && result.packages > 0 {
                format!(
                    "{} reported, {} replayed from Go's test cache, {failed} failing tests",
                    plural(result.packages, "package"),
                    result.cached
                )
            } else if result.known {
                format!("{ran} ran, {failed} failed")
            } else {
                "Justless could not count the tests that ran".to_owned()
            };
            lines.push(format!(
                "{label} ({who}): exit {status}, {counted} ({time})."
            ));
        }
    }
    for note in &result.notes {
        lines.push(format!("  {note}"));
    }
    lines.join("\n")
}

fn archive(
    workspace: &Workspace,
    plan: &Plan,
    runner: &RunnerPlan,
    result: &RunnerResult,
    verdict: &str,
) -> Value {
    let digests: BTreeMap<&str, String> = plan
        .changes
        .iter()
        .filter_map(|note| {
            let path = workspace.source_path(&note.subject).ok()?;
            Some((
                note.subject.as_str(),
                capture::source_digest(&justless_core::text::read_regular(&path).ok()?),
            ))
        })
        .collect();
    let mut value = json!({
        "version": 1,
        "base": plan.base,
        "changes": plan.changes,
        "seeds": plan.seeds,
        "ignored": plan.ignored,
        "runner": runner,
        "digests": digests,
        "steps": result.steps,
        "verdict": {
            "status": result.status,
            "ran": result.ran,
            "failed": result.failed,
            "doctests": result.doctests,
            "elapsed_ms": result.elapsed_ms,
            "shown_bytes": result.shown,
            "raw_bytes": result.raw,
            "text": verdict,
        },
    });
    // Failing names come from the raw logs; record them as a replay shows them.
    hide_strings(workspace, &mut value["verdict"]["failed"]);
    for step in value["steps"].as_array_mut().into_iter().flatten() {
        hide_strings(workspace, &mut step["failed"]);
    }
    // A fallback found while running is what the runner ran as.
    if result.mode != runner.mode {
        value["runner"]["mode"] = json!(result.mode);
    }
    if let Some(reasons) = value["runner"]["reasons"].as_array_mut() {
        reasons.extend(result.reasons.iter().map(|reason| json!(reason)));
    }
    // Keep the record bounded: drop per-test evidence past the cap, counting it.
    let size = serde_json::to_string(&value).map_or(0, |text| text.len());
    if size > RECORD_BYTES
        && let Some(tests) = value["runner"]["tests"].as_array_mut()
    {
        let total = tests.len();
        let keep = total * RECORD_BYTES / size.max(1) / 2;
        tests.truncate(keep);
        value["runner"]["tests_omitted"] = json!(total - keep);
    }
    value
}

/// `--why RUN_ID`: the archived selection, with stale source marked.
fn why(workspace: &Workspace, id: &str, filter: Option<&str>, budget: usize) -> Result<()> {
    let (directory, run) = capture::load(workspace, id)?;
    let path = directory.join("selection.json");
    if !path.is_file() {
        bail!("{id} was not run by justless test; it has no selection record");
    }
    let record: Value = serde_json::from_slice(&justless_core::text::read_regular(&path)?)
        .context("read selection record")?;
    let runner = &record["runner"];
    let mut lines = Vec::new();
    lines.push(format!(
        "{id} · {} · exit {} · {} · {}",
        run.family,
        run.status,
        runner["mode"].as_str().unwrap_or_default(),
        record["base"].as_str().unwrap_or_default()
    ));
    if let Some(text) = record["verdict"]["text"].as_str() {
        // Records written before names were hidden hold them as the logs printed
        // them, each failing name's line cut at EVIDENCE_BYTES. A key cut there no
        // longer matches its rule, so such a line shows the whole name hidden.
        let failed: Vec<&str> = record["verdict"]["failed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for line in text.lines() {
            let cut = line
                .strip_prefix("  ")
                .filter(|start| !start.is_empty())
                .and_then(|start| {
                    failed
                        .iter()
                        .find(|name| name.len() > start.len() && name.starts_with(start))
                });
            lines.push(match cut {
                Some(name) => {
                    let shown = format!("  {}", hide(workspace, name));
                    let end = shown.floor_char_boundary(shown.len().min(EVIDENCE_BYTES));
                    shown[..end].to_owned()
                }
                None => hide(workspace, line),
            });
        }
    }
    for reason in runner["reasons"].as_array().into_iter().flatten() {
        lines.push(format!(
            "  {}: {}",
            reason["code"].as_str().unwrap_or_default(),
            reason["message"].as_str().unwrap_or_default()
        ));
    }
    let digests = record["digests"].as_object();
    for change in record["changes"].as_array().into_iter().flatten() {
        let file = change["subject"].as_str().unwrap_or_default();
        let stale = digests
            .and_then(|map| map.get(file))
            .and_then(Value::as_str)
            .is_some_and(|old| {
                workspace
                    .source_path(file)
                    .ok()
                    .and_then(|path| justless_core::text::read_regular(&path).ok())
                    .is_none_or(|bytes| capture::source_digest(&bytes) != old)
            });
        lines.push(format!(
            "Changed {file} · {}{}",
            change["detail"].as_str().unwrap_or_default(),
            if stale { " [source changed]" } else { "" }
        ));
    }
    for seed in record["seeds"].as_array().into_iter().flatten() {
        lines.push(format!(
            "Start {} · {}",
            seed["subject"].as_str().unwrap_or_default(),
            seed["detail"].as_str().unwrap_or_default()
        ));
    }
    for step in record["steps"].as_array().into_iter().flatten() {
        let argv: Vec<String> = step["argv"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(quote)
            .collect();
        lines.push(format!(
            "Step {} · {} · exit {} · {} ran · {}",
            step["kind"].as_str().unwrap_or_default(),
            step["run"].as_str().unwrap_or("not recorded"),
            step["status"],
            step["ran"],
            argv.join(" ")
        ));
    }
    for test in runner["tests"].as_array().into_iter().flatten() {
        let name = test["id"].as_str().unwrap_or_default();
        if filter.is_some_and(|filter| !name.contains(filter)) {
            continue;
        }
        lines.push(format!(
            "  {name} · {} · {} · {}",
            test["target"].as_str().unwrap_or_default(),
            test["confidence"].as_str().unwrap_or_default(),
            test["why"].as_str().unwrap_or_default()
        ));
    }
    for note in runner["skipped"].as_array().into_iter().flatten() {
        lines.push(format!(
            "  {} · {}",
            note["subject"].as_str().unwrap_or_default(),
            note["detail"].as_str().unwrap_or_default()
        ));
    }
    let verdict = &record["verdict"];
    if let (Some(shown), Some(raw)) = (
        verdict["shown_bytes"].as_u64(),
        verdict["raw_bytes"].as_u64(),
    ) {
        lines.push(format!(
            "Cost: {} · {shown} of {raw} output bytes shown",
            seconds(verdict["elapsed_ms"].as_u64().unwrap_or(0))
        ));
    }
    let mut used = 0;
    let mut shown = 0;
    for line in &lines {
        if used + line.len() + 1 > budget {
            break;
        }
        used += line.len() + 1;
        shown += 1;
        println!("{line}");
    }
    if shown < lines.len() {
        println!(
            "… {} not shown; raise --budget or narrow with --test",
            plural(lines.len() - shown, "line")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filtered(names: &[(&str, &[&str])], argv: &[&str]) -> Step {
        Step {
            kind: StepKind::Filtered,
            argv: argv.iter().map(|word| (*word).to_owned()).collect(),
            names: names
                .iter()
                .map(|(target, list)| {
                    (
                        (*target).to_owned(),
                        list.iter().map(|name| (*name).to_owned()).collect(),
                    )
                })
                .collect(),
            widen: BTreeMap::new(),
            built: Vec::new(),
            filters: Vec::new(),
        }
    }

    #[test]
    fn names_a_passing_step_never_reported_are_missing_from_their_target() {
        let step = filtered(
            &[
                ("ledger_core", &["tax::tests::a", "tax::tests::gone"]),
                ("totals", &["case"]),
            ],
            &[],
        );
        let stdout = "\nrunning 1 test\ntest tax::tests::a ... ok\n\ntest result: ok.\n\nrunning 1 test\ntest case::one ... ok\n\ntest result: ok.\n";
        let stderr = "     Running unittests src/lib.rs (target/debug/deps/ledger_core-1)\n     Running tests/totals.rs (target/debug/deps/totals-2)\n";
        let missing = missing_names(&step, &runners::tally(Kind::Cargo, stdout, stderr));
        assert_eq!(
            missing,
            BTreeMap::from([(
                "ledger_core".to_owned(),
                vec!["tax::tests::gone".to_owned()]
            )])
        );
    }

    #[test]
    fn quiet_output_and_go_packages_are_checked_by_what_they_report() {
        // `cargo test -q`: no names and no `Running` lines, only summaries.
        let step = filtered(&[("reports", &["stats::tests::a", "stats::tests::b"])], &[]);
        let quiet = |passed: usize| {
            runners::tally(
                Kind::Cargo,
                &format!(
                    "\nrunning {passed} tests\n..\ntest result: ok. {passed} passed; 0 failed; 0 ignored; 0 measured; 8 filtered out\n"
                ),
                "",
            )
        };
        assert!(missing_names(&step, &quiet(2)).is_empty());
        assert_eq!(missing_names(&step, &quiet(1)).len(), 1);
        // Go: a package where `-run` matched nothing names no test.
        let step = filtered(
            &[("./price", &["TestVat"]), ("./cart", &["TestCount"])],
            &[],
        );
        let tally = runners::tally(
            Kind::Go,
            "=== RUN   TestVat\n--- PASS: TestVat (0.00s)\nPASS\nok  \texample.com/shop/price\t0.01s\nok  \texample.com/shop/cart\t0.01s [no tests to run]\n",
            "",
        );
        assert_eq!(
            missing_names(&step, &tally),
            BTreeMap::from([("./cart".to_owned(), vec!["TestCount".to_owned()])])
        );
    }

    #[test]
    fn echoed_commands_count_test_names_instead_of_listing_them() {
        let step = filtered(
            &[("api", &["tests::a", "tests::b"])],
            &[
                "cargo", "test", "-p", "api", "--lib", "--", "tests::a", "tests::b", "--exact",
            ],
        );
        assert_eq!(
            echo(&step),
            "cargo test -p api --lib -- <2 test names> --exact"
        );
    }

    #[test]
    fn a_doctest_filter_that_matched_nothing_is_a_miss() {
        let step = Step {
            kind: StepKind::Doctests,
            argv: Vec::new(),
            names: BTreeMap::new(),
            widen: BTreeMap::new(),
            built: Vec::new(),
            filters: vec!["::total (line ".to_owned(), "price".to_owned()],
        };
        let outcome = |stdout: &str| Outcome {
            status: 0,
            run: None,
            tally: runners::tally(Kind::Cargo, stdout, "   Doc-tests probe\n"),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        let both = "\nrunning 2 tests\ntest src/lib.rs - Shop<T>::total (line 4) ... ok\ntest src/lib.rs - price (line 9) ... ok\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out\n";
        assert!(doc_misses(&step, &outcome(both)).is_empty());
        let one = "\nrunning 1 test\ntest src/lib.rs - price (line 9) ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out\n";
        assert_eq!(doc_misses(&step, &outcome(one)), ["::total (line "]);
        // Quiet output only counts, and two filters can match one doctest:
        // only a step that ran none is a miss.
        let quiet = "\nrunning 1 test\n.\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out\n";
        assert!(doc_misses(&step, &outcome(quiet)).is_empty());
        let none = "\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out\n";
        assert_eq!(doc_misses(&step, &outcome(none)).len(), 2);
    }

    fn runner_plan(kind: Kind, base: &[&str]) -> RunnerPlan {
        RunnerPlan {
            runner: kind,
            root: String::new(),
            cwd: String::new(),
            base: base.iter().map(|w| (*w).to_owned()).collect(),
            mode: Mode::Subset,
            reasons: Vec::new(),
            unit: kind.unit(),
            indexed: 4,
            selected: 1,
            targets: None,
            steps: Vec::new(),
            tests: Vec::new(),
            skipped: Vec::new(),
        }
    }

    #[test]
    fn nextest_exit_4_and_missing_names_widen_to_the_target() {
        let mut step = filtered(
            &[("demo-pkg", &["tests::vat_works", "tests::gone"])],
            &[
                "cargo",
                "nextest",
                "run",
                "-p",
                "demo-pkg",
                "--lib",
                "--",
                "tests::vat_works",
                "tests::gone",
                "--exact",
            ],
        );
        step.widen.insert(
            "demo-pkg".into(),
            vec!["-p".into(), "demo-pkg".into(), "--lib".into()],
        );
        let plan = runner_plan(Kind::Nextest, &["cargo", "nextest", "run", "--offline"]);

        // Exit 4 (`NO_TESTS_RUN`) with 0 tests run widens to the whole target.
        let exit4 = Outcome {
            status: 4,
            run: None,
            tally: runners::tally(
                Kind::Nextest,
                "",
                "     Summary [   0.010s] 0 tests run: 0 passed, 0 skipped\n",
            ),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        let (count, argv) = widening(&plan, &step, &exit4).expect("exit 4 should widen");
        assert_eq!(count, 2);
        assert_eq!(
            argv.join(" "),
            "cargo nextest run --offline -p demo-pkg --lib"
        );

        // Passing step where one test didn't report widens to its target.
        let partial = Outcome {
            status: 0,
            run: None,
            tally: runners::tally(
                Kind::Nextest,
                "",
                "        PASS [   0.004s] demo-pkg tests::vat_works\n     Summary [   0.020s] 1 test run: 1 passed, 0 skipped\n",
            ),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        let (count, argv) = widening(&plan, &step, &partial).expect("missing name should widen");
        assert_eq!(count, 1);
        assert_eq!(
            argv.join(" "),
            "cargo nextest run --offline -p demo-pkg --lib"
        );
    }

    #[test]
    fn js_and_rspec_zero_ran_widens_unless_tests_failed_errored_or_skipped() {
        let step = filtered(&[], &["bun", "test", "src/a.test.ts"]);
        let make = |kind: Kind, status: i32, out: &str, err: &str| {
            let plan = runner_plan(kind, &[kind.label()]);
            let outcome = Outcome {
                status,
                run: None,
                tally: runners::tally(kind, out, err),
                elapsed_ms: 0,
                shown: 0,
                raw: 0,
                unavailable: None,
            };
            file_runner_ran_zero(&plan, &step, &outcome)
        };

        // Zero tests matched -> MUST widen!
        assert!(make(Kind::Bun, 1, "", "bun test v1.1.38\n\n0 tests ran\n"));
        assert!(make(
            Kind::Vitest,
            0,
            " Test Files  no tests\n      Tests  no tests\n",
            ""
        ));
        assert!(make(
            Kind::Jest,
            1,
            "",
            "No tests found, exiting with code 1\n"
        ));
        assert!(make(
            Kind::NodeTest,
            0,
            "ℹ tests 0\nℹ pass 0\nℹ fail 0\nℹ skipped 0\n",
            ""
        ));
        assert!(make(Kind::Playwright, 1, "", "Error: No tests found.\n"));
        assert!(make(
            Kind::Rspec,
            0,
            "No examples found.\n\n0 examples, 0 failures\n",
            ""
        ));

        // Suite load error (Jest crash) or RSpec error outside examples -> MUST NOT widen!
        assert!(!make(
            Kind::Jest,
            1,
            "",
            "FAIL src/broken.test.ts\nTest Suites: 1 failed, 1 total\nTests:       0 total\n"
        ));
        assert!(!make(
            Kind::Rspec,
            1,
            "0 examples, 0 failures, 1 error occurred outside of examples\n",
            ""
        ));
        // Skipped tests -> tests WERE collected, MUST NOT widen!
        assert!(!make(
            Kind::Jest,
            0,
            "",
            "Tests:       2 skipped, 2 total\n"
        ));
        // Normal passing run -> MUST NOT widen!
        assert!(!make(
            Kind::Bun,
            0,
            "",
            "bun test v1.1.38\n 1 pass\nRan 1 test across 1 file. [1ms]\n"
        ));
    }

    #[test]
    fn deno_and_dart_zero_ran_widens_unless_failed_errored_or_skipped() {
        let make = |kind: Kind, base: &[&str], argv: &[&str], status: i32, out: &str, err: &str| {
            let step = filtered(&[], argv);
            let plan = runner_plan(kind, base);
            let outcome = Outcome {
                status,
                run: None,
                tally: runners::tally(kind, out, err),
                elapsed_ms: 0,
                shown: 0,
                raw: 0,
                unavailable: None,
            };
            file_runner_ran_zero(&plan, &step, &outcome)
        };

        // Deno zero-matched subsets MUST widen.
        assert!(make(
            Kind::DenoTest,
            &["deno", "test"],
            &["deno", "test", "tests/a_test.ts"],
            1,
            "",
            "error: No test modules found\n"
        ));
        assert!(make(
            Kind::DenoTest,
            &["deno", "test"],
            &["deno", "test", "tests/a_test.ts"],
            0,
            "ok | 0 passed | 0 failed (2ms)\n",
            ""
        ));
        // Deno load error, ignored tests, or passing tests MUST NOT widen.
        assert!(!make(
            Kind::DenoTest,
            &["deno", "test"],
            &["deno", "test", "tests/broken_test.ts"],
            1,
            "",
            "error: Module not found \"file:///broken_test.ts\"\n"
        ));
        assert!(!make(
            Kind::DenoTest,
            &["deno", "test"],
            &["deno", "test", "tests/a_test.ts"],
            0,
            "ok | 0 passed | 0 failed | 2 ignored (4ms)\n",
            ""
        ));
        assert!(!make(
            Kind::DenoTest,
            &["deno", "test"],
            &["deno", "test", "tests/a_test.ts"],
            0,
            "ok | 2 passed | 0 failed (8ms)\n",
            ""
        ));

        // Dart / Flutter zero-matched subsets MUST widen.
        assert!(make(
            Kind::DartTest,
            &["dart", "test"],
            &["dart", "test", "test/calc_test.dart"],
            79,
            "00:00 +0: No tests ran.\n",
            ""
        ));
        assert!(make(
            Kind::DartTest,
            &["flutter", "test"],
            &["flutter", "test", "test/widget_test.dart"],
            1,
            "No tests match regular expression \"foo\".\n",
            ""
        ));
        assert!(make(
            Kind::DartTest,
            &["dart", "test"],
            &["dart", "test", "test/calc_test.dart"],
            0,
            "00:00 +0: No tests were found.\n",
            ""
        ));
        // Dart load error, skipped tests, or passing tests MUST NOT widen.
        assert!(!make(
            Kind::DartTest,
            &["dart", "test"],
            &["dart", "test", "test/broken_test.dart"],
            1,
            "00:00 +0 -1: loading test/broken_test.dart [E]\nFailed to load \"test/broken_test.dart\": syntax error\n",
            ""
        ));
        assert!(!make(
            Kind::DartTest,
            &["dart", "test"],
            &["dart", "test", "test/calc_test.dart"],
            0,
            "00:01 +0 ~2: All tests skipped!\n",
            ""
        ));
        assert!(!make(
            Kind::DartTest,
            &["flutter", "test"],
            &["flutter", "test", "test/widget_test.dart"],
            0,
            "00:01 +3: All tests passed!\n",
            ""
        ));
    }

    #[test]
    fn polyglot_subsets_widen_unless_a_test_failed_or_the_build_broke() {
        let check = |kind: Kind, status: i32, out: &str, names: &[&str]| {
            let plan = runner_plan(kind, &[kind.label()]);
            let step = filtered(&[("*", names)], &[kind.label(), "selected"]);
            let outcome = Outcome {
                status,
                run: None,
                tally: runners::tally(kind, out, ""),
                elapsed_ms: 0,
                shown: 0,
                raw: 0,
                unavailable: None,
            };
            polyglot_mismatch(&plan, &step, &outcome)
        };
        // A filter the runner says matched nothing widens, whatever its
        // status, and so does a run that counted no test.
        for (kind, status, out) in [
            (
                Kind::Maven,
                1,
                "[ERROR] Failed to execute goal org.apache.maven.plugins:maven-surefire-plugin:3.2.5:test (default-test) on project billing: No tests matching pattern \"com.acme.TaxTest\" were executed! (Set -Dsurefire.failIfNoSpecifiedTests=false to ignore this error.) -> [Help 1]\n",
            ),
            (
                Kind::Gradle,
                1,
                "Execution failed for task ':test'.\n> No tests found for given includes: [com.acme.TaxTest](--tests filter)\n",
            ),
            (
                Kind::Dotnet,
                0,
                "No test matches the given testcase filter `FullyQualifiedName~Acme.CalcTests` in /r/bin/App.Tests.dll\n",
            ),
            (Kind::Phpunit, 0, "No tests executed!\n"),
            (Kind::Mix, 0, "There are no tests to run\n"),
            (Kind::Swift, 0, "warning: No matching test cases were run\n"),
            (
                Kind::Mix,
                0,
                "Finished in 0.01 seconds\n0 tests, 0 failures\n",
            ),
            (
                Kind::Swift,
                0,
                "\t Executed 0 tests, with 0 failures (0 unexpected) in 0.000 (0.000) seconds\n",
            ),
            (
                Kind::Dotnet,
                0,
                "Passed!  - Failed:     0, Passed:     0, Skipped:     0, Total:     0, Duration: 1 ms - App.Tests.dll (net8.0)\n",
            ),
        ] {
            let why = check(kind, status, out, &[]);
            assert_eq!(
                why,
                Some(format!(
                    "{} reported that no test matched the selection",
                    kind.label()
                )),
                "{out}"
            );
        }
        // A pass Justless cannot count says nothing about the selection.
        assert_eq!(
            check(Kind::Gradle, 0, "BUILD SUCCESSFUL in 1s\n", &[]).as_deref(),
            Some("gradle passed without a test count Justless could read")
        );
        // A selected class with no reported result widens; a nested class
        // reports for the class that holds it.
        let maven = "[INFO] Running com.acme.TaxTest$Inner\n[INFO] Tests run: 1, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.01 s -- in com.acme.TaxTest$Inner\n[INFO] Results:\n[INFO] Tests run: 1, Failures: 0, Errors: 0, Skipped: 0\n";
        assert_eq!(check(Kind::Maven, 0, maven, &["com.acme.TaxTest"]), None);
        assert_eq!(
            check(
                Kind::Maven,
                0,
                maven,
                &["com.acme.TaxTest", "com.acme.FeeTest"]
            )
            .as_deref(),
            Some(
                "maven reported no result for 1 of the selected classes, such as com.acme.FeeTest"
            )
        );
        let dotnet = "  Passed Acme.Tests.CalcTests+Nested.Adds [1 ms]\nPassed!  - Failed:     0, Passed:     1, Skipped:     0, Total:     1, Duration: 1 ms - App.Tests.dll (net8.0)\n";
        assert_eq!(
            check(Kind::Dotnet, 0, dotnet, &["Acme.Tests.CalcTests"]),
            None
        );
        assert!(check(Kind::Dotnet, 0, dotnet, &["Acme.Tests.Calc"]).is_some());
        // At the console logger's default verbosity only skipped and failed
        // tests are listed: the classes it names are not all that ran.
        let quiet = "  Skipped Acme.Tests.FeeTests.Slow [1 ms]\nPassed!  - Failed:     0, Passed:     1, Skipped:     1, Total:     2, Duration: 1 ms - App.Tests.dll (net8.0)\n";
        assert_eq!(
            check(
                Kind::Dotnet,
                0,
                quiet,
                &["Acme.Tests.CalcTests", "Acme.Tests.FeeTests"]
            ),
            None
        );
        // Failing tests and build errors are the runner's result: no widening.
        assert_eq!(
            check(
                Kind::Mix,
                2,
                "  1) test adds (CalcTest)\n\n1 test, 1 failure\n",
                &[]
            ),
            None
        );
        assert_eq!(
            check(
                Kind::Maven,
                1,
                "[ERROR] COMPILATION ERROR : \n[ERROR] Tax.java:[3,1] cannot find symbol\n",
                &[]
            ),
            None
        );
        // A failing status with tests counted stands as the runner's result.
        assert_eq!(
            check(Kind::Phpunit, 1, "OK (2 tests, 2 assertions)\n", &[]),
            None
        );
        // Unfiltered steps and other runners are left to their own checks.
        let plan = runner_plan(Kind::Mix, &["mix", "test"]);
        let mut full = filtered(&[], &["mix", "test"]);
        full.kind = StepKind::Full;
        let outcome = Outcome {
            status: 0,
            run: None,
            tally: runners::tally(Kind::Mix, "There are no tests to run\n", ""),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        assert_eq!(polyglot_mismatch(&plan, &full, &outcome), None);
        let pytest = runner_plan(Kind::Pytest, &["pytest"]);
        let step = filtered(&[], &["pytest", "tests/test_a.py"]);
        assert_eq!(polyglot_mismatch(&pytest, &step, &outcome), None);

        assert!(ran_as(Kind::Swift, "CalcTests", "CalcTests.CalcTests"));
        assert!(!ran_as(Kind::Maven, "TaxTest", "com.acme.TaxTest"));
        assert!(ran_as(
            Kind::Gradle,
            "com.acme.TaxTest$Inner",
            "com.acme.TaxTest"
        ));
        assert!(ran_as(
            Kind::Gradle,
            "com.acme.TaxTest.Nested",
            "com.acme.TaxTest"
        ));
        assert!(!ran_as(
            Kind::Gradle,
            "com.acme.TaxTestOther",
            "com.acme.TaxTest"
        ));
    }

    #[test]
    fn mocha_minitest_and_zig_zero_ran_widens_unless_failed_errored_or_skipped() {
        let check = |kind: Kind, status: i32, out: &str, err: &str| {
            let plan = runner_plan(kind, &[kind.label()]);
            let step = filtered(&[], &[kind.label(), "target"]);
            let outcome = Outcome {
                status,
                run: None,
                tally: runners::tally(kind, out, err),
                elapsed_ms: 0,
                shown: 0,
                raw: 0,
                unavailable: None,
            };
            file_runner_ran_zero(&plan, &step, &outcome)
        };

        // Zero tests matched -> MUST widen!
        assert!(check(Kind::Mocha, 0, "  0 passing (1ms)\n", ""));
        assert!(check(
            Kind::Mocha,
            1,
            "",
            "Error: No test files found: \"test\"\n"
        ));
        assert!(check(
            Kind::Minitest,
            0,
            "0 runs, 0 assertions, 0 failures, 0 errors, 0 skips\n",
            ""
        ));
        assert!(check(Kind::ZigTest, 0, "", "All 0 tests passed.\n"));
        assert!(check(
            Kind::ZigTest,
            0,
            "",
            "0 passed; 0 skipped; 0 failed.\n"
        ));

        // Passing, failing, skipped, or compile errors -> MUST NOT widen!
        assert!(!check(Kind::Mocha, 0, "  2 passing (5ms)\n", ""));
        assert!(!check(
            Kind::Mocha,
            1,
            "  0 passing (1ms)\n  1 failing\n\n  1) before all hook:\n",
            ""
        ));
        assert!(!check(
            Kind::Minitest,
            0,
            "1 runs, 0 assertions, 0 failures, 0 errors, 1 skips\n",
            ""
        ));
        assert!(!check(
            Kind::Minitest,
            1,
            "1 runs, 1 assertions, 1 failures, 0 errors, 0 skips\n",
            ""
        ));
        assert!(!check(Kind::ZigTest, 0, "", "All 1 tests passed.\n"));
        assert!(!check(
            Kind::ZigTest,
            1,
            "",
            "src/billing.zig:4:5: error: syntax error\n"
        ));
    }

    #[test]
    fn bazel_zero_ran_and_missed_targets_widen_unless_failed_errored_or_skipped() {
        let make = |selected: usize, status: i32, out: &str, err: &str| {
            let mut plan = runner_plan(Kind::BazelTest, &["bazel", "test", "//..."]);
            plan.selected = selected;
            let step = filtered(&[], &["bazel", "test", "//lib:math_test"]);
            let outcome = Outcome {
                status,
                run: None,
                tally: runners::tally(Kind::BazelTest, out, err),
                elapsed_ms: 0,
                shown: 0,
                raw: 0,
                unavailable: None,
            };
            (
                file_runner_ran_zero(&plan, &step, &outcome),
                file_runner_missed(&plan, &step, &outcome),
            )
        };

        // Zero tests found (Bazel exit 4 or `Executed 0 out of 0`) -> MUST widen!
        assert_eq!(
            make(
                1,
                4,
                "",
                "INFO: No test targets were found, yet testing was requested\n"
            ),
            (true, None)
        );
        assert_eq!(
            make(1, 0, "Executed 0 out of 0 tests: 0 tests pass.\n", ""),
            (true, Some((0, 1)))
        );

        // Passing with fewer targets reported than selected -> MUST widen via `file_runner_missed`!
        assert_eq!(
            make(
                2,
                0,
                "//lib:math_test PASSED in 0.1s\nExecuted 1 out of 1 test: 1 test passes.\n",
                ""
            ),
            (false, Some((1, 2)))
        );

        // Passing (fresh or all cached) or flaky with all selected targets -> MUST NOT widen!
        assert_eq!(
            make(
                2,
                0,
                "//lib:math_test (cached) PASSED in 0.1s\n//app:app_test (cached) PASSED in 0.1s\nExecuted 0 out of 2 tests: 2 tests pass.\n",
                ""
            ),
            (false, None)
        );
        assert_eq!(
            make(
                2,
                0,
                "//lib:math_test PASSED in 0.1s\n//app:net_test FLAKY, failed in 1 out of 3 in 0.4s\nExecuted 2 out of 2 tests: 1 test passes and 1 was flaky.\n",
                ""
            ),
            (false, None)
        );

        // Skipped target -> target WAS matched, MUST NOT widen!
        assert_eq!(
            make(
                1,
                0,
                "//app:linux_test SKIPPED\nExecuted 0 out of 1 test: 1 was skipped.\n",
                ""
            ),
            (false, None)
        );

        // `FAILED TO BUILD`, compile error, test failure, or TIMEOUT -> NEVER widen!
        assert_eq!(
            make(
                1,
                1,
                "//lib:math_test FAILED TO BUILD\nExecuted 0 out of 1 test: 1 fails to build.\n",
                ""
            ),
            (false, None)
        );
        assert_eq!(
            make(
                1,
                1,
                "",
                "ERROR: /ws/lib/BUILD.bazel:3:11: Compiling lib/math.cc failed: (Exit 1)\nERROR: Build did NOT complete successfully\n"
            ),
            (false, None)
        );
        assert_eq!(
            make(
                1,
                3,
                "//app:app_test FAILED in 0.4s\nExecuted 1 out of 1 test: 1 fails locally.\n",
                ""
            ),
            (false, None)
        );
        assert_eq!(
            make(
                1,
                3,
                "//app:slow_test TIMEOUT in 60.0s\nExecuted 1 out of 1 test: 1 fails locally.\n",
                ""
            ),
            (false, None)
        );
    }

    #[test]
    fn dry_run_json_is_structured_and_deterministic_for_all_25_runner_kinds() {
        let kinds = Kind::all();
        assert_eq!(kinds.len(), 25);

        let runners: Vec<RunnerPlan> = kinds
            .into_iter()
            .map(|kind| {
                let mut rp = runner_plan(kind, &[kind.label()]);
                rp.steps.push(Step {
                    kind: StepKind::Filtered,
                    argv: vec![kind.label().to_owned(), "sample_target".to_owned()],
                    names: BTreeMap::new(),
                    widen: BTreeMap::new(),
                    built: Vec::new(),
                    filters: Vec::new(),
                });
                rp
            })
            .collect();

        let plan = Plan {
            version: 1,
            base: "HEAD abc1234".into(),
            note: None,
            changes: vec![selection::Note {
                subject: "src/lib.rs".into(),
                detail: "modified".into(),
            }],
            seeds: vec![selection::Note {
                subject: "calc [function] src/lib.rs:1-3".into(),
                detail: "changed src/lib.rs:2".into(),
            }],
            ignored: Vec::new(),
            runners,
        };

        let first = serde_json::to_string_pretty(&plan).expect("first JSON serialization");
        let second = serde_json::to_string_pretty(&plan).expect("second JSON serialization");
        assert_eq!(first, second, "dry-run JSON must be strictly deterministic");

        let parsed: Value = serde_json::from_str(&first).expect("valid JSON");
        assert_eq!(parsed["version"], json!(1));
        assert_eq!(parsed["base"], json!("HEAD abc1234"));
        assert!(parsed.get("note").is_none());
        let arr = parsed["runners"].as_array().expect("runners array");
        assert_eq!(arr.len(), 25);
        let mut seen_tags = BTreeSet::new();
        for (kind, entry) in Kind::all().into_iter().zip(arr) {
            let tag = entry["runner"].as_str().expect("runner string");
            assert!(seen_tags.insert(tag.to_owned()), "duplicate tag {tag}");
            assert_eq!(entry["mode"], json!("subset"));
            assert_eq!(entry["unit"], json!(kind.unit()));
            assert_eq!(entry["indexed"], json!(4));
            assert_eq!(entry["selected"], json!(1));
            assert!(entry["steps"].is_array());
            assert!(entry["reasons"].is_array());
            assert!(entry["tests"].is_array());
            assert!(entry["skipped"].is_array());
            // Verify every runner kind also renders cleanly via `runner_line`.
            let rendered = runner_line(&runner_plan(kind, &[kind.label()]));
            assert!(
                rendered.contains(kind.label()),
                "runner_line missing label for {kind:?}: {rendered}"
            );
        }
        assert_eq!(seen_tags.len(), 25);
    }

    #[test]
    fn ctest_and_sbt_widening_catches_zero_and_missing_names_without_masking_failures() {
        let check =
            |kind: Kind, base: &[&str], selected: &[&str], status: i32, out: &str, err: &str| {
                let plan = runner_plan(kind, base);
                let step = filtered(&[("*", selected)], base);
                let outcome = Outcome {
                    status,
                    run: None,
                    tally: runners::tally(kind, out, err),
                    elapsed_ms: 0,
                    shown: 0,
                    raw: 0,
                    unavailable: None,
                };
                polyglot_mismatch(&plan, &step, &outcome)
            };

        // CTest: `No tests were found!!!` (exit 0 or `--no-tests=error` exit 8) widens!
        assert!(
            check(
                Kind::Ctest,
                &["ctest"],
                &["math_test"],
                0,
                "Test project /tmp/b\nNo tests were found!!!\n",
                "",
            )
            .is_some()
        );
        assert!(
            check(
                Kind::Ctest,
                &["ctest", "--no-tests=error"],
                &["math_test"],
                8,
                "Test project /tmp/b\nNo tests were found!!!\n",
                "",
            )
            .is_some()
        );
        // CTest: missing one of two selected tests widens!
        assert!(
            check(
                Kind::Ctest,
                &["ctest"],
                &["math_test", "billing_test"],
                0,
                "1/1 Test #1: math_test ...   Passed    0.01 sec\n100% tests passed, 0 tests failed out of 1\n",
                "",
            )
            .is_some()
        );
        // CTest: exact match required (`math` must NOT count as `math.extra`).
        assert!(
            check(
                Kind::Ctest,
                &["ctest"],
                &["math"],
                0,
                "1/1 Test #1: math.extra ...   Passed    0.01 sec\n100% tests passed, 0 tests failed out of 1\n",
                "",
            )
            .is_some()
        );
        // CTest: passing all selected tests (including skipped) does NOT widen.
        assert_eq!(
            check(
                Kind::Ctest,
                &["ctest"],
                &["math_test", "linux_only"],
                0,
                "1/2 Test #1: math_test ...   Passed    0.01 sec\n2/2 Test #2: linux_only ...***Skipped   0.00 sec\n100% tests passed, 0 tests failed out of 2\n",
                "",
            ),
            None
        );
        // CTest: failing test, timeout, Not Run, or regex error MUST NOT widen!
        assert_eq!(
            check(
                Kind::Ctest,
                &["ctest"],
                &["math_test"],
                8,
                "1/1 Test #1: math_test ...***Failed    0.01 sec\n0% tests passed, 1 tests failed out of 1\nThe following tests FAILED:\n\t  1 - math_test (Failed)\n",
                "",
            ),
            None
        );
        assert_eq!(
            check(
                Kind::Ctest,
                &["ctest"],
                &["math_test"],
                8,
                "",
                "RegularExpression::compile(): Nested *?+.\nErrors while running CTest\n",
            ),
            None
        );

        // sbt: `No tests to run`, `Total 0`, or missing selected suite widens!
        assert!(
            check(
                Kind::Sbt,
                &["sbt", "test"],
                &["com.acme.TaxSpec"],
                0,
                "[info] No tests to run for Test / testOnly\n",
                "",
            )
            .is_some()
        );
        assert!(
            check(
                Kind::Sbt,
                &["sbt", "test"],
                &["com.acme.TaxSpec", "com.acme.FeeSpec"],
                0,
                "[info] TaxSpec:\n[info] - computes vat\n[info] Passed: Total 1, Failed 0, Errors 0, Passed 1\n",
                "",
            )
            .is_some()
        );
        // sbt: passing ScalaTest simple name or MUnit FQCN does NOT widen!
        assert_eq!(
            check(
                Kind::Sbt,
                &["sbt", "test"],
                &["com.acme.TaxSpec"],
                0,
                "[info] TaxSpec:\n[info] - computes vat\n[info] Passed: Total 1, Failed 0, Errors 0, Passed 1\n",
                "",
            ),
            None
        );
        assert_eq!(
            check(
                Kind::Sbt,
                &["sbt", "test"],
                &["com.acme.TaxSuite"],
                0,
                "[info] com.acme.TaxSuite:\n[info] + computes vat 0.01s\n[info] Passed: Total 1, Failed 0, Errors 0, Passed 1\n",
                "",
            ),
            None
        );
        // sbt: test failure or compile error MUST NOT widen!
        assert_eq!(
            check(
                Kind::Sbt,
                &["sbt", "test"],
                &["com.acme.TaxSpec"],
                1,
                "[error] Failed: Total 1, Failed 1, Errors 0, Passed 0\n[error] Failed tests:\n[error] \tcom.acme.TaxSpec\n",
                "",
            ),
            None
        );
        assert_eq!(
            check(
                Kind::Sbt,
                &["sbt", "test"],
                &["com.acme.TaxSpec"],
                1,
                "[error] src/main/scala/com/acme/Tax.scala:2:1: not found\n[error] (Compile / compileIncremental) Compilation failed\n",
                "",
            ),
            None
        );
    }

    #[test]
    fn pytest_go_json_and_cargo_multi_target_widening_behave_soundly() {
        // 1. pytest collected_none catches both exit 5 and plugin-overridden exit 0 `no tests ran`.
        let pt_exit5 = Outcome {
            status: 5,
            run: None,
            tally: runners::tally(Kind::Pytest, "==== no tests ran in 0.01s ====\n", ""),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        assert!(pytest_collected_none(&pt_exit5));
        let pt_exit0_empty = Outcome {
            status: 0,
            run: None,
            tally: runners::tally(Kind::Pytest, "==== no tests ran in 0.01s ====\n", ""),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        assert!(pytest_collected_none(&pt_exit0_empty));
        let pt_ran_ok = Outcome {
            status: 0,
            run: None,
            tally: runners::tally(Kind::Pytest, "==== 1 passed in 0.01s ====\n", ""),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        assert!(!pytest_collected_none(&pt_ran_ok));

        // 2. go test -json + top-level skip: reported tests are NOT falsely widened,
        //    while genuinely missing tests widen their package cleanly.
        let mut go_step = filtered(
            &[
                ("./price", &["TestVat", "TestSkip"]),
                ("./cart", &["TestMissing"]),
            ],
            &[
                "go",
                "test",
                "-json",
                "./price",
                "./cart",
                "-run",
                "^(TestMissing|TestSkip|TestVat)$",
            ],
        );
        go_step
            .widen
            .insert("./price".into(), vec!["./price".into()]);
        go_step.widen.insert("./cart".into(), vec!["./cart".into()]);
        let go_plan = runner_plan(Kind::Go, &["go", "test", "-json", "./..."]);
        let go_outcome = Outcome {
            status: 0,
            run: None,
            tally: runners::tally(
                Kind::Go,
                concat!(
                    "{\"Action\":\"pass\",\"Package\":\"example.com/shop/price\",\"Test\":\"TestVat/sub\"}\n",
                    "{\"Action\":\"pass\",\"Package\":\"example.com/shop/price\",\"Test\":\"TestVat\"}\n",
                    "{\"Action\":\"skip\",\"Package\":\"example.com/shop/price\",\"Test\":\"TestSkip\"}\n",
                    "{\"Action\":\"pass\",\"Package\":\"example.com/shop/price\"}\n",
                    "{\"Action\":\"pass\",\"Package\":\"example.com/shop/cart\"}\n",
                ),
                "",
            ),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        let (count, argv) =
            widening(&go_plan, &go_step, &go_outcome).expect("missing cart test should widen");
        assert_eq!(count, 1);
        assert_eq!(argv, ["go", "test", "-json", "./cart"]);

        // 3. Cargo widening with merged lib + bin flags preserves both targets.
        let mut cargo_step = filtered(
            &[("api", &["bin_case", "lib_case"])],
            &[
                "cargo", "test", "-p", "api", "--bin", "api", "--lib", "--", "bin_case",
                "lib_case", "--exact",
            ],
        );
        cargo_step.widen.insert(
            "api".into(),
            vec![
                "-p".into(),
                "api".into(),
                "--bin".into(),
                "api".into(),
                "--lib".into(),
            ],
        );
        let cargo_plan = runner_plan(Kind::Cargo, &["cargo", "test", "--offline"]);
        let cargo_outcome = Outcome {
            status: 0,
            run: None,
            tally: runners::tally(
                Kind::Cargo,
                "\nrunning 1 test\ntest lib_case ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
                "     Running unittests src/lib.rs (target/debug/deps/api-1)\n",
            ),
            elapsed_ms: 0,
            shown: 0,
            raw: 0,
            unavailable: None,
        };
        let (count, argv) = widening(&cargo_plan, &cargo_step, &cargo_outcome)
            .expect("missing bin_case should widen");
        assert_eq!(count, 1);
        assert_eq!(
            argv,
            [
                "cargo",
                "test",
                "--offline",
                "-p",
                "api",
                "--bin",
                "api",
                "--lib"
            ]
        );
    }
}
