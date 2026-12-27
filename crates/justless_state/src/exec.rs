//! `justless exec`: run a short script over data too large to read, so that only what
//! the script prints reaches the agent. The streams go through the same capture as
//! `run`, which archives them under a run ID and bounds each preview.
//!
//! This isolates output, not code: scripts run with the caller's permissions.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Arg, ArgMatches};
use regex::Regex;

use crate::capture::{self, Shape};
use justless_core::workspace::Workspace;

/// Largest script read from stdin. Data belongs in `--file`.
const STDIN_LIMIT: u64 = 1024 * 1024;
/// Largest stdout read into memory for `logview` / `stacktrace` shaping.
const TEXT_SHAPE_LIMIT: u64 = 2 * 1024 * 1024;
/// Time between SIGINT and SIGKILL once the limit passes.
const GRACE: Duration = Duration::from_secs(2);
/// How long processes the script left running, such as the reader of `> >(sort)`, may
/// keep writing after it exits.
const DRAIN: Duration = Duration::from_secs(2);
const LANGUAGES: &str = "sh, bash, python3, node, ruby, perl, deno, bun";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lang {
    Sh,
    Bash,
    Python3,
    Node,
    Ruby,
    Perl,
    Deno,
    Bun,
}

impl Lang {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "sh" => Self::Sh,
            "bash" => Self::Bash,
            "python3" | "python" => Self::Python3,
            "node" | "js" => Self::Node,
            "ruby" => Self::Ruby,
            "perl" => Self::Perl,
            "deno" => Self::Deno,
            "bun" => Self::Bun,
            _ => return None,
        })
    }

    /// The language of an interpreter named on a `#!` line.
    fn from_interpreter(name: &str) -> Option<Self> {
        Some(match name {
            "sh" | "dash" | "ash" => Self::Sh,
            "bash" => Self::Bash,
            "python" | "python3" => Self::Python3,
            _ if name.strip_prefix("python3.").is_some_and(|minor| {
                !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit())
            }) =>
            {
                Self::Python3
            }
            "node" | "nodejs" => Self::Node,
            "ruby" => Self::Ruby,
            "perl" => Self::Perl,
            "deno" => Self::Deno,
            "bun" => Self::Bun,
            _ => return None,
        })
    }

    fn from_extension(path: &Path) -> Option<Self> {
        Some(match path.extension()?.to_str()? {
            "sh" => Self::Sh,
            "bash" => Self::Bash,
            "py" => Self::Python3,
            "js" | "mjs" | "cjs" => Self::Node,
            "rb" => Self::Ruby,
            "pl" => Self::Perl,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Self::Sh => "sh",
            Self::Bash => "bash",
            Self::Python3 => "python3",
            Self::Node => "node",
            Self::Ruby => "ruby",
            Self::Perl => "perl",
            Self::Deno => "deno",
            Self::Bun => "bun",
        }
    }

    /// The extension of an inline script saved in the run directory.
    fn extension(self) -> &'static str {
        match self {
            Self::Sh | Self::Bash => "sh",
            Self::Python3 => "py",
            Self::Node => "js",
            Self::Ruby => "rb",
            Self::Perl => "pl",
            Self::Deno | Self::Bun => "ts",
        }
    }

    /// Programs to look for on `PATH`, in order.
    fn candidates(self) -> &'static [&'static str] {
        match self {
            Self::Sh => &["sh"],
            Self::Bash => &["bash"],
            Self::Python3 => &["python3", "python"],
            Self::Node => &["node"],
            Self::Ruby => &["ruby"],
            Self::Perl => &["perl"],
            Self::Deno => &["deno"],
            Self::Bun => &["bun"],
        }
    }

    /// Arguments placed before the script path: the options on the script's `#!`
    /// line, which for Deno and Bun replace the default `run` options.
    fn prefix(self, options: &[String]) -> Vec<String> {
        match self {
            Self::Deno | Self::Bun if options.first().is_some_and(|word| word == "run") => {
                options.to_vec()
            }
            Self::Deno if options.is_empty() => ["run", "--allow-all", "--quiet"]
                .map(str::to_owned)
                .to_vec(),
            Self::Deno | Self::Bun => std::iter::once("run".to_owned())
                .chain(options.iter().cloned())
                .collect(),
            _ => options.to_vec(),
        }
    }
}

pub use justless_core::text::Shebang;

pub fn command() -> clap::Command<'static> {
    clap::Command::new("exec")
        .about("Run a short script over large data and keep only what it prints")
        .arg(
            Arg::new("code")
                .value_name("CODE")
                .allow_invalid_utf8(true)
                .conflicts_with("script")
                .help("Script text, or - to read it from stdin"),
        )
        .arg(
            Arg::new("script")
                .long("script")
                .value_name("FILE")
                .allow_invalid_utf8(true)
                .help("Run an existing script file in place"),
        )
        .arg(
            Arg::new("lang")
                .long("lang")
                .value_name("LANG")
                .possible_values([
                    "sh", "bash", "python3", "python", "node", "js", "ruby", "perl", "deno", "bun",
                ])
                .help("Interpreter; otherwise taken from a #! line or the --script extension"),
        )
        .arg(
            Arg::new("file")
                .long("file")
                .value_name("PATH")
                .multiple_occurrences(true)
                .allow_invalid_utf8(true)
                .help("Hand an input to the script by path (repeatable); the first is also JUSTLESS_FILE"),
        )
        .arg(
            Arg::new("intent")
                .long("intent")
                .value_name("TEXT")
                .help("Show the stdout lines most relevant to TEXT when output exceeds the preview; print one record per line"),
        )
        .arg(
            Arg::new("timeout")
                .long("timeout")
                .value_name("SECONDS")
                .default_value("60")
                .help("Stop the script and everything it started after this many seconds (0: no limit)"),
        )
        .arg(
            Arg::new("max-bytes")
                .long("max-bytes")
                .value_name("N")
                .help("Maximum preview bytes per stream (default 4096)"),
        )
        .arg(
            Arg::new("args")
                .value_name("ARGS")
                .multiple_values(true)
                .last(true)
                .allow_invalid_utf8(true)
                .help("Arguments for the script, after the --file paths"),
        )
}

/// Where the script comes from.
enum Script {
    /// Code from the command line or stdin, saved in the run directory before it runs.
    Inline(Vec<u8>),
    /// An existing file, run in place, with its first bytes for a `#!` line.
    File { path: PathBuf, head: Vec<u8> },
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<i32> {
    let max_bytes = if matches.is_present("max-bytes") {
        justless_core::cli_args::read_num(matches, "max-bytes", 512)?
    } else {
        workspace.settings()?.max_output_bytes
    };
    let seconds: u64 = matches
        .value_of("timeout")
        .unwrap_or("60")
        .parse()
        .map_err(|_| anyhow!("--timeout expects a whole number of seconds"))?;
    let timeout = (seconds > 0).then(|| Duration::from_secs(seconds));
    let intent = matches.value_of("intent");
    if let Some(intent) = intent {
        ensure!(
            !justless_core::focus::terms(intent).is_empty(),
            "--intent needs a word other than common words such as \"the\" or \"what\""
        );
    }

    let (script, code_on_stdin) = load(matches)?;
    let shebang = Shebang::parse(match &script {
        Script::Inline(code) => code,
        Script::File { head, .. } => head,
    });
    let lang = language(matches, shebang.as_ref(), &script)?;
    // The options and variables on a `#!` line apply when it names the language that
    // runs, as they would if the file were run directly.
    let shebang = shebang
        .filter(|line| Lang::from_interpreter(&line.program) == Some(lang))
        .unwrap_or_default();
    let interpreter = find_on_path(lang.candidates()).with_context(|| {
        let candidates = lang.candidates();
        if candidates.len() > 1 {
            format!(
                "{} is not on PATH (tried {})",
                lang.label(),
                candidates.join(", ")
            )
        } else {
            format!("{} is not on PATH", lang.label())
        }
    })?;
    let mut files = Vec::new();
    for given in matches.values_of_os("file").into_iter().flatten() {
        let path = std::path::absolute(given)
            .and_then(|path| fs::metadata(&path).map(|_| path))
            .with_context(|| format!("--file {}", Path::new(given).display()))?;
        files.push((given, path));
    }
    let extra: Vec<&OsStr> = matches.values_of_os("args").into_iter().flatten().collect();

    // Runs over the same inputs share a key, so a later success supersedes the failed
    // attempts before it. The code and the intent are left out for that reason.
    let mut key: Vec<OsString> = vec!["exec".into(), lang.label().into()];
    key.extend(files.iter().map(|(given, _)| given.to_os_string()));
    key.push("--".into());
    key.extend(extra.iter().map(|arg| arg.to_os_string()));

    // A script that did not come from stdin can read piped input, as in
    // `curl … | justless exec …`. A terminal is never handed over: the script runs
    // outside the terminal's foreground process group.
    let pass_stdin = !code_on_stdin && !io::stdin().is_terminal();
    let timed_out = Cell::new(false);
    let left_running = Cell::new(false);
    let exit_status = Cell::new(None);
    let run_id = RefCell::new(String::new());
    let spawn = |directory: &Path, stdout: Stdio, stderr: Stdio| -> Result<i32> {
        if let Some(name) = directory.file_name() {
            *run_id.borrow_mut() = name.to_string_lossy().into_owned();
        }
        let path = match &script {
            Script::Inline(code) => {
                let path = directory.join(format!("script.{}", lang.extension()));
                write_private(&path, code).context("save the script")?;
                if lang == Lang::Node {
                    // Without this, a root package.json declaring "type": "module" would
                    // make `require` unavailable to the saved script.
                    write_private(&directory.join("package.json"), b"{}\n")
                        .context("save the script")?;
                }
                // Every traceback frame repeats this path, so it is kept short.
                relative(&path, &workspace.cwd, &workspace.root)
            }
            Script::File { path, .. } => path.clone(),
        };
        let mut command = Command::new(&interpreter);
        command
            .args(lang.prefix(&shebang.options))
            .arg(&path)
            .args(files.iter().map(|(_, path)| path))
            .args(&extra)
            .current_dir(&workspace.cwd)
            .stdin(if pass_stdin {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .stdout(stdout)
            .stderr(stderr);
        if std::env::var_os("NO_COLOR").is_none() {
            command.env("NO_COLOR", "1");
        }
        command.envs(shebang.env.iter().map(|(name, value)| (name, value)));
        match files.first() {
            Some((_, path)) => command.env("JUSTLESS_FILE", path),
            None => command.env_remove("JUSTLESS_FILE"),
        };
        let outcome =
            supervise(command, timeout).with_context(|| format!("start {}", lang.label()))?;
        timed_out.set(outcome.expired);
        left_running.set(outcome.left_running);
        let code = if outcome.expired {
            124
        } else {
            capture::exit_code(outcome.status)
        };
        exit_status.set(Some(code));
        Ok(code)
    };
    let session = std::env::var("JUSTLESS_SESSION").unwrap_or_else(|_| "terminal".into());
    let justless = workspace.justless();
    let workspace_root = workspace.root.clone();
    let settings = workspace.settings()?;
    let json_grouping = settings.json_grouping;
    let lossless_only = settings.lossless_only;
    let intent_owned = intent.map(str::to_owned);
    let exit_status_ref = &exit_status;
    let status = capture::execute_shaped(
        workspace,
        &key,
        Shape {
            max_bytes,
            raw: false,
            session: &session,
            subagent: None,
            // The output is the answer the script was written for, so it is never
            // collapsed into a notice that it matches an earlier run.
            fresh: true,
            window: false,
            // Hooks pass `exec` through, so its runs are not hook-routed, but the agent
            // reads its output the way it reads a hook-routed run's.
            hook: false,
            agent_footer: true,
            family: Some(format!("exec {}", lang.label())),
            merge: false,
            // Shape long redacted stdout via lossless deep-schema `jsonview`,
            // `tableview`, `csvview`, unified diffs, 15-ecosystem `deptree`,
            // `buildkit`, structured `logview` folding (JSON/Serilog CLEF/OTLP/
            // klog/logfmt/Rust tracing/env_logger/Python uvicorn/gunicorn/
            // structlog/CLF), 12-runtime `stacktrace` collapsing (including
            // Swift/Apple and native C/C++ ASan/TSan/UBSan/GDB), failure-first
            // diagnostics, dedup-aware `--intent` ranking, or whole-line
            // `focus::outline`.
            stdout_preview: Some(Box::new(move |stdout: &Path, id: &str| {
                shape_stdout_with_mode(
                    stdout,
                    id,
                    max_bytes,
                    intent_owned.as_deref(),
                    &workspace_root,
                    &justless,
                    json_grouping,
                    lossless_only,
                    exit_status_ref.get(),
                )
            })),
            spawn: Some(Box::new(spawn)),
        },
    )?;
    if timed_out.get() {
        eprintln!("[justless] stopped at --timeout {seconds}s");
    } else if left_running.get() {
        // A verbatim success prints no footer, so the notice names the run itself.
        eprintln!(
            "[justless {}] stopped processes the script left running; output they had not written is missing",
            run_id.borrow()
        );
    }
    Ok(status)
}

/// Reads the script and whether it came from stdin. Stdin is read only for an
/// explicit `-`, so piped data is never run as code.
fn load(matches: &ArgMatches) -> Result<(Script, bool)> {
    if let Some(file) = matches.value_of_os("script") {
        let path = std::path::absolute(file)
            .with_context(|| format!("--script {}", Path::new(file).display()))?;
        let metadata = fs::metadata(&path)
            .with_context(|| format!("--script {}", Path::new(file).display()))?;
        ensure!(
            !metadata.is_dir(),
            "--script {} is a directory",
            Path::new(file).display()
        );
        let mut head = Vec::new();
        File::open(&path)
            .and_then(|file| file.take(256).read_to_end(&mut head))
            .with_context(|| format!("--script {}", Path::new(file).display()))?;
        return Ok((Script::File { path, head }, false));
    }
    let Some(code) = matches.value_of_os("code") else {
        bail!("pass the script as an argument, as - to read it from stdin, or with --script FILE");
    };
    if code == "-" {
        let mut code = Vec::new();
        io::stdin()
            .lock()
            .take(STDIN_LIMIT + 1)
            .read_to_end(&mut code)
            .context("read the script from stdin")?;
        ensure!(!code.is_empty(), "the script on stdin is empty");
        ensure!(
            code.len() as u64 <= STDIN_LIMIT,
            "the script on stdin exceeds 1 MiB; hand data to it with --file"
        );
        return Ok((Script::Inline(code), true));
    }
    let bytes = code.as_encoded_bytes();
    ensure!(!bytes.is_empty(), "the script is empty");
    // `justless exec --lang python3 analyze.py` would otherwise run the file name as code.
    if !bytes.iter().any(u8::is_ascii_whitespace) && Path::new(code).is_file() {
        let name = code.to_string_lossy();
        bail!("{name} is a file; run it with --script {name}");
    }
    Ok((Script::Inline(bytes.to_vec()), false))
}

/// `--lang`, then a `#!` line naming a supported interpreter, then the extension of a
/// `--script` file. Justless never guesses from the code itself.
fn language(matches: &ArgMatches, shebang: Option<&Shebang>, script: &Script) -> Result<Lang> {
    if let Some(name) = matches.value_of("lang") {
        return Lang::parse(name).with_context(|| format!("unknown language {name}"));
    }
    if let Some(line) = shebang {
        return Lang::from_interpreter(&line.program)
            .with_context(|| format!("the #! line names {}; pass --lang", line.program));
    }
    if let Script::File { path, .. } = script
        && let Some(lang) = Lang::from_extension(path)
    {
        return Ok(lang);
    }
    bail!("name the language with --lang ({LANGUAGES}) or start the script with #!")
}

/// `path` relative to the working directory when both lie under the root, as in
/// `.justless/runs/run-…/script.py` or `../.justless/…`. Otherwise `path` itself.
fn relative(path: &Path, cwd: &Path, root: &Path) -> PathBuf {
    let (Ok(inside), Ok(depth)) = (path.strip_prefix(root), cwd.strip_prefix(root)) else {
        return path.to_owned();
    };
    let up: PathBuf = depth.components().map(|_| Component::ParentDir).collect();
    up.join(inside)
}

/// Looks up an interpreter the way a shell does, returning the absolute path to run.
fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    names.iter().find_map(|name| {
        std::env::split_paths(&path).find_map(|directory| {
            let directory = if directory.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                directory
            };
            let mut candidates = vec![directory.join(name)];
            if cfg!(windows) {
                for ext in ["exe", "cmd", "bat"] {
                    candidates.push(directory.join(format!("{name}.{ext}")));
                }
            }
            candidates
                .into_iter()
                .find(|candidate| executable(candidate))
                .and_then(|candidate| std::path::absolute(candidate).ok())
        })
    })
}

fn executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

/// The processes a script started, as far as Justless can reach them.
trait Group {
    /// Sends `signal` to every process in the group; false when it cannot be sent.
    fn signal(&mut self, signal: &str) -> bool;
    /// Whether any process is left in the group.
    fn occupied(&mut self) -> bool;
    /// Whether a process that has not exited is left. Linux counts a zombie as a
    /// member, and an init that does not reap orphans leaves them in the group.
    fn running(&mut self) -> bool;
}

/// No group, as on Windows or without `/bin/sh`: only the interpreter can be stopped.
struct Alone;

impl Group for Alone {
    fn signal(&mut self, _: &str) -> bool {
        false
    }

    fn occupied(&mut self) -> bool {
        false
    }

    fn running(&mut self) -> bool {
        false
    }
}

/// Whether `ps` lists a process of `group` that has not exited, or `ps` cannot tell.
#[cfg(unix)]
fn running_in(group: u32) -> bool {
    let Ok(listing) = Command::new("ps")
        .args(["-A", "-o", "pgid=", "-o", "stat="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return true;
    };
    let group = group.to_string();
    !listing.status.success()
        || String::from_utf8_lossy(&listing.stdout)
            .lines()
            .any(|line| {
                let mut fields = line.split_whitespace();
                fields.next() == Some(group.as_str())
                    && fields.next().is_some_and(|stat| !stat.starts_with('Z'))
            })
}

/// The script leads its own process group, and the watchdog leads another, so no
/// signal the script sends its group reaches the watchdog. The first input line names
/// the script's group. Each later line names a signal for that group, or is `0` to ask
/// whether any member is left, answered with 1 or 0. End of input, including when
/// Justless dies from any signal, kills the group.
#[cfg(unix)]
const WATCHDOG: &str = "trap '' INT TERM HUP QUIT PIPE; read -r g || exit; \
    while read -r s; do if [ \"$s\" = 0 ]; then kill -s 0 -- \"-$g\" 2>/dev/null && echo 1 || echo 0; \
    else kill -s \"$s\" -- \"-$g\" 2>/dev/null; fi; done; kill -s KILL -- \"-$g\" 2>/dev/null";

#[cfg(unix)]
struct Watchdog {
    process: Child,
    input: std::process::ChildStdin,
    answers: std::sync::mpsc::Receiver<bool>,
    /// The script's process group, once the watchdog has it.
    group: Option<u32>,
}

#[cfg(unix)]
impl Watchdog {
    fn start() -> io::Result<Self> {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;

        let mut process = Command::new("/bin/sh")
            .args(["-c", WATCHDOG])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let input = process.stdin.take().expect("piped stdin");
        let output = process.stdout.take().expect("piped stdout");
        let (sender, answers) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in io::BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if sender.send(line == "1").is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            process,
            input,
            answers,
            group: None,
        })
    }

    /// Hands the watchdog the script's process group.
    fn watch(&mut self, group: u32) {
        if self.send(&group.to_string()) {
            self.group = Some(group);
        }
    }

    /// A write to a watchdog that already exited fails with EPIPE, since Rust ignores
    /// SIGPIPE.
    fn send(&mut self, line: &str) -> bool {
        self.input.write_all(format!("{line}\n").as_bytes()).is_ok()
    }

    /// Kills what is left of the group and waits for the watchdog to exit.
    fn finish(self) {
        let Self {
            mut process, input, ..
        } = self;
        drop(input);
        let _ = process.wait();
    }
}

#[cfg(unix)]
impl Group for Watchdog {
    fn signal(&mut self, signal: &str) -> bool {
        self.group.is_some() && self.send(signal)
    }

    fn occupied(&mut self) -> bool {
        // The answer is immediate. A watchdog that cannot answer cannot stop anything
        // either, so there is nothing to wait for.
        self.group.is_some()
            && self.send("0")
            && self
                .answers
                .recv_timeout(Duration::from_secs(1))
                .unwrap_or(false)
    }

    fn running(&mut self) -> bool {
        self.group.is_some_and(running_in)
    }
}

/// How the script ended.
struct Outcome {
    status: ExitStatus,
    /// The time limit passed and the script was stopped.
    expired: bool,
    /// Processes it left running were still there `DRAIN` after it exited, and were
    /// stopped.
    left_running: bool,
}

/// Runs the script and waits until it and everything it started have stopped.
#[cfg(unix)]
fn supervise(mut command: Command, timeout: Option<Duration>) -> Result<Outcome> {
    use std::os::unix::process::CommandExt;

    // Without a watchdog, as in a sandbox lacking /bin/sh, the script stays in
    // Justless's process group and the time limit stops only the interpreter.
    let Ok(mut watchdog) = Watchdog::start() else {
        let mut child = command.spawn()?;
        return Ok(wait(&mut child, timeout, &mut Alone)?);
    };
    let mut child = match command.process_group(0).spawn() {
        Ok(child) => child,
        Err(error) => {
            watchdog.finish();
            return Err(error.into());
        }
    };
    watchdog.watch(child.id());
    let outcome = wait(&mut child, timeout, &mut watchdog);
    // Closing its input kills what is left of the group, so the streams are final
    // before they are read.
    watchdog.finish();
    Ok(outcome?)
}

#[cfg(not(unix))]
fn supervise(mut command: Command, timeout: Option<Duration>) -> Result<Outcome> {
    let mut child = command.spawn()?;
    Ok(wait(&mut child, timeout, &mut Alone)?)
}

/// Polls the interpreter until it exits. At the deadline the group receives SIGINT, and
/// SIGKILL after the grace period. SIGKILL also goes to the interpreter itself, which
/// may have left the group. After a normal exit, processes left in the group get up to
/// `DRAIN`, within the deadline, to finish writing.
fn wait(
    child: &mut Child,
    timeout: Option<Duration>,
    group: &mut dyn Group,
) -> io::Result<Outcome> {
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let mut grace = None;
    let mut expired = false;
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let now = Instant::now();
        if !expired && deadline.is_some_and(|deadline| now >= deadline) {
            expired = true;
            if !group.signal("INT") {
                let _ = child.kill();
            }
            grace = Some(now + GRACE);
        } else if grace.is_some_and(|grace| now >= grace) {
            group.signal("KILL");
            let _ = child.kill();
            grace = None;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    };
    let mut left_running = false;
    if !expired {
        let exited = Instant::now();
        let until = deadline.map_or(exited + DRAIN, |deadline| deadline.min(exited + DRAIN));
        let mut pause = Duration::from_millis(5);
        while group.occupied() {
            if Instant::now() >= until {
                // Only zombies that nothing reaps lose no output.
                left_running = group.running();
                break;
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(50));
        }
    }
    Ok(Outcome {
        status,
        expired,
        left_running,
    })
}

/// Leading ISO-8601 / RFC3339 / Go slash-dated / Gunicorn timestamp, optionally bracketed.
static LOG_ISO_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\[?\d{4}[-/]\d{2}[-/]\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|\s?[+-]\d{2}:?\d{2})?(?:\s+(?:UTC|GMT))?\]?(?:\s+|$)",
    )
    .expect("iso log timestamp pattern")
});
/// Leading syslog / journalctl timestamp (`Mar 10 12:34:56 `).
static LOG_SYSLOG_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+\d{1,2}\s+\d{2}:\d{2}:\d{2}\s+",
    )
    .expect("syslog timestamp pattern")
});
/// Leading clock timestamp (`12:34:56.789 ` or `[12:34:56] `).
static LOG_CLOCK_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[?\d{2}:\d{2}:\d{2}(?:[.,]\d+)?\]?\s+").expect("clock timestamp pattern")
});
/// Leading klog/glog header (`I1125 10:00:01.123456 1 file.go:42] `).
static LOG_KLOG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[IWEF]\d{4}\s+\d{2}:\d{2}:\d{2}(?:\.\d+)?\s+(?:0x[0-9a-fA-F]+|\d+)\s+\S+\]")
        .expect("klog pattern")
});
/// Explicit log level prefix (`[INFO]`, `[info     ]` structlog, `[12001] [INFO]`
/// gunicorn, `(WARN)`, `ERROR:`, `INFO:app.orders:`, `WARN `, etc.).
static LOG_LEVEL_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:\[\d+\]\s+)?(?:[\[(]\s*(?i:trace|trc|debug|dbg|info|inf|notice|warn|warning|wrn|error|err|erro|fatal|fata|crit|critical|panic|emerg|alert|severe)\s*[\])](?:\s*[:|\-]\s*|\s+)|(?:TRACE|TRC|DEBUG|DBG|INFO|INF|NOTICE|WARN|WARNING|WRN|ERROR|ERR|ERRO|FATAL|FATA|CRIT|CRITICAL|PANIC|EMERG|ALERT|SEVERE)(?:\s*[:|\-]\s*|\s+))",
    )
    .expect("log level prefix pattern")
});
/// Logfmt severity field (`level=info`, `level="warn"`, `lvl=error`, `severity=ERROR`).
static LOG_LOGFMT_LEVEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|\s)(?:level|lvl|severity|log\.level)="?(?i:trace|trc|debug|dbg|info|inf|log|notice|warn|warning|wrn|error|err|erro|fatal|fata|crit|critical|panic|emerg|alert|severe)"?(?:\s|$)"#)
        .expect("logfmt level pattern")
});
/// Logfmt timestamp key (`ts=...`, `time=...`, `timestamp=...`, `t=...`).
static LOG_LOGFMT_TS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|\s)(?:ts|time|timestamp|t)="?(?:\d{4}[-/]\d{2}[-/]\d{2}|\d{2}:\d{2}:\d{2}|\d{9,19})"#)
        .expect("logfmt ts pattern")
});
/// Logfmt message/error key (`msg=...`, `message=...`, `err=...`, `error=...`, `event=...`).
static LOG_LOGFMT_MSG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|\s)(?:msg|message|err|error|event)=\S").expect("logfmt msg pattern")
});
/// Kubernetes `--prefix` pod/container prefix (`[pod/container]` or `[pod/web-1/app]`).
static LOG_K8S_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[([A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+){1,2})\]\s+(.*)$")
        .expect("k8s prefix pattern")
});
/// Docker Compose prefix (`service-1 | ...`).
static LOG_COMPOSE_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9._-]{1,48})\s*\|\s+(.*)$").expect("compose prefix pattern")
});
/// Outcome of shaping a captured text stream for `justless exec`.
enum ShapedText {
    /// Compacted preview ready to display (guaranteed `<= max_bytes`).
    Ready(Vec<u8>),
    /// Native `justless_views::stacktrace` collapsed frames but the result still exceeds
    /// `max_bytes`, so `capture`'s stacktrace-collapsed `head + [diagnostics] + tail`
    /// preview should be kept instead of overwriting with a plain outline.
    UseCaptureStacktrace,
    /// Output did not match a structured shaper.
    Fallback,
}

/// Shapes a long redacted stdout archive for `justless exec`.
///
/// With `--intent`, ranks matching lines and windows with boilerplate and window
/// deduplication. Without `--intent`, tries lossless deep-schema `jsonview` (routing
/// NDJSON structured logs to `logview` first), `tableview`, `csvview`, unified diffs,
/// 15-ecosystem `deptree`, `buildkit`, structured `logview` folding (JSON/klog/logfmt/CLF),
/// 10-runtime `stacktrace` collapsing, and failure-first compaction on non-zero exits
/// before falling back to `focus::outline`.
#[cfg(test)]
fn shape_stdout(
    stdout: &Path,
    run_id: &str,
    max_bytes: usize,
    intent: Option<&str>,
    workspace_root: &Path,
    justless: &str,
    json_grouping: bool,
) -> Result<Option<Vec<u8>>> {
    shape_stdout_with_mode(
        stdout,
        run_id,
        max_bytes,
        intent,
        workspace_root,
        justless,
        json_grouping,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn shape_stdout_with_mode(
    stdout: &Path,
    run_id: &str,
    max_bytes: usize,
    intent: Option<&str>,
    workspace_root: &Path,
    justless: &str,
    json_grouping: bool,
    lossless_only: bool,
    exit_status: Option<i32>,
) -> Result<Option<Vec<u8>>> {
    if !lossless_only && let Some(intent) = intent {
        return intent_preview(stdout, intent, max_bytes, justless, run_id)
            .map(Some)
            .context("could not rank stdout for --intent");
    }

    let size = fs::metadata(stdout)?.len();
    let mut loaded_text: Option<String> = None;
    if size > 0 && size <= justless_views::jsonview::LIMIT as u64 {
        let head = read_prefix(stdout, 64)?;
        let can_read = size <= TEXT_SHAPE_LIMIT || could_be_json_prefix(&head);
        if can_read {
            let bytes = fs::read(stdout)?;
            if let Ok(text) = String::from_utf8(bytes) {
                match shape_text_preview_with_exit(
                    &text,
                    max_bytes,
                    workspace_root,
                    "stdout",
                    json_grouping,
                    None,
                    lossless_only,
                    exit_status,
                ) {
                    ShapedText::Ready(preview)
                        if preview.len() <= max_bytes
                            || (lossless_only && preview.len() < text.len()) =>
                    {
                        return Ok(Some(preview));
                    }
                    ShapedText::UseCaptureStacktrace if !lossless_only => return Ok(None),
                    _ => {}
                }
                loaded_text = Some(text);
            }
        }
    }

    if lossless_only {
        return Ok(None);
    }

    // When a failing script prints error diagnostics or a runtime exception to
    // stdout without matching a structured view above, preserve failure-first
    // diagnostics instead of blindly truncating the middle via `focus::outline`.
    if exit_status.is_some_and(|code| code != 0)
        && let Some(ref text) = loaded_text
        && !text.contains('\0')
    {
        if capture::failure_lines(text).into_iter().any(|hit| hit) {
            return Ok(None);
        }
        if let Some(failure_first) = shape_failure_first(
            text,
            max_bytes,
            workspace_root,
            "stdout",
            Some(justless),
            Some(run_id),
        ) {
            return Ok(Some(failure_first.into_bytes()));
        }
    }

    justless_core::focus::outline(stdout, max_bytes, justless, run_id)
        .context("could not outline stdout")
}

/// Shapes UTF-8 stream text using the Wave-1..Wave-17 engines (`jsonview`,
/// `tableview`, `csvview`, unified diffs, `deptree`, `buildkit`, `logview`,
/// 10-runtime `stacktrace`, and failure-first stderr compaction), applying
/// `redactor` first whenever one is provided.
#[cfg(test)]
fn shape_text_preview(
    raw: &str,
    max_bytes: usize,
    workspace_root: &Path,
    stream: &str,
    json_grouping: bool,
    redactor: Option<&justless_core::redact::Redactor>,
) -> ShapedText {
    shape_text_preview_with_mode(
        raw,
        max_bytes,
        workspace_root,
        stream,
        json_grouping,
        redactor,
        false,
    )
}

#[cfg(test)]
fn shape_text_preview_with_mode(
    raw: &str,
    max_bytes: usize,
    workspace_root: &Path,
    stream: &str,
    json_grouping: bool,
    redactor: Option<&justless_core::redact::Redactor>,
    lossless_only: bool,
) -> ShapedText {
    shape_text_preview_with_exit(
        raw,
        max_bytes,
        workspace_root,
        stream,
        json_grouping,
        redactor,
        lossless_only,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn shape_text_preview_with_exit(
    raw: &str,
    max_bytes: usize,
    workspace_root: &Path,
    stream: &str,
    json_grouping: bool,
    redactor: Option<&justless_core::redact::Redactor>,
    lossless_only: bool,
    exit_status: Option<i32>,
) -> ShapedText {
    // Always redact secrets BEFORE any shaping, detection, or compaction.
    let text = match redactor {
        Some(redactor) => redactor.text(raw),
        None => Cow::Borrowed(raw),
    };
    let text = text.as_ref();
    if text.is_empty() || text.contains('\0') {
        return ShapedText::Fallback;
    }

    let json_candidate =
        could_be_json_prefix(text.as_bytes()) && !text.contains("\"compiler-message\"");
    if json_candidate {
        // NDJSON structured logs fold routine lines into templates and keep 100% of
        // errors/warnings visible instead of clipping mid-table.
        if !lossless_only
            && text.len() <= TEXT_SHAPE_LIMIT as usize
            && looks_like_json_logs(text)
            && let Some(folded) = format_logview(stream, text, max_bytes)
        {
            return ShapedText::Ready(folded.into_bytes());
        }
        let view = if lossless_only {
            justless_views::jsonview::views(text, json_grouping)
                .into_iter()
                .next()
                .map(String::into_bytes)
        } else {
            shape_json_view(text, max_bytes, json_grouping)
        };
        if let Some(view) = view {
            return ShapedText::Ready(view);
        }
    }

    let view_budget = if lossless_only { usize::MAX } else { max_bytes };
    if stream == "stdout"
        && text.len() <= justless_views::tableview::LIMIT
        && let Some(view) = justless_views::tableview::format(text, view_budget)
    {
        return ShapedText::Ready(view.into_bytes());
    }

    if stream == "stdout"
        && text.len() <= justless_views::csvview::LIMIT
        && let Some(view) = justless_views::csvview::format(text, view_budget)
    {
        return ShapedText::Ready(view.into_bytes());
    }

    if lossless_only || text.len() > TEXT_SHAPE_LIMIT as usize {
        return ShapedText::Fallback;
    }

    if stream == "stdout"
        && let Some(diff_view) = shape_unified_diff(text, max_bytes)
    {
        return ShapedText::Ready(diff_view.into_bytes());
    }

    if stream == "stdout"
        && let Some(dep_view) = shape_deptree(text, max_bytes)
    {
        return ShapedText::Ready(dep_view.into_bytes());
    }

    if let Some(build_view) = shape_buildkit(stream, text, exit_status, max_bytes) {
        return ShapedText::Ready(build_view.into_bytes());
    }

    if looks_like_structured_logs(text)
        && let Some(folded) = format_logview(stream, text, max_bytes)
    {
        return ShapedText::Ready(folded.into_bytes());
    }

    if let Some(collapsed) =
        justless_views::stacktrace::collapse(text, Some(workspace_root), Some(stream))
    {
        if collapsed.len() <= max_bytes {
            return ShapedText::Ready(collapsed.into_bytes());
        }
        if stream == "stderr"
            && let Some(failure_first) =
                shape_failure_first(text, max_bytes, workspace_root, stream, None, None)
        {
            return ShapedText::Ready(failure_first.into_bytes());
        }
        return ShapedText::UseCaptureStacktrace;
    }

    if stream == "stderr"
        && text.len() > max_bytes
        && let Some(failure_first) =
            shape_failure_first(text, max_bytes, workspace_root, stream, None, None)
    {
        return ShapedText::Ready(failure_first.into_bytes());
    }

    ShapedText::Fallback
}

fn read_prefix(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buf = Vec::with_capacity(limit);
    file.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Cheap prefix guard so non-JSON text such as `[2026-01-01] INFO` or `[pod/web]`
/// never triggers a full multi-megabyte JSON parse.
fn could_be_json_prefix(bytes: &[u8]) -> bool {
    let trimmed = bytes.trim_ascii_start();
    let Some((&first, rest)) = trimmed.split_first() else {
        return false;
    };
    let next = rest.trim_ascii_start();
    match first {
        b'{' => matches!(next.first(), Some(b'"' | b'}') | None),
        b'[' => match next.first() {
            Some(b'{' | b'[' | b'"' | b't' | b'f' | b'n' | b']') | None => true,
            Some(b'-' | b'0'..=b'9') => {
                let after_digits = next
                    .iter()
                    .skip(usize::from(next[0] == b'-'))
                    .skip_while(|b| b.is_ascii_digit())
                    .copied()
                    .next();
                !matches!(after_digits, Some(b'-' | b':'))
            }
            Some(_) => false,
        },
        _ => false,
    }
}

/// Lossless deep-schema `jsonview` (table or compact JSON), clipped at whole lines
/// when larger than `max_bytes`, only when strictly smaller than `text`.
fn shape_json_view(text: &str, max_bytes: usize, group: bool) -> Option<Vec<u8>> {
    justless_views::jsonview::views(text, group)
        .into_iter()
        .find_map(|view| clip_json_view(view, max_bytes))
        .filter(|view| view.len() < text.len() && view.len() <= max_bytes)
}

use justless_core::view_util::{decimal_digits, strip_ansi_cow as strip_ansi};

/// Clips a `jsonview` rendering at whole lines to `max_bytes`, keeping the legend,
/// header, and whole rows unless too little would fit.
fn clip_json_view(view: String, max_bytes: usize) -> Option<Vec<u8>> {
    if view.len() <= max_bytes {
        return Some(view.into_bytes());
    }
    const MARKER_PREFIX: &str = "[";
    const MARKER_SUFFIX: &str = " more lines of this view in the full log]\n";
    let lines = view.split_inclusive('\n').count();
    let mut shown = String::with_capacity(max_bytes);
    for (index, line) in view.split_inclusive('\n').enumerate() {
        let remaining = lines - index;
        let marker_len = MARKER_PREFIX.len() + decimal_digits(remaining) + MARKER_SUFFIX.len();
        if shown.len() + line.len() + marker_len > max_bytes {
            if index < 3 || shown.len() < max_bytes / 2 {
                return None;
            }
            use std::fmt::Write as _;
            let _ = write!(shown, "{MARKER_PREFIX}{remaining}{MARKER_SUFFIX}");
            break;
        }
        shown.push_str(line);
    }
    (shown.len() <= max_bytes).then(|| shown.into_bytes())
}

fn format_logview(stream: &str, text: &str, max_bytes: usize) -> Option<String> {
    let folded = justless_views::logview::format_stream(stream, text, max_bytes)?;
    (folded.len() <= max_bytes && folded.len() < text.len()).then_some(folded)
}

/// Compacts Git unified diffs (`diff --git` / `diff --cc` / `commit <sha>` + patch)
/// emitted by an `exec` script using `justless_reports::summary`'s tiered diff
/// compactor, strictly gated on `<= max_bytes && < text.len()`.
fn shape_unified_diff(text: &str, max_bytes: usize) -> Option<String> {
    let has_ansi = text.contains('\x1b');
    let mut first_non_empty: Option<Cow<'_, str>> = None;
    let mut saw_diff_header = false;
    let mut sampled = 0usize;
    for raw in text.lines() {
        let clean = if has_ansi {
            strip_ansi(raw)
        } else {
            Cow::Borrowed(raw)
        };
        let line = clean.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        if first_non_empty.is_none() {
            first_non_empty = Some(Cow::Owned(line.to_owned()));
        }
        if line.starts_with("diff --git ")
            || line.starts_with("diff --cc ")
            || line.starts_with("diff --combined ")
        {
            saw_diff_header = true;
            break;
        }
        sampled += 1;
        if sampled >= 64 {
            break;
        }
    }
    if !saw_diff_header {
        return None;
    }
    let first = first_non_empty.as_deref().unwrap_or("");
    let family = if let Some(rest) = first.strip_prefix("commit ")
        && let Some(sha) = rest.split_whitespace().next()
        && (7..=64).contains(&sha.len())
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        "git show"
    } else {
        "git diff"
    };

    let mut parser = justless_reports::summary::Parser::new(family, None);
    for (idx, raw) in text.split_inclusive('\n').enumerate() {
        let clean = if has_ansi {
            strip_ansi(raw)
        } else {
            Cow::Borrowed(raw)
        };
        parser.observe(&clean, idx + 1);
    }
    let summary = parser.finish();
    if summary.kind != "diff" || summary.items.is_empty() {
        return None;
    }
    let rendered = summary.render_with_budget(None, 0, max_bytes)?;
    (rendered.len() <= max_bytes && rendered.len() < text.len()).then_some(rendered)
}

/// Compacts BuildKit or classic Docker/Podman build transcripts emitted by an `exec`
/// script via `justless_views::buildkit::format`, strictly gated on size.
fn shape_buildkit(
    stream: &str,
    text: &str,
    exit_status: Option<i32>,
    max_bytes: usize,
) -> Option<String> {
    if !looks_like_buildkit(text) {
        return None;
    }
    let (stdout, stderr) = if stream == "stderr" {
        ("", text)
    } else {
        (text, "")
    };
    let rendered = justless_views::buildkit::format(stdout, stderr, exit_status, max_bytes)?;
    (rendered.len() <= max_bytes && rendered.len() < text.len()).then_some(rendered)
}

fn looks_like_buildkit(text: &str) -> bool {
    let has_ansi = text.contains('\x1b');
    let mut bk_steps = 0usize;
    let mut classic_steps = 0usize;
    for raw in text.lines().take(120) {
        let clean = if has_ansi {
            strip_ansi(raw)
        } else {
            Cow::Borrowed(raw)
        };
        let line = clean.trim();
        if let Some(rest) = line.strip_prefix('#') {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && rest.as_bytes().get(digits) == Some(&b' ') {
                let tail = &rest[digits + 1..];
                if tail.starts_with('[')
                    || tail.starts_with("DONE")
                    || tail.starts_with("CACHED")
                    || tail.starts_with("ERROR:")
                    || tail.contains("transferring ")
                    || tail.contains("load metadata")
                    || tail.contains("exporting ")
                {
                    bk_steps += 1;
                    if bk_steps >= 3 {
                        return true;
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("Step ") {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0 && rest[digits..].starts_with('/') && rest.contains(" : ") {
                classic_steps += 1;
                if classic_steps >= 2 {
                    return true;
                }
            }
        }
    }
    false
}

/// Auto-detects dependency tree / graph output across all 15 ecosystems supported
/// by `justless_views::deptree` and formats it via `deptree::format`, failing closed
/// on any non-dependency output or when not strictly smaller within `max_bytes`.
fn shape_deptree(text: &str, max_bytes: usize) -> Option<String> {
    let candidates = detect_deptree_candidates(text);
    for (tool, args) in candidates {
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        if let Some(view) = justless_views::deptree::format(tool, &owned_args, text, max_bytes)
            && view.len() <= max_bytes
            && view.len() < text.len()
        {
            return Some(view);
        }
    }
    None
}

fn has_deptree_connector(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '│', '|']);
    trimmed.starts_with("├── ")
        || trimmed.starts_with("└── ")
        || trimmed.starts_with("├─ ")
        || trimmed.starts_with("└─ ")
        || trimmed.starts_with("├─┬ ")
        || trimmed.starts_with("└─┬ ")
        || trimmed.starts_with("+--- ")
        || trimmed.starts_with("\\--- ")
        || trimmed.starts_with("+-- ")
        || trimmed.starts_with("|-- ")
        || trimmed.starts_with("`-- ")
        || trimmed.starts_with("\\-- ")
        || trimmed.starts_with("+- ")
        || trimmed.starts_with("\\- ")
        || (line.starts_with("  ")
            && trimmed.starts_with("- ")
            && (trimmed.contains("==")
                || trimmed.contains("[required:")
                || trimmed.contains("[requires:")))
}

fn looks_like_cargo_depth_line(line: &str) -> bool {
    let bytes = line.as_bytes();
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 2 || digits >= bytes.len() {
        return false;
    }
    let rest = &line[digits..];
    rest.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic())
        && rest.contains(" v")
}

fn detect_deptree_candidates(text: &str) -> Vec<(&'static str, &'static [&'static str])> {
    let has_ansi = text.contains('\x1b');
    let mut non_empty = 0usize;
    let mut connector_lines = 0usize;
    let mut cargo_depth_lines = 0usize;

    let mut dotnet_project = false;
    let mut dotnet_table = false;
    let mut go_edge_lines = 0usize;
    let mut go_versioned = 0usize;
    let mut go_rejected = false;

    let mut mvn_signal = false;
    let mut gradle_signal = false;
    let mut swift_signal = false;
    let mut flutter_sdk = false;
    let mut dart_sdk = false;
    let mut pub_section = false;
    let mut mix_signal = false;
    let mut pip_signal = false;
    let mut pip_reverse = false;
    let mut composer_signal = false;
    let mut yarn_signal = false;
    let mut pnpm_signal = false;
    let mut npm_signal = false;
    let mut uv_signal = false;
    let mut cargo_signal = false;
    let mut cargo_roots: HashMap<String, HashSet<String>> = HashMap::new();
    let mut poetry_signal = false;

    for raw in text.lines() {
        let clean = if has_ansi {
            strip_ansi(raw)
        } else {
            Cow::Borrowed(raw)
        };
        let line = clean.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        non_empty += 1;
        if non_empty > 120 {
            break;
        }

        // .NET `dotnet list package`
        if trimmed.starts_with("Project ") && trimmed.contains(" has ") {
            dotnet_project = true;
        }
        if (trimmed.starts_with("Top-level Package") || trimmed.starts_with("Transitive Package"))
            && trimmed.contains("Resolved")
        {
            dotnet_table = true;
        }

        // Connectors (strip `[INFO] ` prefix for Maven)
        let body = line.strip_prefix("[INFO] ").unwrap_or(line);
        let is_conn = has_deptree_connector(body);
        if is_conn {
            connector_lines += 1;
        } else if looks_like_cargo_depth_line(line) {
            cargo_depth_lines += 1;
        }

        // `go mod graph` (strict 2-token `<mod>[@ver] <mod>@ver` lines)
        if !go_rejected && !is_conn && !trimmed.starts_with("go: ") && non_empty <= 40 {
            let mut parts = trimmed.split_whitespace();
            match (parts.next(), parts.next(), parts.next()) {
                (Some(a), Some(b), None)
                    if !trimmed.bytes().any(|ch| {
                        matches!(ch, b'{' | b'}' | b'[' | b']' | b'"' | b',' | b';' | b'=')
                    }) =>
                {
                    let a_ok = a.contains('/') || a.contains('.') || a.contains('@');
                    let b_ok = b.contains('/') || b.contains('.') || b.contains('@');
                    if a_ok && b_ok {
                        go_edge_lines += 1;
                        if a.contains('@') || b.contains('@') {
                            go_versioned += 1;
                        }
                    } else {
                        go_rejected = true;
                    }
                }
                _ => go_rejected = true,
            }
        }

        // Maven (`[INFO] +- group:art:jar:ver:scope`)
        if (line.starts_with("[INFO] ") && (is_conn || body.matches(':').count() >= 3))
            || (is_conn && body.matches(':').count() >= 3 && !body.contains("://"))
        {
            mvn_signal = true;
        }

        // Gradle (`+--- group:art:ver`, `compileClasspath`, `> Task :dependencies`)
        if trimmed.starts_with("> Task ")
            || trimmed.contains("Classpath - ")
            || ((trimmed.starts_with("+--- ")
                || trimmed.starts_with("\\--- ")
                || body.contains("+--- ")
                || body.contains("\\--- "))
                && body.matches(':').count() >= 2
                && !body.contains("://"))
        {
            gradle_signal = true;
        }

        // Swift (`pkg<https://...@1.0.0>` or `App</path>`)
        if trimmed.ends_with('>')
            && (trimmed.contains("<https://")
                || trimmed.contains("<http://")
                || trimmed.contains("<git@")
                || trimmed.contains("<file://")
                || trimmed.contains("</"))
        {
            swift_signal = true;
        }

        // Dart / Flutter pub deps
        if trimmed.starts_with("Flutter SDK ") {
            flutter_sdk = true;
        } else if trimmed.starts_with("Dart SDK ") {
            dart_sdk = true;
        } else if matches!(
            trimmed,
            "dev dependencies:" | "transitive dependencies:" | "dependency overrides:"
        ) {
            pub_section = true;
        }

        // Mix (`mix deps.tree`)
        if trimmed.contains("(Hex package)")
            || trimmed.starts_with("Dependencies have diverged:")
            || trimmed.starts_with("==> ")
            || (is_conn && trimmed.contains(" ~> "))
        {
            mix_signal = true;
        }

        // Pipdeptree (`pkg==ver`, `[required:`, `[requires:`)
        if trimmed.contains("[requires:") {
            pip_signal = true;
            pip_reverse = true;
        } else if trimmed.contains("[required:") && trimmed.contains("installed:") {
            pip_signal = true;
        } else if !is_conn && !line.starts_with(' ') && trimmed.contains("==") {
            let (left, right) = trimmed.split_once("==").unwrap_or(("", ""));
            if !left.is_empty() && !left.contains(' ') && !right.is_empty() && !right.contains(' ')
            {
                pip_signal = true;
            }
        }

        // Composer (`vendor/pkg ver` without leading `@` or URL)
        let node_text = if is_conn {
            body.trim_start_matches([' ', '│', '|', '├', '└', '─', '┬', '+', '`', '\\', '-'])
                .trim_start()
        } else {
            trimmed
        };
        if let Some((first_tok, rest_tok)) = node_text.split_once(char::is_whitespace) {
            if !first_tok.starts_with('@')
                && !first_tok.contains("://")
                && let Some((vendor, pkg)) = first_tok.split_once('/')
                && !vendor.is_empty()
                && !pkg.is_empty()
                && !pkg.contains('/')
                && vendor
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
                && pkg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
                && !rest_tok.trim().is_empty()
            {
                composer_signal = true;
            }

            let ver_head = rest_tok.trim_start();
            // Cargo / uv (`name vX.Y.Z`)
            if let Some(after_v) = ver_head.strip_prefix('v')
                && after_v.as_bytes().first().is_some_and(u8::is_ascii_digit)
            {
                if node_text.contains("(group:")
                    || node_text.contains("(extra:")
                    || node_text.contains("[required:")
                    || node_text.contains("(editable)")
                {
                    uv_signal = true;
                } else {
                    cargo_signal = true;
                }
                if !is_conn && !line.starts_with(' ') {
                    let ver = ver_head.split_whitespace().next().unwrap_or("");
                    cargo_roots
                        .entry(first_tok.to_owned())
                        .or_default()
                        .insert(ver.to_owned());
                }
            }

            // Poetry constraints (`>=`, `^`, `~`, `*`, `!=`) on connector lines
            if is_conn
                && (ver_head.starts_with(">=")
                    || ver_head.starts_with("<=")
                    || ver_head.starts_with("^")
                    || ver_head.starts_with("~")
                    || ver_head.starts_with("!=")
                    || ver_head == "*"
                    || ver_head.ends_with("(circular dependency aborted here)"))
            {
                poetry_signal = true;
            }
        }

        if matches!(
            trimmed,
            "[dev-dependencies]" | "[build-dependencies]" | "[dependencies]"
        ) || trimmed.contains("(proc-macro)")
        {
            cargo_signal = true;
        }

        // JS trees (`npm ls`, `pnpm list`, `yarn list`)
        if trimmed.starts_with("yarn list v") {
            yarn_signal = true;
        }
        if matches!(
            trimmed,
            "dependencies:" | "devDependencies:" | "optionalDependencies:" | "peerDependencies:"
        ) || trimmed.contains(" link:")
        {
            pnpm_signal = true;
        }
        if node_text.contains(" deduped")
            || node_text.contains("UNMET ")
            || trimmed.starts_with("npm ERR!")
            || (is_conn && {
                let tok = node_text.split_whitespace().next().unwrap_or("");
                let after_scope = tok
                    .strip_prefix('@')
                    .and_then(|s| s.find('/').map(|i| &s[i + 1..]))
                    .unwrap_or(tok);
                after_scope.split_once('@').is_some_and(|(n, v)| {
                    !n.is_empty() && v.as_bytes().first().is_some_and(u8::is_ascii_digit)
                })
            })
        {
            npm_signal = true;
        }
    }

    let mut out: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    let mut push = |tool: &'static str, args: &'static [&'static str]| {
        if !out.contains(&(tool, args)) {
            out.push((tool, args));
        }
    };

    if dotnet_project && dotnet_table {
        push("dotnet", &["list", "package"]);
        return out;
    }

    if connector_lines == 0 && cargo_depth_lines == 0 {
        if !go_rejected && go_edge_lines >= 6 && go_versioned >= 4 {
            push("go", &["mod", "graph"]);
        }
        return out;
    }

    if mvn_signal {
        push("mvn", &["dependency:tree"]);
    }
    if gradle_signal {
        push("gradle", &["dependencies"]);
    }
    if swift_signal {
        push("swift", &["package", "show-dependencies"]);
    }
    if flutter_sdk {
        push("flutter", &["pub", "deps"]);
    } else if dart_sdk || pub_section {
        push("dart", &["pub", "deps"]);
    }
    if mix_signal {
        push("mix", &["deps.tree"]);
    }
    if pip_signal {
        if pip_reverse {
            push("pipdeptree", &["-r"]);
        }
        push("pipdeptree", &[]);
    }
    if composer_signal {
        push("composer", &["show", "--tree"]);
    }
    if yarn_signal {
        push("yarn", &["list"]);
    }
    if pnpm_signal {
        push("pnpm", &["list"]);
    }
    if npm_signal {
        push("npm", &["ls"]);
        push("yarn", &["list"]);
        push("pnpm", &["list"]);
    }
    if uv_signal {
        push("uv", &["tree"]);
        push("uv", &["pip", "tree"]);
        push("cargo", &["tree"]);
    }
    if cargo_signal || cargo_depth_lines >= 2 {
        let has_dup_roots = cargo_roots.values().any(|vers| vers.len() >= 2);
        if has_dup_roots {
            push("cargo", &["tree", "-d"]);
        }
        push("cargo", &["tree"]);
        push("uv", &["tree"]);
        push("uv", &["pip", "tree"]);
    }
    if poetry_signal {
        push("poetry", &["show", "--tree"]);
    }

    out
}

fn has_json_key(line: &str, quoted_key: &str) -> bool {
    let mut offset = 0;
    while let Some(pos) = line[offset..].find(quoted_key) {
        let after = &line[offset + pos + quoted_key.len()..];
        if after.trim_start().starts_with(':') {
            return true;
        }
        offset += pos + quoted_key.len();
    }
    false
}

fn is_json_log_line(line: &str) -> bool {
    const LEVEL_KEYS: &[&str] = &[
        "\"level\"",
        "\"@l\"",
        "\"Level\"",
        "\"lvl\"",
        "\"severity\"",
        "\"SeverityText\"",
        "\"severityText\"",
        "\"severity_text\"",
        "\"SeverityNumber\"",
        "\"severityNumber\"",
        "\"severity_number\"",
        "\"levelname\"",
        "\"log.level\"",
        "\"priority\"",
        "\"PRIORITY\"",
    ];
    const TS_KEYS: &[&str] = &[
        "\"ts\"",
        "\"timestamp\"",
        "\"Timestamp\"",
        "\"ObservedTimestamp\"",
        "\"time\"",
        "\"@timestamp\"",
        "\"@t\"",
        "\"timeUnixNano\"",
        "\"observedTimeUnixNano\"",
        "\"datetime\"",
        "\"t\"",
    ];
    const MSG_KEYS: &[&str] = &[
        "\"msg\"",
        "\"message\"",
        "\"@m\"",
        "\"@mt\"",
        "\"RenderedMessage\"",
        "\"MessageTemplate\"",
        "\"event\"",
        "\"error\"",
        "\"err\"",
    ];
    const OTEL_TS_KEYS: &[&str] = &[
        "\"timeUnixNano\"",
        "\"observedTimeUnixNano\"",
        "\"ObservedTimestamp\"",
    ];
    const OTEL_BODY_KEYS: &[&str] = &["\"body\"", "\"Body\""];

    let trimmed = line.trim();
    let candidate = if trimmed.starts_with('{') && trimmed.ends_with('}') {
        trimmed
    } else {
        let rest = strip_leading_timestamp(trimmed).trim();
        if rest.starts_with('{') && rest.ends_with('}') {
            rest
        } else {
            return false;
        }
    };
    if LEVEL_KEYS.iter().any(|k| has_json_key(candidate, k)) {
        return true;
    }
    if TS_KEYS.iter().any(|k| has_json_key(candidate, k))
        && MSG_KEYS.iter().any(|k| has_json_key(candidate, k))
    {
        return true;
    }
    (OTEL_TS_KEYS.iter().any(|k| has_json_key(candidate, k))
        && OTEL_BODY_KEYS.iter().any(|k| has_json_key(candidate, k)))
        || (has_json_key(candidate, "\"Timestamp\"") && has_json_key(candidate, "\"Body\""))
}

/// Whether `text` is NDJSON structured logs (at least 8 non-empty lines, mostly JSON
/// objects carrying log keys such as `level`/`ts`/`msg`) rather than structured data.
fn looks_like_json_logs(text: &str) -> bool {
    let has_ansi = text.contains('\x1b');
    let mut sampled = 0usize;
    let mut json_objects = 0usize;
    let mut json_logs = 0usize;
    for raw in text.lines() {
        let clean = if has_ansi {
            strip_ansi(raw)
        } else {
            Cow::Borrowed(raw)
        };
        let line = clean.trim();
        if line.is_empty() {
            continue;
        }
        sampled += 1;
        let body = strip_leading_timestamp(line).trim();
        if body.starts_with('{') && body.ends_with('}') {
            json_objects += 1;
            if is_json_log_line(line) {
                json_logs += 1;
            }
        }
        if sampled >= 64 {
            break;
        }
    }
    sampled >= 8 && json_objects * 4 >= sampled * 3 && json_logs * 2 >= json_objects
}

fn is_level_word_upper(word: &str) -> bool {
    const LEVEL_WORDS: &[&str] = &[
        "TRACE", "TRC", "DEBUG", "DBG", "INFO", "INF", "LOG", "NOTICE", "WARN", "WARNING", "WRN",
        "ERROR", "ERR", "ERRO", "FATAL", "FATA", "CRIT", "CRITICAL", "PANIC", "SEVERE",
    ];
    LEVEL_WORDS
        .iter()
        .any(|level| word.eq_ignore_ascii_case(level))
}

/// Whether `line` looks like a `logfmt` structured log line (`level=info ...`,
/// `level="warn" ...`, or `ts=... msg=...`).
fn is_logfmt_log_line(line: &str) -> bool {
    if !line.contains('=') {
        return false;
    }
    LOG_LOGFMT_LEVEL.is_match(line)
        || (LOG_LOGFMT_TS.is_match(line) && LOG_LOGFMT_MSG.is_match(line))
}

/// Whether `line` looks like an Apache/Nginx/Gunicorn CLF or Combined HTTP access
/// log (`<host> <ident> <user> [DD/Mon/YYYY:HH:MM:SS ±ZZZZ] "METHOD /path..." STATUS`).
fn is_clf_access_log_line(line: &str) -> bool {
    let Some((prefix, after_bracket)) = line.split_once(" [") else {
        return false;
    };
    let Some((ts, after_ts)) = after_bracket.split_once("] \"") else {
        return false;
    };
    if prefix.split_ascii_whitespace().count() != 3 {
        return false;
    }
    let tb = ts.as_bytes();
    if tb.len() < 20
        || !tb[0].is_ascii_digit()
        || !tb[1].is_ascii_digit()
        || tb[2] != b'/'
        || tb[6] != b'/'
    {
        return false;
    }
    let method = after_ts.split_ascii_whitespace().next().unwrap_or("");
    matches!(
        method,
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS" | "CONNECT" | "TRACE"
    )
}

/// Whether `line` looks like an un-timestamped Rust `tracing-subscriber` line
/// (`info my_crate::orders: msg` or `INFO req{id=1}: my_crate::http: msg`).
fn is_rust_tracing_log_line(line: &str) -> bool {
    let Some((lvl, rest)) = line.split_once(' ') else {
        return false;
    };
    if !matches!(
        lvl,
        "TRACE"
            | "DEBUG"
            | "INFO"
            | "WARN"
            | "ERROR"
            | "trace"
            | "debug"
            | "info"
            | "warn"
            | "error"
    ) {
        return false;
    }
    let rest = rest.trim_start_matches(' ');
    let Some((target_part, msg)) = rest.split_once(": ") else {
        return false;
    };
    !msg.trim().is_empty() && (target_part.contains("::") || target_part.contains('{'))
}

/// Whether `text` looks like repetitive timestamped, JSON (Zap/Pino/Bunyan/
/// Serilog CLEF/OpenTelemetry OTLP), klog, `logfmt`, Rust (`tracing-subscriber`,
/// `env_logger`), Python (`uvicorn`, `gunicorn`, `logging`, `structlog`),
/// CLF/Combined/Envoy HTTP access, level-prefixed, or container-prefixed
/// structured logs eligible for `logview` folding. Plain numbered lines, CSV
/// rows, and data exports return `false`.
fn looks_like_structured_logs(text: &str) -> bool {
    let has_ansi = text.contains('\x1b');
    let mut non_empty = 0usize;
    let mut sampled = 0usize;
    let mut structured = 0usize;
    for raw in text.lines() {
        let clean = if has_ansi {
            strip_ansi(raw)
        } else {
            Cow::Borrowed(raw)
        };
        let line = clean.trim();
        if line.is_empty() {
            continue;
        }
        non_empty += 1;
        if sampled < 64 {
            sampled += 1;
            let body = if let Some(caps) = LOG_K8S_PREFIX.captures(line) {
                caps.get(2).map_or(line, |m| m.as_str()).trim_start()
            } else if let Some(caps) = LOG_COMPOSE_PREFIX.captures(line) {
                let svc = caps.get(1).map_or("", |m| m.as_str());
                if svc.bytes().any(|b| b.is_ascii_alphabetic()) && !is_level_word_upper(svc) {
                    caps.get(2).map_or(line, |m| m.as_str()).trim_start()
                } else {
                    line
                }
            } else {
                line
            };
            let after_ts = strip_leading_timestamp(body).trim_start();
            let is_structured = is_json_log_line(body)
                || LOG_KLOG.is_match(body)
                || LOG_KLOG.is_match(after_ts)
                || LOG_ISO_TS.is_match(body)
                || LOG_SYSLOG_TS.is_match(body)
                || LOG_CLOCK_TS.is_match(body)
                || LOG_LEVEL_PREFIX.is_match(body)
                || is_rust_tracing_log_line(body)
                || is_logfmt_log_line(body)
                || is_clf_access_log_line(body);
            if is_structured {
                structured += 1;
            }
        }
        if non_empty >= 8 && sampled >= 64 {
            break;
        }
    }
    non_empty >= 8 && structured >= 4 && structured * 5 >= sampled * 2
}

fn is_sanitizer_header(trimmed: &str) -> bool {
    (trimmed.starts_with("==") && (trimmed.contains("==ERROR:") || trimmed.contains("==WARNING:")))
        || trimmed.starts_with("WARNING: ThreadSanitizer:")
        || (trimmed.starts_with("SUMMARY: ") && trimmed.contains("Sanitizer:"))
        || trimmed.contains(": runtime error:")
        || trimmed.starts_with("Program received signal ")
}

fn is_sanitizer_sub_header(trimmed: &str) -> bool {
    trimmed.starts_with("READ of size ")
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

fn is_swift_crash_header(trimmed: &str) -> bool {
    trimmed.starts_with("Fatal error:")
        || trimmed.contains(": Fatal error:")
        || (trimmed.starts_with("Thread ") && trimmed.ends_with("Crashed:"))
        || trimmed == "Backtrace:"
        || trimmed.starts_with("Exception Type:")
        || trimmed.starts_with("Termination Reason:")
}

fn is_python_chain_divider(trimmed: &str) -> bool {
    trimmed.starts_with("The above exception was the direct cause")
        || trimmed.starts_with("During handling of the above exception")
}

fn is_chained_cause_line(trimmed: &str) -> bool {
    trimmed.starts_with("Caused by:")
        || trimmed.starts_with("Suppressed:")
        || trimmed.starts_with("--->")
        || trimmed.starts_with("--- End of ")
        || trimmed.starts_with("[cause]:")
        || is_python_chain_divider(trimmed)
}

/// Whether an unindented or diagnostic line starts a multi-runtime failure block
/// (covering .NET, PHP, Elixir, Ruby, Dart, Python, Node, Java, Go, Rust,
/// Swift/Apple, native C/C++ ASan/TSan/UBSan/GDB, and compilers).
fn is_failure_header_line(plain: &str) -> bool {
    let trimmed = plain.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    let unindented = trimmed.len() == plain.len();
    if trimmed.starts_with("Unhandled exception")
        || trimmed.starts_with("Fatal error:")
        || trimmed.starts_with("Parse error:")
        || trimmed.starts_with("PHP Fatal error:")
        || trimmed.starts_with("PHP Parse error:")
        || trimmed.starts_with("** (")
        || trimmed.starts_with("Traceback")
        || trimmed.starts_with("panic:")
        || trimmed.starts_with("fatal error:")
        || trimmed.starts_with("Exception in thread ")
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("thread '")
        || trimmed.starts_with("stack backtrace:")
        || trimmed.starts_with("FAILED")
        || trimmed.starts_with("--- FAIL:")
        || trimmed.starts_with("error[")
        || trimmed.starts_with("error:")
        || trimmed.starts_with("ERROR")
        || trimmed.starts_with("[ERROR]")
        || trimmed.starts_with("FATAL")
        || trimmed.starts_with("[FATAL]")
        || is_sanitizer_header(trimmed)
        || is_swift_crash_header(trimmed)
    {
        return true;
    }
    if unindented
        && (trimmed.contains("Error:")
            || trimmed.contains("Exception:")
            || (trimmed.contains(":in `") || trimmed.contains(":in '"))
                && (trimmed.ends_with("Error)") || trimmed.ends_with("Exception)")))
    {
        return true;
    }
    false
}

/// Rewinds a truncation byte offset so it never splits a `[redacted:...]` marker.
fn rewind_unclosed_redaction(text: &str, end: usize) -> usize {
    let end = text.floor_char_boundary(end.min(text.len()));
    let slice = &text[..end];
    if let Some(open) = slice.rfind('[') {
        let tail = &slice[open..];
        let prefix = "[redacted:";
        let incomplete = if tail.len() >= prefix.len() {
            tail.starts_with(prefix) && !tail.contains(']')
        } else {
            prefix.starts_with(tail)
        };
        if incomplete {
            return open;
        }
    }
    end
}

fn clip_failure_line(line: &str, max_len: usize) -> Cow<'_, str> {
    if line.len() <= max_len {
        return Cow::Borrowed(line);
    }
    let has_nl = line.ends_with('\n');
    let body = line.strip_suffix('\n').unwrap_or(line);
    let suffix = if has_nl { "…\n" } else { "…" };
    if max_len <= suffix.len() {
        return Cow::Borrowed("");
    }
    let cut = rewind_unclosed_redaction(body, max_len - suffix.len());
    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&body[..cut]);
    out.push_str(suffix);
    Cow::Owned(out)
}

/// Compacts already-redacted error/diagnostic/stacktrace output failure-first
/// within `max_bytes`, collapsing external stack frames across all 12 runtimes
/// (including Swift/Apple, native C/C++ ASan/TSan/UBSan/GDB, and 3-level
/// chained exceptions), pinning failure blocks and stack traces before trailing
/// context, and tagging each block with exact 1-based `[stream:A-B]` pointers.
fn shape_failure_first(
    text: &str,
    max_bytes: usize,
    workspace_root: &Path,
    stream: &str,
    justless: Option<&str>,
    run_id: Option<&str>,
) -> Option<String> {
    if text.is_empty() || max_bytes < 128 {
        return None;
    }

    let mut collapser =
        justless_views::stacktrace::StreamCollapser::new(Some(workspace_root), Some(stream));
    let mut lines = Vec::new();
    for (idx, raw) in text.split_inclusive('\n').enumerate() {
        collapser.push(raw, idx + 1, false, &mut lines);
    }
    collapser.flush(&mut lines);
    if lines.is_empty() {
        return None;
    }

    let capture_flags = capture::failure_lines(text);
    let mut blocks: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    let mut open_idx: Option<usize> = None;
    let mut open_follow = 0usize;
    let mut expect_chain_trace = false;
    let mut in_python_trace = false;
    let mut in_failure_block = vec![false; lines.len()];

    for (idx, item) in lines.iter().enumerate() {
        let stripped = strip_ansi(&item.text);
        let plain = stripped.trim_end_matches(['\n', '\r']);
        let trimmed = plain.trim_start();
        let line_no = item.range.0;
        let is_capture_fail = line_no
            .checked_sub(1)
            .and_then(|i| capture_flags.get(i).copied())
            .unwrap_or(false);
        let is_chain = is_chained_cause_line(trimmed);
        let is_bridge = (trimmed.starts_with("Thread ") && trimmed.ends_with("Crashed:"))
            || trimmed == "Backtrace:"
            || is_sanitizer_sub_header(trimmed);
        let is_frame = item.summary
            || justless_views::stacktrace::is_inline_frame(plain)
            || justless_views::stacktrace::is_rust_at_line(plain)
            || justless_views::stacktrace::is_rust_frame_start(plain, open_idx.is_some())
            || justless_views::stacktrace::is_go_location_line(plain)
            || (open_idx.is_some() && justless_views::stacktrace::is_go_func_line(plain))
            || trimmed.starts_with("File \"")
            || trimmed.starts_with("Stack trace:")
            || trimmed.starts_with("goroutine ")
            || is_chain
            || (open_idx.is_some() && is_bridge);
        let is_header = is_failure_header_line(plain) || is_capture_fail;

        if let Some(b_idx) = open_idx {
            // Keep chained Python tracebacks and multi-stack sanitizer reports
            // open across intervening blank lines.
            if trimmed.is_empty() {
                let next_non_empty = lines[idx + 1..].iter().find_map(|next| {
                    let s = strip_ansi(&next.text);
                    let t = s.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                });
                let keep_open = next_non_empty.as_deref().is_some_and(|next| {
                    is_python_chain_divider(next)
                        || (expect_chain_trace && next.starts_with("Traceback"))
                        || is_sanitizer_sub_header(next)
                });
                if keep_open {
                    in_failure_block[idx] = true;
                    continue;
                }
                open_idx = None;
                open_follow = 0;
                expect_chain_trace = false;
                in_python_trace = false;
                continue;
            }
            let python_chain_tb = expect_chain_trace && trimmed.starts_with("Traceback");
            let python_exc_line = in_python_trace
                && trimmed.len() == plain.len()
                && !trimmed.starts_with("Traceback")
                && trimmed.contains(':');
            let indented_follow =
                !trimmed.is_empty() && trimmed.len() < plain.len() && open_follow < 4;
            if is_frame
                || python_chain_tb
                || python_exc_line
                || indented_follow
                || (is_capture_fail && !is_failure_header_line(plain))
            {
                blocks[b_idx].1 = item.range.1;
                blocks[b_idx].2.push(idx);
                in_failure_block[idx] = true;
                if is_python_chain_divider(trimmed) {
                    expect_chain_trace = true;
                    in_python_trace = false;
                } else if python_chain_tb || trimmed.starts_with("File \"") {
                    expect_chain_trace = false;
                    in_python_trace = true;
                } else if python_exc_line {
                    in_python_trace = false;
                }
                if !is_frame && !python_chain_tb && !python_exc_line {
                    open_follow += 1;
                }
                continue;
            }
            open_idx = None;
            open_follow = 0;
            expect_chain_trace = false;
            in_python_trace = false;
        }

        if is_header || is_frame {
            let b_idx = blocks.len();
            blocks.push((item.range.0, item.range.1, vec![idx]));
            in_failure_block[idx] = true;
            open_idx = Some(b_idx);
            open_follow = 0;
            expect_chain_trace = is_python_chain_divider(trimmed);
            in_python_trace = trimmed.starts_with("Traceback") || trimmed.starts_with("File \"");
        }
    }

    if blocks.is_empty() {
        return None;
    }

    let footer = match (justless, run_id) {
        (Some(cmd), Some(id)) => {
            format!(
                "[justless] {stream} compacted failure-first · {cmd} log {id} --stream {stream}\n"
            )
        }
        _ => format!("[justless] {stream} compacted failure-first (exact output in full log)\n"),
    };
    let body_budget = max_bytes.saturating_sub(footer.len());
    if body_budget < 64 {
        return None;
    }

    // Reserve a small tail slice only when non-failure trailing lines exist.
    let has_non_failure_tail = in_failure_block
        .iter()
        .rev()
        .take(4)
        .any(|&is_fail| !is_fail);
    let tail_reserve = if has_non_failure_tail {
        (body_budget / 4).min(512)
    } else {
        0
    };
    let diag_budget = body_budget.saturating_sub(tail_reserve);

    let mut out = String::with_capacity(max_bytes);
    let mut emitted_indices: HashSet<usize> = HashSet::new();
    let mut seen_blocks: HashSet<String> = HashSet::new();
    let mut omitted_blocks = 0usize;

    for (first_line, last_line, member_indices) in &blocks {
        if member_indices.is_empty() {
            continue;
        }
        // Key on normalized block content (ignoring collapsed summary line
        // numbers and leading timestamps) so distinct tracebacks sharing a
        // generic header (`Traceback (most recent call last):` / `Backtrace:`)
        // never collide, while identical repeated failures still deduplicate.
        let mut block_key = String::new();
        for &m_idx in member_indices {
            let stripped = strip_ansi(&lines[m_idx].text);
            let trimmed = stripped.trim();
            if let Some(norm) = justless_views::stacktrace::normalize_summary_for_dedup(trimmed) {
                block_key.push_str(&norm);
            } else {
                block_key.push_str(strip_leading_timestamp(trimmed).trim());
            }
            block_key.push('\n');
        }
        if !seen_blocks.insert(block_key) {
            omitted_blocks += 1;
            continue;
        }

        let tag = if first_line == last_line {
            format!(" [{stream}:{first_line}]")
        } else {
            format!(" [{stream}:{first_line}-{last_line}]")
        };

        let mut block_text = String::new();
        for (pos, &member_idx) in member_indices.iter().enumerate() {
            let line = &lines[member_idx].text;
            let mut formatted = if pos == 0 && !line.contains(&format!("[{stream}:")) {
                let body = line.trim_end_matches(['\n', '\r']);
                format!("{body}{tag}\n")
            } else if line.ends_with('\n') {
                line.clone()
            } else {
                format!("{line}\n")
            };
            if formatted.len() > 280 {
                formatted = clip_failure_line(&formatted, 280).into_owned();
            }
            if out.len() + block_text.len() + formatted.len() > diag_budget {
                if pos == 0 {
                    // Try fitting at least the clipped header of the first block.
                    let room = diag_budget.saturating_sub(out.len());
                    if out.is_empty() && room >= 48 {
                        let clipped = clip_failure_line(&formatted, room);
                        if !clipped.is_empty() {
                            block_text.push_str(&clipped);
                            emitted_indices.insert(member_idx);
                        }
                    }
                }
                break;
            }
            block_text.push_str(&formatted);
            emitted_indices.insert(member_idx);
        }

        if block_text.is_empty() {
            omitted_blocks += 1;
        } else {
            out.push_str(&block_text);
        }
    }

    if out.is_empty() {
        return None;
    }

    if omitted_blocks > 0 {
        let note = format!(
            "[… {omitted_blocks} additional/duplicate diagnostic block(s) in full {stream}]\n"
        );
        if out.len() + note.len() <= body_budget {
            out.push_str(&note);
        }
    }

    // Append concise non-failure tail lines when room remains.
    if has_non_failure_tail {
        let mut tail_lines: Vec<String> = Vec::new();
        let mut tail_bytes = 0usize;
        let tail_header = "[tail]\n";
        let avail = body_budget.saturating_sub(out.len() + tail_header.len());
        if avail >= 48 {
            for (idx, item) in lines.iter().enumerate().rev().take(6) {
                if emitted_indices.contains(&idx) {
                    continue;
                }
                let raw = if item.text.ends_with('\n') {
                    item.text.as_str()
                } else {
                    item.text.trim_end_matches('\r')
                };
                if raw.trim().is_empty() {
                    continue;
                }
                let formatted = if raw.ends_with('\n') {
                    clip_failure_line(raw, 200).into_owned()
                } else {
                    let mut s = clip_failure_line(raw, 199).into_owned();
                    s.push('\n');
                    s
                };
                if tail_bytes + formatted.len() > avail {
                    break;
                }
                tail_bytes += formatted.len();
                tail_lines.push(formatted);
            }
            if !tail_lines.is_empty() {
                tail_lines.reverse();
                out.push_str(tail_header);
                for line in tail_lines {
                    out.push_str(&line);
                }
            }
        }
    }

    out.push_str(&footer);
    (out.len() <= max_bytes && out.len() < text.len()).then_some(out)
}

// ---------------------------------------------------------------------------
// Dedup-aware `--intent` preview for `justless exec`
// ---------------------------------------------------------------------------

const INTENT_LINE_LIMIT: usize = 4 * 1024 * 1024;
const INTENT_LINE_LIMIT_SHOWN: &str = "4 MiB";
const INTENT_MAX_TERMS: usize = 16;
const INTENT_SPAN_LIMIT: usize = 4096;
const INTENT_RANGE_LIMIT: usize = 1024;
const INTENT_RANGES_SHOWN: usize = 3;
const INTENT_NEARBY: usize = 8;
const INTENT_EXCERPT: usize = 240;
const INTENT_ANCHOR: usize = 160;
const INTENT_LEAD: usize = 80;
const INTENT_ROOMY: usize = 200;
const INTENT_SHOWN: usize = 60;
const INTENT_MAX_DEDUP_KEYS: usize = 8192;
const INTENT_K1: f64 = 1.2;
const INTENT_B: f64 = 0.75;
const INTENT_STOPWORDS: &[&str] = &[
    "a", "an", "the", "of", "to", "in", "for", "and", "or", "is", "are", "was", "were", "be",
    "been", "what", "which", "who", "how", "many", "much", "show", "me", "find", "all", "any",
    "each", "with", "by", "on", "at", "from", "that", "this", "these", "those", "it", "its", "i",
    "my", "we", "our", "where", "why", "when", "does", "do", "did", "get", "give", "list", "per",
    "please", "there", "their",
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct IntentTerm {
    text: String,
    phrase: bool,
}

fn intent_terms(intent: &str) -> Vec<IntentTerm> {
    let mut terms = Vec::new();
    let mut add = |term: IntentTerm| {
        if terms.len() < INTENT_MAX_TERMS && !terms.contains(&term) {
            terms.push(term);
        }
    };
    let parts: Vec<&str> = intent.split('"').collect();
    let unclosed = parts.len().is_multiple_of(2);
    for (index, part) in parts.iter().enumerate() {
        let quoted = index % 2 == 1 && !(unclosed && index == parts.len() - 1);
        if quoted {
            let phrase = part.trim();
            if !phrase.is_empty() {
                add(IntentTerm {
                    text: phrase.to_ascii_lowercase(),
                    phrase: true,
                });
            }
            continue;
        }
        intent_tokens(part, |_, token| {
            let mut word = token.to_lowercase();
            let single = word.chars().count() == 1 && !word.chars().all(|c| c.is_ascii_digit());
            if !single && !INTENT_STOPWORDS.contains(&word.as_str()) {
                intent_stem_in_place(&mut word);
                add(IntentTerm {
                    text: word,
                    phrase: false,
                });
            }
        });
    }
    terms
}

fn intent_tokens(text: &str, mut emit: impl FnMut(usize, &str)) {
    let mut start = None;
    let mut lower = false;
    for (index, c) in text.char_indices() {
        if c.is_alphanumeric() {
            match start {
                None => start = Some(index),
                Some(first) if lower && c.is_uppercase() => {
                    emit(first, &text[first..index]);
                    start = Some(index);
                }
                Some(_) => {}
            }
            lower = c.is_lowercase();
        } else {
            if let Some(first) = start.take() {
                emit(first, &text[first..index]);
            }
            lower = false;
        }
    }
    if let Some(first) = start {
        emit(first, &text[first..]);
    }
}

fn intent_stem_in_place(word: &mut String) {
    if word.bytes().any(|b| b.is_ascii_digit()) {
        return;
    }
    if word.len() > 4 && word.ends_with("ies") {
        word.truncate(word.len() - 3);
        word.push('y');
    } else if ["sses", "ches", "shes", "xes", "zes"]
        .iter()
        .any(|suffix| word.ends_with(suffix))
    {
        word.truncate(word.len() - 2);
    } else if word.len() > 3
        && word.ends_with('s')
        && !["ss", "us", "is"]
            .iter()
            .any(|suffix| word.ends_with(suffix))
    {
        word.pop();
    }
    if word.len() >= 6 && word.ends_with("ing") {
        word.truncate(word.len() - 3);
    } else if word.len() >= 5 && word.ends_with("ed") {
        word.truncate(word.len() - 2);
    }
    if word.len() > 3 && word.ends_with('e') {
        word.pop();
    }
}

#[derive(Clone, Copy, Debug)]
struct IntentSpan {
    start: usize,
    len: usize,
    term: usize,
}

struct IntentAnalysis {
    counts: Vec<u32>,
    spans: Vec<IntentSpan>,
    words: usize,
    shortest: usize,
    longest: usize,
    scratch: String,
}

impl IntentAnalysis {
    fn new(terms: &[IntentTerm]) -> Self {
        let words = terms.iter().filter(|term| !term.phrase);
        Self {
            counts: vec![0; terms.len()],
            spans: Vec::new(),
            words: 0,
            shortest: words.clone().map(|term| term.text.len()).min().unwrap_or(0),
            longest: words.map(|term| term.text.len() + 5).max().unwrap_or(0),
            scratch: String::with_capacity(64),
        }
    }

    fn run(&mut self, line: &str, terms: &[IntentTerm]) {
        self.counts.fill(0);
        self.spans.clear();
        self.words = 0;
        let has_words = terms.iter().any(|term| !term.phrase);
        let (shortest, longest) = (self.shortest, self.longest);
        intent_tokens(line, |start, token| {
            self.words += 1;
            if !has_words || token.is_ascii() && !(shortest..=longest).contains(&token.len()) {
                return;
            }
            self.scratch.clear();
            if token.is_ascii() {
                self.scratch.push_str(token);
                self.scratch.make_ascii_lowercase();
            } else {
                for ch in token.chars() {
                    for lower in ch.to_lowercase() {
                        self.scratch.push(lower);
                    }
                }
            }
            intent_stem_in_place(&mut self.scratch);
            for (index, term) in terms.iter().enumerate() {
                if !term.phrase && term.text == self.scratch {
                    self.counts[index] += 1;
                    if self.spans.len() < INTENT_SPAN_LIMIT {
                        self.spans.push(IntentSpan {
                            start,
                            len: token.len(),
                            term: index,
                        });
                    }
                }
            }
        });
        if terms.iter().any(|term| term.phrase) {
            let lower = line.to_ascii_lowercase();
            for (index, term) in terms.iter().enumerate() {
                if term.phrase {
                    for (start, _) in lower.match_indices(&term.text) {
                        self.counts[index] += 1;
                        if self.spans.len() < INTENT_SPAN_LIMIT {
                            self.spans.push(IntentSpan {
                                start,
                                len: term.text.len(),
                                term: index,
                            });
                        }
                    }
                }
            }
            self.spans.sort_by_key(|span| span.start);
        }
    }

    fn distinct(&self) -> usize {
        self.counts.iter().filter(|&&count| count > 0).count()
    }

    fn mask(&self) -> u32 {
        self.counts
            .iter()
            .enumerate()
            .filter(|&(_, &count)| count > 0)
            .fold(0, |mask, (index, _)| mask | 1 << index)
    }

    fn matches(&self) -> usize {
        self.counts.iter().map(|&count| count as usize).sum()
    }
}

#[derive(Clone)]
struct IntentExcerpt {
    text: String,
    focus: usize,
    before: bool,
    after: bool,
}

impl IntentExcerpt {
    fn render(&self, cap: usize) -> (String, usize, usize) {
        if !self.before && !self.after && self.text.len() <= cap {
            return (self.text.clone(), 0, self.text.len());
        }
        let room = cap.saturating_sub(2 * '…'.len_utf8());
        let text = &self.text;
        let lead = INTENT_LEAD.min(room / 3);
        let start = text.floor_char_boundary(
            self.focus
                .saturating_sub(lead)
                .min(text.len().saturating_sub(room)),
        );
        let end = text.floor_char_boundary((start + room).min(text.len()));
        let mut excerpt = String::with_capacity(cap.min(text.len() + 2 * '…'.len_utf8()));
        if self.before || start > 0 {
            excerpt.push('…');
        }
        excerpt.push_str(&text[start..end]);
        if self.after || end < text.len() {
            excerpt.push('…');
        }
        (excerpt, start, end)
    }
}

#[derive(Clone)]
struct IntentWindow {
    start: usize,
    end: usize,
    excerpt: IntentExcerpt,
    spans: Vec<(usize, usize)>,
}

impl IntentWindow {
    fn at(line: &str, start: usize, spans: &[IntentSpan]) -> Self {
        let end = line.floor_char_boundary((start + INTENT_EXCERPT).min(line.len()));
        let inside: Vec<(usize, usize)> = spans
            .iter()
            .filter(|span| span.start >= start && span.start + span.len <= end)
            .map(|span| (span.start - start, span.len))
            .collect();
        Self {
            start,
            end,
            excerpt: IntentExcerpt {
                text: line[start..end].to_owned(),
                focus: inside.first().map_or(0, |&(offset, _)| offset),
                before: start > 0,
                after: end < line.len(),
            },
            spans: inside,
        }
    }
}

fn strip_leading_timestamp(line: &str) -> &str {
    for re in [&*LOG_ISO_TS, &*LOG_SYSLOG_TS, &*LOG_CLOCK_TS] {
        if let Some(m) = re.find(line) {
            return &line[m.end()..];
        }
    }
    line
}

/// Normalizes a line or window excerpt for boilerplate deduplication: strips window
/// ellipses, leading timestamps, and redundant ASCII whitespace while preserving IDs,
/// numbers, and payload values so distinct records never collapse together.
fn intent_dedup_key(text: &str) -> String {
    let trimmed = text.trim_matches(|c: char| c == '…' || c.is_whitespace());
    let without_ts = strip_leading_timestamp(trimmed).trim();
    let mut out = String::with_capacity(without_ts.len());
    let mut prev_ws = false;
    for ch in without_ts.chars() {
        if ch.is_ascii_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

/// Trims incomplete partial fragments at cut (`…`) window boundaries so periodic
/// boilerplate comparisons ignore mid-token slices at the left/right edges.
fn trim_window_edges(key: &str, before: bool, after: bool) -> &str {
    let mut slice = key;
    if before && slice.len() > 64 {
        let probe = &slice[..slice.floor_char_boundary(32)];
        if let Some(pos) = probe.find(|c: char| c.is_ascii_whitespace() || c == ',' || c == '{') {
            let cut = if slice.as_bytes()[pos] == b'{' {
                pos
            } else {
                pos + 1
            };
            slice = slice[cut..].trim_start();
        }
    }
    if after && slice.len() > 64 {
        let tail_start = slice.ceil_char_boundary(slice.len().saturating_sub(32));
        let probe = &slice[tail_start..];
        if let Some(pos) = probe.rfind(|c: char| c.is_ascii_whitespace() || c == ',' || c == '}') {
            let cut = tail_start
                + if probe.as_bytes()[pos] == b'}' {
                    pos + 1
                } else {
                    pos
                };
            slice = slice[..cut].trim_end();
        }
    }
    slice
}

/// If `s` is strictly periodic with unit length `p` in `16..=s.len()/2`, returns that
/// repeating unit so phase-shifted boilerplate windows on the same line deduplicate
/// without ever colliding with distinct records.
fn periodic_unit(s: &str) -> Option<&str> {
    if s.len() < 48 {
        return None;
    }
    let anchor_end = s.floor_char_boundary(16);
    if anchor_end < 8 {
        return None;
    }
    let anchor = &s[..anchor_end];
    let mut search_from = anchor_end;
    while let Some(rel) = s[search_from..].find(anchor) {
        let period = search_from + rel;
        if period * 2 > s.len() {
            break;
        }
        if s.as_bytes()[period..] == s.as_bytes()[..s.len() - period] {
            return Some(&s[..period]);
        }
        search_from = period + 1;
        while search_from < s.len() && !s.is_char_boundary(search_from) {
            search_from += 1;
        }
    }
    None
}

fn is_redundant_window(
    key: &str,
    inner: &str,
    seen_keys: &HashSet<String>,
    seen_windows: &[(String, Option<String>)],
) -> bool {
    if seen_keys.contains(key) {
        return true;
    }
    if inner.len() < 40 {
        return false;
    }
    for (prev_inner, unit) in seen_windows {
        if prev_inner.contains(inner) {
            return true;
        }
        if let Some(unit) = unit {
            let repeats = inner.len() / unit.len() + 2;
            let repeated = unit.repeat(repeats);
            if repeated.contains(inner) {
                return true;
            }
        }
    }
    false
}

/// Up to `limit` non-overlapping, deduplicated windows of `line`, ranked best first.
fn intent_windows(
    line: &str,
    spans: &[IntentSpan],
    idf: &[f64],
    limit: usize,
) -> Vec<IntentWindow> {
    if line.len() <= INTENT_EXCERPT || spans.is_empty() {
        return vec![IntentWindow::at(line, 0, spans)];
    }
    let last = line.len() - INTENT_EXCERPT;
    // `(window_start, origin_span_start, distinct_terms, weight, tightest, inside_len)`
    let mut scored: Vec<(usize, usize, u32, f64, usize, usize)> = Vec::new();
    for span in spans {
        let start = line.floor_char_boundary(span.start.saturating_sub(INTENT_LEAD).min(last));
        if start < last
            && scored
                .last()
                .is_some_and(|&(previous, ..)| previous == start)
        {
            continue;
        }
        let end = line.floor_char_boundary((start + INTENT_EXCERPT).min(line.len()));
        let first = spans.partition_point(|inner| inner.start < start);
        let inside: Vec<IntentSpan> = spans[first..]
            .iter()
            .take_while(|inner| inner.start < end)
            .filter(|inner| inner.start + inner.len <= end)
            .copied()
            .collect();
        let (mut seen, mut weight) = (0u32, 0.0);
        for inner in &inside {
            if seen & (1 << inner.term) == 0 {
                seen |= 1 << inner.term;
                weight += idf[inner.term];
            }
        }
        scored.push((
            start,
            span.start,
            seen.count_ones(),
            weight,
            intent_tightest(&inside, seen),
            inside.len(),
        ));
    }
    scored.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then(b.3.total_cmp(&a.3))
            .then(a.4.cmp(&b.4))
            .then(b.5.cmp(&a.5))
            .then(a.0.cmp(&b.0))
    });
    let mut chosen: Vec<IntentWindow> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut seen_windows: Vec<(String, Option<String>)> = Vec::new();
    for (mut start, origin_span, ..) in scored {
        if chosen.len() == limit {
            break;
        }
        // If `start` dipped back into an already-chosen window (for example due to
        // `LEAD` or `.min(last)` near the end of the line) while `origin_span` itself
        // is uncovered, advance `start` to the end of that window instead of dropping
        // the uncovered tail match.
        if let Some(prev_end) = chosen
            .iter()
            .filter(|other| start < other.end && other.start <= origin_span)
            .map(|other| other.end)
            .max()
        {
            if origin_span < prev_end {
                continue;
            }
            start = line.ceil_char_boundary(prev_end).min(line.len());
        }
        // When an earlier window already captured a periodic boilerplate unit, skip
        // past any repeated boilerplate prefix at the start of this window so novel
        // content gets the full excerpt budget.
        for (_, unit) in &seen_windows {
            let Some(unit) = unit.as_deref() else {
                continue;
            };
            if let Some(first_hit) = line[start..].find(unit)
                && first_hit < unit.len()
            {
                let mut cursor = start + first_hit;
                let mut skipped = 0usize;
                while line[cursor..].starts_with(unit) {
                    cursor += unit.len();
                    skipped += 1;
                }
                if skipped >= 1 && cursor < line.len() {
                    start = line.ceil_char_boundary(cursor).min(line.len());
                }
            }
        }
        if start >= line.len() {
            continue;
        }
        let candidate = IntentWindow::at(line, start, spans);
        if candidate.spans.is_empty() {
            continue;
        }
        if chosen
            .iter()
            .any(|other| candidate.start < other.end && other.start < candidate.end)
        {
            continue;
        }
        let key = intent_dedup_key(&candidate.excerpt.text);
        let inner = trim_window_edges(&key, candidate.excerpt.before, candidate.excerpt.after);
        if is_redundant_window(&key, inner, &seen_keys, &seen_windows) {
            continue;
        }
        let unit = periodic_unit(inner).map(str::to_owned);
        let inner_owned = inner.to_owned();
        seen_keys.insert(key);
        seen_windows.push((inner_owned, unit));
        chosen.push(candidate);
    }
    if chosen.is_empty() {
        chosen.push(IntentWindow::at(line, 0, spans));
    }
    chosen
}

fn intent_tightest(spans: &[IntentSpan], terms: u32) -> usize {
    let mut counts = [0u32; INTENT_MAX_TERMS];
    let mut covered = 0u32;
    let mut best = usize::MAX;
    let mut left = 0;
    for right in spans {
        counts[right.term] += 1;
        covered |= 1 << right.term;
        while covered == terms && left < spans.len() {
            let first = spans[left];
            best = best.min((right.start + right.len).saturating_sub(first.start));
            counts[first.term] -= 1;
            if counts[first.term] == 0 {
                covered &= !(1 << first.term);
            }
            left += 1;
        }
    }
    best
}

struct IntentCandidate {
    line: usize,
    distinct: usize,
    score: f64,
    matches: usize,
    first: IntentWindow,
}

fn intent_rank(
    (distinct, score, line): (usize, f64, usize),
    (other_distinct, other_score, other_line): (usize, f64, usize),
) -> Ordering {
    distinct
        .cmp(&other_distinct)
        .then(score.total_cmp(&other_score))
        .then(other_line.cmp(&line))
}

impl IntentCandidate {
    fn key(&self) -> (usize, f64, usize) {
        (self.distinct, self.score, self.line)
    }
}

impl PartialEq for IntentCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for IntentCandidate {}
impl PartialOrd for IntentCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for IntentCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        intent_rank(self.key(), other.key())
    }
}

#[derive(Default)]
struct IntentRuns(Vec<(usize, usize)>);

impl IntentRuns {
    fn add(&mut self, line: usize) {
        if let Some((_, end)) = self.0.last_mut()
            && *end + 1 == line
        {
            *end = line;
        } else if self.0.len() < INTENT_RANGE_LIMIT {
            self.0.push((line, line));
        }
    }

    fn without(&self, shown: &[usize], wanted: usize) -> Vec<(usize, usize)> {
        let mut left = Vec::new();
        for &(first, last) in &self.0 {
            let mut start = first;
            let from = shown.partition_point(|&line| line < first);
            for &line in shown[from..].iter().take_while(|&&line| line <= last) {
                if line > start {
                    left.push((start, line - 1));
                }
                start = line + 1;
            }
            if start <= last {
                left.push((start, last));
            }
            if left.len() >= wanted {
                left.truncate(wanted);
                break;
            }
        }
        left
    }
}

struct IntentShown {
    line: usize,
    start: usize,
    end: usize,
    distinct: usize,
    matches: usize,
    entry: String,
}

struct IntentLayout {
    body: usize,
    used: usize,
    shown: Vec<IntentShown>,
    shown_keys: HashSet<String>,
}

impl IntentLayout {
    fn has(&self, line: usize) -> bool {
        self.shown.iter().any(|shown| shown.line == line)
    }

    fn place(
        &mut self,
        line: usize,
        distinct: usize,
        window: &IntentWindow,
        limit: usize,
        anchor: bool,
    ) -> bool {
        if self.shown.iter().any(|shown| {
            shown.line == line && (anchor || (window.start < shown.end && shown.start < window.end))
        }) {
            return false;
        }
        let marker = format!("stdout:{line}: ");
        let cap = limit.min(self.body.saturating_sub(marker.len() + 1));
        if cap == 0 {
            return false;
        }
        let (text, from, to) = window.excerpt.render(cap);
        let dedup_key = (distinct > 0).then(|| intent_dedup_key(&text));
        if let Some(ref key) = dedup_key
            && self.shown_keys.contains(key)
        {
            return false;
        }
        let entry = format!("{marker}{text}\n");
        if self.used + entry.len() > self.body {
            return false;
        }
        self.used += entry.len();
        if let Some(key) = dedup_key {
            self.shown_keys.insert(key);
        }
        let matches = window
            .spans
            .iter()
            .filter(|&&(start, len)| start >= from && start + len <= to)
            .count();
        self.shown.push(IntentShown {
            line,
            start: window.start,
            end: window.end,
            distinct,
            matches,
            entry,
        });
        true
    }
}

struct IntentTrailer<'a> {
    several: bool,
    every: usize,
    some: usize,
    duplicates: usize,
    inside: usize,
    cut: bool,
    runs: &'a str,
    log: &'a str,
}

impl IntentTrailer<'_> {
    fn render(&self) -> String {
        let mut text = String::from("[focus] ");
        if self.every == 0 && self.some == 0 {
            if self.cut {
                // A cut line may match past the part that was read.
            } else if self.inside == 0 {
                return "[focus] every match is shown\n".to_owned();
            } else {
                text.push_str("every matching line is shown");
            }
        } else if self.several {
            let (every_runs, some_runs) = if self.every > 0 {
                (self.runs, "")
            } else {
                ("", self.runs)
            };
            text.push_str(&format!(
                "{} more match every term{every_runs}, {} more match some{some_runs}",
                self.every, self.some
            ));
        } else {
            text.push_str(&format!("{} more match{}", self.every, self.runs));
        }
        let mut clauses = Vec::new();
        if self.duplicates > 0 && (self.every > 0 || self.some > 0) {
            let plural = if self.duplicates == 1 { "" } else { "s" };
            clauses.push(format!("{} duplicate{plural} collapsed", self.duplicates));
        }
        if self.inside > 0 {
            clauses.push(format!(
                "{} more matches inside shown lines; print one record per line to rank them",
                self.inside
            ));
        }
        if self.cut {
            clauses.push(format!(
                "lines over {INTENT_LINE_LIMIT_SHOWN} were ranked on their first {INTENT_LINE_LIMIT_SHOWN}"
            ));
        }
        for clause in clauses {
            if !text.ends_with(' ') {
                text.push_str("; ");
            }
            text.push_str(&clause);
        }
        text.push_str(self.log);
        text.push('\n');
        text
    }
}

fn intent_log_clause(justless: &str, run_id: &str, (first, last): (usize, usize)) -> String {
    format!(" · {justless} log {run_id} --stream stdout --from {first} --to {last}")
}

fn intent_show(intent: &str) -> String {
    let flat: String = intent
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clipped = if flat.len() <= INTENT_SHOWN {
        flat
    } else {
        format!("{}…", &flat[..flat.floor_char_boundary(INTENT_SHOWN)])
    };
    if clipped.contains('"') {
        clipped
    } else {
        format!("\"{clipped}\"")
    }
}

fn intent_each_line(path: &Path, mut visit: impl FnMut(usize, &str, bool)) -> io::Result<()> {
    let mut file = BufReader::new(File::open(path)?);
    let mut raw = Vec::new();
    let mut number = 0;
    while let Some(cut) = intent_read_line(&mut file, &mut raw)? {
        number += 1;
        let text = String::from_utf8_lossy(&raw);
        let text = crate::capture::ANSI.replace_all(&text, "");
        visit(number, text.trim_end_matches(['\n', '\r']), cut);
        raw.clear();
    }
    Ok(())
}

fn intent_read_line(file: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<Option<bool>> {
    let mut read = false;
    let mut cut = false;
    loop {
        let chunk = file.fill_buf()?;
        if chunk.is_empty() {
            return Ok(read.then_some(cut));
        }
        read = true;
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let length = newline.map_or(chunk.len(), |index| index + 1);
        let kept = length.min(INTENT_LINE_LIMIT.saturating_sub(line.len()));
        cut |= chunk[..length][kept..].iter().any(|&byte| byte != b'\n');
        line.extend_from_slice(&chunk[..kept]);
        file.consume(length);
        if newline.is_some() {
            return Ok(Some(cut));
        }
    }
}

/// Ranks stdout lines and windows against `intent` within `max_bytes`, collapsing
/// duplicate boilerplate lines and redundant/overlapping windows so distinct matches
/// maximize the preview budget.
fn intent_preview(
    stdout: &Path,
    intent: &str,
    max_bytes: usize,
    justless: &str,
    run_id: &str,
) -> Result<Vec<u8>> {
    let terms = intent_terms(intent);
    ensure!(!terms.is_empty(), "the intent has no search terms");
    let mut analysis = IntentAnalysis::new(&terms);

    let mut lines = 0usize;
    let mut words = 0usize;
    let mut cut = false;
    let mut frequency = vec![0usize; terms.len()];
    intent_each_line(stdout, |_, line, clipped| {
        analysis.run(line, &terms);
        lines += 1;
        words += analysis.words;
        cut |= clipped;
        for (count, &n) in frequency.iter_mut().zip(&analysis.counts) {
            *count += usize::from(n > 0);
        }
    })?;
    if frequency.iter().all(|&count| count == 0) {
        return justless_core::focus::preview(stdout, intent, max_bytes, justless, run_id);
    }

    let shown_intent = intent_show(intent);
    let average = if words == 0 {
        1.0
    } else {
        words as f64 / lines as f64
    };
    let idf: Vec<f64> = frequency
        .iter()
        .map(|&df| (1.0 + (lines as f64 - df as f64 + 0.5) / (df as f64 + 0.5)).ln())
        .collect();
    let all = (1u32 << terms.len()) - 1;
    let several = terms.len() > 1;
    let keep = max_bytes / 24 + 1;
    let mut key_best: HashMap<String, IntentCandidate> = HashMap::new();
    let mut overflow_best: BinaryHeap<Reverse<IntentCandidate>> = BinaryHeap::new();
    let (mut every, mut some, mut total) = (0usize, 0usize, 0usize);
    let mut duplicate_matches = 0usize;
    let (mut every_runs, mut some_runs) = (IntentRuns::default(), IntentRuns::default());
    let (mut distinct_every_runs, mut distinct_some_runs) =
        (IntentRuns::default(), IntentRuns::default());
    let mut recent: VecDeque<(usize, u32)> = VecDeque::new();
    let mut nearby = false;
    let mut anchors: Vec<(usize, usize, usize, IntentWindow)> = Vec::new();

    intent_each_line(stdout, |number, line, _| {
        analysis.run(line, &terms);
        let distinct = analysis.distinct();
        let anchor = (number == 1 || number == lines) && !line.trim().is_empty();
        if distinct == 0 {
            if anchor {
                anchors.push((number, 0, 0, IntentWindow::at(line, 0, &[])));
            }
            return;
        }
        let matches = analysis.matches();
        total += matches;
        if distinct == terms.len() {
            every += 1;
            every_runs.add(number);
        } else {
            some += 1;
            some_runs.add(number);
            let mask = analysis.mask();
            while recent
                .front()
                .is_some_and(|&(line_no, _)| line_no + INTENT_NEARBY <= number)
            {
                recent.pop_front();
            }
            nearby |= recent.iter().fold(mask, |union, &(_, other)| union | other) == all;
            recent.push_back((number, mask));
        }
        let length = analysis.words as f64 / average;
        let score: f64 = analysis
            .counts
            .iter()
            .zip(&idf)
            .filter(|&(&count, _)| count > 0)
            .map(|(&count, idf)| {
                let tf = f64::from(count);
                idf * tf * (INTENT_K1 + 1.0)
                    / (tf + INTENT_K1 * (1.0 - INTENT_B + INTENT_B * length))
            })
            .sum();

        let (key, computed_first) = if line.len() <= INTENT_EXCERPT {
            (intent_dedup_key(line), None)
        } else {
            let first = intent_windows(line, &analysis.spans, &idf, 1).remove(0);
            (intent_dedup_key(&first.excerpt.text), Some(first))
        };

        if let Some(existing) = key_best.get_mut(&key) {
            duplicate_matches += 1;
            if intent_rank((distinct, score, number), existing.key()).is_gt() {
                let first = computed_first
                    .unwrap_or_else(|| intent_windows(line, &analysis.spans, &idf, 1).remove(0));
                *existing = IntentCandidate {
                    line: number,
                    distinct,
                    score,
                    matches,
                    first,
                };
            }
            return;
        }

        if distinct == terms.len() {
            distinct_every_runs.add(number);
        } else {
            distinct_some_runs.add(number);
        }

        if key_best.len() >= INTENT_MAX_DEDUP_KEYS {
            let dropped = overflow_best.len() >= keep
                && overflow_best.peek().is_some_and(|Reverse(worst)| {
                    intent_rank((distinct, score, number), worst.key()).is_le()
                });
            if dropped && !anchor {
                return;
            }
            let first = computed_first
                .unwrap_or_else(|| intent_windows(line, &analysis.spans, &idf, 1).remove(0));
            if anchor {
                anchors.push((number, distinct, matches, first.clone()));
            }
            if !dropped {
                overflow_best.push(Reverse(IntentCandidate {
                    line: number,
                    distinct,
                    score,
                    matches,
                    first,
                }));
                if overflow_best.len() > keep {
                    overflow_best.pop();
                }
            }
            return;
        }

        let first = computed_first
            .unwrap_or_else(|| intent_windows(line, &analysis.spans, &idf, 1).remove(0));
        if anchor {
            anchors.push((number, distinct, matches, first.clone()));
        }
        key_best.insert(
            key,
            IntentCandidate {
                line: number,
                distinct,
                score,
                matches,
                first,
            },
        );
    })?;

    let mut ranked: Vec<IntentCandidate> = key_best
        .into_values()
        .chain(overflow_best.into_iter().map(|Reverse(c)| c))
        .collect();
    ranked.sort_by(|a, b| b.cmp(a));
    ranked.truncate(keep);

    let mut header = if several {
        format!(
            "[focus] {shown_intent}: {every} of {lines} lines match every term, {some} match some\n"
        )
    } else {
        format!("[focus] {shown_intent}: {every} of {lines} lines match\n")
    };
    if several && every == 0 && nearby {
        header.push_str(
            "[focus] no line has every term, but neighboring lines do; print one record per line\n",
        );
    }

    let widest = "9".repeat(lines.to_string().len());
    let widest_runs = format!(" ({widest}-{widest}, {widest}-{widest}, {widest}-{widest}, …)");
    let widest_log = intent_log_clause(justless, run_id, (lines, lines));
    let reserve = |runs: &str, log: &str, duplicates: usize| {
        [(every, some), (0, 0)]
            .into_iter()
            .map(|(every, some)| {
                IntentTrailer {
                    several,
                    every,
                    some,
                    duplicates,
                    inside: total,
                    cut,
                    runs,
                    log,
                }
                .render()
                .len()
            })
            .max()
            .unwrap_or(0)
    };
    let full = max_bytes
        .saturating_sub(header.len() + reserve(&widest_runs, &widest_log, duplicate_matches));
    let roomy = full >= INTENT_ROOMY;
    let body = if roomy {
        full
    } else {
        max_bytes.saturating_sub(header.len() + reserve("", "", 0))
    };

    let mut layout = IntentLayout {
        body,
        used: 0,
        shown: Vec::new(),
        shown_keys: HashSet::new(),
    };
    if let Some(top) = ranked.first() {
        layout.place(top.line, top.distinct, &top.first, INTENT_EXCERPT, false);
    }
    for (line, distinct, _, window) in anchors.iter().rev() {
        layout.place(*line, *distinct, window, INTENT_ANCHOR, true);
    }
    for candidate in ranked.iter().skip(1) {
        layout.place(
            candidate.line,
            candidate.distinct,
            &candidate.first,
            INTENT_EXCERPT,
            false,
        );
    }

    let room = layout.body.saturating_sub(layout.used) / INTENT_EXCERPT;
    let mut longer: Vec<&IntentCandidate> = ranked
        .iter()
        .filter(|candidate| {
            candidate.matches > candidate.first.spans.len() && layout.has(candidate.line)
        })
        .collect();
    if room > 0 && !longer.is_empty() {
        let each = room / longer.len() + 2;
        let mut wanted: Vec<usize> = longer.iter().map(|candidate| candidate.line).collect();
        wanted.sort_unstable();
        let mut found: Vec<(usize, Vec<IntentWindow>)> = Vec::new();
        intent_each_line(stdout, |number, line, _| {
            if wanted.binary_search(&number).is_ok() {
                analysis.run(line, &terms);
                found.push((number, intent_windows(line, &analysis.spans, &idf, each)));
            }
        })?;
        for index in 1..each {
            let mut placed = false;
            longer.retain(|candidate| {
                let window = found
                    .iter()
                    .find(|(line, _)| *line == candidate.line)
                    .and_then(|(_, windows)| windows.get(index));
                let Some(window) = window else {
                    return false;
                };
                placed |= layout.place(
                    candidate.line,
                    candidate.distinct,
                    window,
                    INTENT_EXCERPT,
                    false,
                );
                true
            });
            if !placed {
                break;
            }
        }
    }

    let mut shown = layout.shown;
    shown.sort_by_key(|shown| (shown.line, shown.start));

    let mut lines_shown: Vec<(usize, usize)> = Vec::new();
    let mut inside = 0usize;
    for entry in &shown {
        if lines_shown
            .last()
            .is_none_or(|&(line, _)| line != entry.line)
        {
            lines_shown.push((entry.line, entry.distinct));
            let matches = ranked
                .iter()
                .find(|candidate| candidate.line == entry.line)
                .map(|candidate| candidate.matches)
                .or_else(|| {
                    anchors
                        .iter()
                        .find(|anchor| anchor.0 == entry.line)
                        .map(|anchor| anchor.2)
                })
                .unwrap_or(0);
            let visible: usize = shown
                .iter()
                .filter(|other| other.line == entry.line)
                .map(|other| other.matches)
                .sum();
            inside += matches.saturating_sub(visible);
        }
    }
    let shown_every = lines_shown
        .iter()
        .filter(|&&(_, distinct)| distinct == terms.len())
        .count();
    let shown_some = lines_shown
        .iter()
        .filter(|&&(_, distinct)| distinct > 0 && distinct < terms.len())
        .count();
    let (every_left, some_left) = (every - shown_every, some - shown_some);

    let numbers: Vec<usize> = lines_shown.iter().map(|&(line, _)| line).collect();
    let (primary_runs, fallback_runs, left) = if every_left > 0 {
        (&distinct_every_runs, &every_runs, every_left)
    } else {
        (&distinct_some_runs, &some_runs, some_left)
    };
    let next = if roomy {
        let distinct_next = primary_runs.without(&numbers, INTENT_RANGES_SHOWN);
        if distinct_next.is_empty() {
            fallback_runs.without(&numbers, INTENT_RANGES_SHOWN)
        } else {
            distinct_next
        }
    } else {
        Vec::new()
    };
    let listed: usize = next.iter().map(|&(first, last)| last - first + 1).sum();
    let runs_text = if next.is_empty() {
        String::new()
    } else {
        let mut parts: Vec<String> = next
            .iter()
            .map(|&(first, last)| {
                if first == last {
                    first.to_string()
                } else {
                    format!("{first}-{last}")
                }
            })
            .collect();
        if listed < left {
            parts.push("…".to_owned());
        }
        format!(" ({})", parts.join(", "))
    };
    let log = next
        .first()
        .map(|&range| intent_log_clause(justless, run_id, range))
        .unwrap_or_default();

    let mut output = String::with_capacity(max_bytes);
    output.push_str(&header);
    for shown in &shown {
        output.push_str(&shown.entry);
    }
    let shown_duplicates = if roomy {
        duplicate_matches.min(every_left + some_left)
    } else {
        0
    };
    output.push_str(
        &IntentTrailer {
            several,
            every: every_left,
            some: some_left,
            duplicates: shown_duplicates,
            inside,
            cut,
            runs: &runs_text,
            log: &log,
        }
        .render(),
    );
    ensure!(
        output.len() <= max_bytes,
        "the focused preview needs more than {max_bytes} bytes"
    );
    Ok(output.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shebang(code: &str) -> Option<String> {
        Shebang::parse(code.as_bytes()).map(|line| line.program)
    }

    #[test]
    fn shebang_names_the_interpreter() {
        for (code, program) in [
            ("#!/bin/sh\necho ok", Some("sh")),
            ("#!/usr/bin/env python3\n", Some("python3")),
            ("#!/usr/bin/env -S python3 -u\n", Some("python3")),
            ("#!/usr/bin/env PYTHONUTF8=1 python3\n", Some("python3")),
            ("#!/usr/bin/env -u PYTHONPATH python3\n", Some("python3")),
            (
                "#! /usr/local/bin/python3.12\r\nprint(1)",
                Some("python3.12"),
            ),
            ("#!/usr/bin/env node\r\n", Some("node")),
            ("#!/usr/bin/env Rscript", Some("Rscript")),
            ("#!/usr/bin/env\n", None),
            ("#!/usr/bin/env -S\n", None),
            ("#!\n", None),
            ("print(1)\n#!/bin/sh", None),
        ] {
            assert_eq!(shebang(code).as_deref(), program, "{code:?}");
        }
    }

    #[test]
    fn shebang_keeps_options_and_variables() {
        let parse = |code: &str| Shebang::parse(code.as_bytes()).unwrap();
        let options = |code: &str| parse(code).options;
        assert_eq!(options("#!/bin/sh -e\nfalse"), ["-e"]);
        assert_eq!(options("#!/usr/bin/env -S bash -eu\r\n"), ["-eu"]);
        assert_eq!(options("#!/usr/bin/perl -w -T\n"), ["-w", "-T"]);
        assert_eq!(options("#!/usr/bin/env python3\n"), Vec::<String>::new());
        assert_eq!(
            options("#!/usr/bin/env -S deno run --allow-read=./data\n"),
            ["run", "--allow-read=./data"]
        );
        assert_eq!(
            parse("#!/usr/bin/env -S PYTHONUTF8=1 A=b=c python3 -X dev\n"),
            Shebang {
                program: "python3".into(),
                options: vec!["-X".into(), "dev".into()],
                env: vec![
                    ("PYTHONUTF8".into(), "1".into()),
                    ("A".into(), "b=c".into())
                ],
            }
        );
    }

    #[test]
    fn deno_and_bun_options_replace_the_default_run() {
        let prefix = |lang: Lang, options: &str| {
            let options: Vec<String> = options.split_whitespace().map(String::from).collect();
            let prefix = lang.prefix(&options);
            assert!(prefix.iter().all(|word| !word.contains(' ')), "{prefix:?}");
            prefix.join(" ")
        };
        assert_eq!(prefix(Lang::Deno, ""), "run --allow-all --quiet");
        assert_eq!(
            prefix(Lang::Deno, "run --allow-read=."),
            "run --allow-read=."
        );
        assert_eq!(prefix(Lang::Deno, "--allow-net"), "run --allow-net");
        assert_eq!(prefix(Lang::Bun, ""), "run");
        assert_eq!(prefix(Lang::Bun, "--smol"), "run --smol");
        assert_eq!(prefix(Lang::Sh, "-e"), "-e");
        assert!(Lang::Python3.prefix(&[]).is_empty());
    }

    #[test]
    fn saved_scripts_are_named_relative_to_the_working_directory() {
        let root = Path::new("/w");
        let script = Path::new("/w/.justless/runs/run-1/script.py");
        assert_eq!(
            relative(script, root, root),
            Path::new(".justless/runs/run-1/script.py")
        );
        assert_eq!(
            relative(script, Path::new("/w/src/app"), root),
            Path::new("../../.justless/runs/run-1/script.py")
        );
        assert_eq!(relative(script, Path::new("/elsewhere"), root), script);
    }

    /// A zombie left in the group, as under an init that does not reap, is not running.
    #[cfg(unix)]
    #[test]
    fn ps_tells_running_members_from_zombies() {
        use std::os::unix::process::CommandExt;
        if Command::new("ps").arg("-A").output().is_err() {
            return;
        }
        let mut sleeper = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let group = sleeper.id();
        assert!(running_in(group));
        sleeper.kill().unwrap();
        // Unreaped, the sleeper stays a zombie member of its group.
        std::thread::sleep(Duration::from_millis(200));
        assert!(!running_in(group));
        sleeper.wait().unwrap();
        assert!(!running_in(group));
    }

    #[test]
    fn interpreters_map_to_supported_languages() {
        for (name, lang) in [
            ("sh", Lang::Sh),
            ("dash", Lang::Sh),
            ("ash", Lang::Sh),
            ("bash", Lang::Bash),
            ("python", Lang::Python3),
            ("python3", Lang::Python3),
            ("python3.12", Lang::Python3),
            ("node", Lang::Node),
            ("nodejs", Lang::Node),
            ("ruby", Lang::Ruby),
            ("perl", Lang::Perl),
            ("deno", Lang::Deno),
            ("bun", Lang::Bun),
        ] {
            assert_eq!(Lang::from_interpreter(name), Some(lang), "{name}");
        }
        for name in ["Rscript", "python2", "python3.", "python3.x", "zsh", "env"] {
            assert_eq!(Lang::from_interpreter(name), None, "{name}");
        }
    }

    #[test]
    fn script_extensions_map_to_languages() {
        for (file, lang) in [
            ("tools/x.sh", Some(Lang::Sh)),
            ("x.bash", Some(Lang::Bash)),
            ("x.py", Some(Lang::Python3)),
            ("x.js", Some(Lang::Node)),
            ("x.mjs", Some(Lang::Node)),
            ("x.cjs", Some(Lang::Node)),
            ("x.rb", Some(Lang::Ruby)),
            ("x.pl", Some(Lang::Perl)),
            ("x.ts", None),
            ("Makefile", None),
        ] {
            assert_eq!(Lang::from_extension(Path::new(file)), lang, "{file}");
        }
        assert_eq!(Lang::parse("python"), Some(Lang::Python3));
        assert_eq!(Lang::parse("js"), Some(Lang::Node));
        assert_eq!(Lang::Bun.extension(), "ts");
        assert_eq!(Lang::Python3.candidates(), ["python3", "python"]);
    }

    #[test]
    fn json_exec_uses_deep_schema_jsonview_and_saves_bytes() {
        let root = Path::new("/workspace");
        let rows: Vec<String> = (1..=120)
            .map(|i| {
                format!(
                    r#"  {{"id": {i}, "service": "payments", "user": {{"name": "user{i}", "tier": "pro"}}, "metrics": {{"latency_ms": {}, "retries": {}}}, "status": "ok"}}"#,
                    10 + (i % 50),
                    i % 3
                )
            })
            .collect();
        let raw = format!("[\n{}\n]\n", rows.join(",\n"));
        assert!(raw.len() > 15_000, "raw={}", raw.len());

        let shaped = match shape_text_preview(&raw, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected deep-schema jsonview for large JSON array"),
        };
        assert!(shaped.len() <= 4096, "shaped={}", shaped.len());
        assert!(
            shaped.len() * 3 < raw.len(),
            "expected >66% reduction: raw={}, shaped={}",
            raw.len(),
            shaped.len()
        );
        assert!(shaped.starts_with("[JSON array as a table:"), "{shaped}");
        assert!(shaped.contains("user{name,tier=\"pro\"}"), "{shaped}");
        assert!(shaped.contains("metrics{latency_ms,retries}"), "{shaped}");
        assert!(shaped.contains("user120"), "{shaped}");
    }

    fn test_redactor() -> &'static justless_core::redact::Redactor {
        let dir = tempfile::TempDir::new().unwrap();
        let ws = Workspace::discover(Some(dir.path())).unwrap();
        justless_core::redact::for_workspace(&ws).expect("default redactor enabled")
    }

    #[test]
    fn json_exec_redacts_secrets_before_jsonview() {
        let root = Path::new("/workspace");
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "aB3dE6gH9jK2mN5pQ8rS1tU4vW7xY0zC3eF6");
        let rows: Vec<String> = (1..=80)
            .map(|i| {
                format!(
                    r#"  {{"id": {i}, "token": "{secret}", "user": {{"name": "u{i}", "role": "svc"}}, "ok": true}}"#
                )
            })
            .collect();
        let raw = format!("[\n{}\n]\n", rows.join(",\n"));
        assert!(raw.len() > 8_000);

        let shaped = match shape_text_preview(&raw, 4096, root, "stdout", false, Some(redactor)) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected redacted jsonview"),
        };
        assert!(shaped.len() <= 4096, "shaped={}", shaped.len());
        assert!(shaped.len() < raw.len());
        assert!(!shaped.contains(&secret), "secret leaked:\n{shaped}");
        assert!(shaped.contains("[redacted:"), "{shaped}");
    }

    #[test]
    fn ndjson_data_uses_jsonview_while_ndjson_logs_use_logview() {
        let root = Path::new("/workspace");

        // Pure NDJSON data records -> lossless jsonview.
        let data_ndjson: String = (1..=80)
            .map(|i| {
                format!(
                    r#"{{"id":{i},"sku":"SKU-{i:04}","warehouse":{{"region":"us-east","bin":{}}},"qty":{}}}"#,
                    i % 10,
                    i * 2
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        assert!(data_ndjson.len() > 4096);
        assert!(!looks_like_json_logs(&data_ndjson));
        let data_shaped = match shape_text_preview(&data_ndjson, 4096, root, "stdout", false, None)
        {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected jsonview for NDJSON data"),
        };
        assert!(
            data_shaped.starts_with("[JSON lines as a table:"),
            "{data_shaped}"
        );
        assert!(data_shaped.len() <= 4096);
        assert!(data_shaped.len() < data_ndjson.len() / 2);

        // NDJSON structured logs with late errors -> logview folds chatter & keeps errors.
        let mut log_lines = Vec::new();
        for i in 1..=200 {
            log_lines.push(format!(
                r#"{{"ts":"2026-04-01T10:00:{:02}.{:03}Z","level":"INFO","service":"api","msg":"GET /health 200 ok req_id={i}"}}"#,
                i % 60,
                i % 1000
            ));
        }
        log_lines.push(
            r#"{"ts":"2026-04-01T10:04:01.000Z","level":"ERROR","service":"api","msg":"database pool exhausted on shard-7"}"#
                .to_owned(),
        );
        log_lines.push(
            r#"{"ts":"2026-04-01T10:04:02.000Z","level":"WARN","service":"api","msg":"circuit breaker opened for payments"}"#
                .to_owned(),
        );
        let log_ndjson = log_lines.join("\n") + "\n";
        assert!(log_ndjson.len() > 18_000);
        assert!(looks_like_json_logs(&log_ndjson));

        let log_shaped = match shape_text_preview(&log_ndjson, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview for NDJSON structured logs"),
        };
        assert!(log_shaped.len() <= 4096);
        assert!(
            log_shaped.len() * 10 < log_ndjson.len(),
            "expected >90% reduction on NDJSON logs: raw={}, shaped={}",
            log_ndjson.len(),
            log_shaped.len()
        );
        assert!(
            log_shaped.contains("database pool exhausted on shard-7"),
            "{log_shaped}"
        );
        assert!(
            log_shaped.contains("circuit breaker opened for payments"),
            "{log_shaped}"
        );
        assert!(log_shaped.contains("[stdout:201]"), "{log_shaped}");
    }

    #[test]
    fn stacktrace_collapsing_preserves_workspace_and_redacted_frames() {
        let root = Path::new("/workspace");

        // 1. Python traceback (> 4096 raw) collapsing to fit in budget.
        let mut py = String::from("Traceback (most recent call last):\n");
        py.push_str(
            "  File \".justless/runs/run-1/script.py\", line 14, in main\n    fetch_orders()\n",
        );
        py.push_str(
            "  File \"/workspace/src/worker.py\", line 88, in fetch_orders\n    client.get(url)\n",
        );
        for i in 0..45 {
            py.push_str(&format!(
                "  File \"/usr/lib/python3.12/site-packages/urllib3/connectionpool.py\", line {}, in urlopen\n    response = self._make_request(conn, method, url, timeout=timeout, chunked=chunked)\n",
                100 + i
            ));
        }
        py.push_str("  File \"/workspace/src/retry.py\", line 22, in on_error\n    raise RuntimeError('upstream 503')\n");
        py.push_str("RuntimeError: upstream 503\n");
        assert!(py.len() > 4096, "py.len()={}", py.len());

        let py_shaped = match shape_text_preview(&py, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected collapsed Python stacktrace"),
        };
        assert!(py_shaped.len() <= 4096);
        assert!(
            py_shaped.len() * 4 < py.len(),
            "expected >75% reduction on Python trace: raw={}, shaped={}",
            py.len(),
            py_shaped.len()
        );
        assert!(
            py_shaped.contains(".justless/runs/run-1/script.py"),
            "{py_shaped}"
        );
        assert!(
            py_shaped.contains("/workspace/src/worker.py"),
            "{py_shaped}"
        );
        assert!(py_shaped.contains("/workspace/src/retry.py"), "{py_shaped}");
        assert!(
            py_shaped.contains("RuntimeError: upstream 503"),
            "{py_shaped}"
        );
        assert!(
            py_shaped.contains("runtime/dependency frames"),
            "{py_shaped}"
        );
        assert!(py_shaped.contains("in stdout:"), "{py_shaped}");

        // 2. Node.js stack trace (> 4096 raw).
        let mut node = String::from("Error: ECONNREFUSED 127.0.0.1:5432\n");
        node.push_str("    at connect (/workspace/src/db.js:42:11)\n");
        for i in 0..55 {
            node.push_str(&format!(
                "    at Layer.handle (/workspace/node_modules/express/lib/router/layer.js:{}:5)\n",
                90 + i
            ));
        }
        for i in 0..20 {
            node.push_str(&format!(
                "    at processTicksAndRejections (node:internal/process/task_queues:{}:5)\n",
                50 + i
            ));
        }
        node.push_str("    at Object.<anonymous> (.justless/runs/run-2/script.js:8:1)\n");
        assert!(node.len() > 4096, "node.len()={}", node.len());

        let node_shaped = match shape_text_preview(&node, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected collapsed Node stacktrace"),
        };
        assert!(node_shaped.len() <= 4096);
        assert!(
            node_shaped.len() * 5 < node.len(),
            "expected >80% reduction on Node trace: raw={}, shaped={}",
            node.len(),
            node_shaped.len()
        );
        assert!(
            node_shaped.contains("/workspace/src/db.js:42:11"),
            "{node_shaped}"
        );
        assert!(
            node_shaped.contains(".justless/runs/run-2/script.js:8:1"),
            "{node_shaped}"
        );
        assert!(node_shaped.contains("in stdout:"), "{node_shaped}");

        // 3. Ruby backtrace (> 4096 raw).
        let mut ruby = String::from(
            ".justless/runs/run-3/script.rb:12:in `process': connection reset (RuntimeError)\n",
        );
        ruby.push_str("\tfrom /workspace/lib/client.rb:44:in `fetch'\n");
        for i in 0..60 {
            ruby.push_str(&format!(
                "\tfrom /usr/lib/ruby/gems/3.2.0/gems/activerecord-7.1.3/lib/active_record/connection_adapters/abstract_adapter.rb:{}:in `exec_query'\n",
                200 + i
            ));
        }
        ruby.push_str("\tfrom .justless/runs/run-3/script.rb:20:in `<main>'\n");
        assert!(ruby.len() > 4096, "ruby.len()={}", ruby.len());

        let ruby_shaped = match shape_text_preview(&ruby, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected collapsed Ruby stacktrace"),
        };
        assert!(ruby_shaped.len() <= 4096);
        assert!(
            ruby_shaped.len() * 10 < ruby.len(),
            "expected >90% reduction on Ruby trace: raw={}, shaped={}",
            ruby.len(),
            ruby_shaped.len()
        );
        assert!(
            ruby_shaped.contains("/workspace/lib/client.rb:44"),
            "{ruby_shaped}"
        );
        assert!(
            ruby_shaped.contains(".justless/runs/run-3/script.rb:20"),
            "{ruby_shaped}"
        );
        assert!(ruby_shaped.contains("activerecord"), "{ruby_shaped}");
        assert!(ruby_shaped.contains("in stdout:3-62"), "{ruby_shaped}");

        // 4. Go, Rust, and Java stack traces collapse external frames while keeping workspace frames.
        let mut go = String::from("panic: nil pointer dereference\n\ngoroutine 1 [running]:\n");
        go.push_str("main.handleOrder(0x0)\n\t/workspace/cmd/server/main.go:42 +0x1a\n");
        for i in 0..35 {
            go.push_str(&format!(
                "net/http.(*conn).serve(0xc00012a000)\n\t/usr/local/go/src/net/http/server.go:{} +0x3c\n",
                1900 + i
            ));
        }
        go.push_str("main.main()\n\t/workspace/cmd/server/main.go:12 +0x20\n");
        let go_shaped = match shape_text_preview(&go, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected collapsed Go stacktrace"),
        };
        assert!(
            go_shaped.len() * 4 < go.len(),
            "raw={}, shaped={}",
            go.len(),
            go_shaped.len()
        );
        assert!(
            go_shaped.contains("/workspace/cmd/server/main.go:42"),
            "{go_shaped}"
        );
        assert!(go_shaped.contains("in stdout:"), "{go_shaped}");

        let mut rust =
            String::from("thread 'main' panicked at src/worker.rs:19:5:\nboom\nstack backtrace:\n");
        rust.push_str("   0: my_app::worker::run\n             at /workspace/src/worker.rs:19:5\n");
        for i in 1..=35 {
            rust.push_str(&format!(
                "  {i:2}: std::rt::lang_start_internal\n             at /rustc/abcdef/library/std/src/rt.rs:{}:13\n",
                120 + i
            ));
        }
        rust.push_str("  36: my_app::main\n             at /workspace/src/main.rs:7:5\n");
        let rust_shaped = match shape_text_preview(&rust, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected collapsed Rust backtrace"),
        };
        assert!(
            rust_shaped.len() * 4 < rust.len(),
            "raw={}, shaped={}",
            rust.len(),
            rust_shaped.len()
        );
        assert!(
            rust_shaped.contains("/workspace/src/worker.rs:19:5"),
            "{rust_shaped}"
        );
        assert!(
            rust_shaped.contains("/workspace/src/main.rs:7:5"),
            "{rust_shaped}"
        );
        assert!(rust_shaped.contains("in stdout:"), "{rust_shaped}");

        let mut java = String::from("java.lang.IllegalStateException: ledger locked\n");
        java.push_str("\tat com.acme.billing.Ledger.commit(Ledger.java:88)\n");
        for i in 0..55 {
            java.push_str(&format!(
                "\tat org.springframework.web.filter.OncePerRequestFilter.doFilter(OncePerRequestFilter.java:{})\n",
                100 + i
            ));
        }
        java.push_str("\tat com.acme.billing.App.main(App.java:14)\n");
        let java_shaped = match shape_text_preview(&java, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected collapsed Java stacktrace"),
        };
        assert!(
            java_shaped.len() * 5 < java.len(),
            "raw={}, shaped={}",
            java.len(),
            java_shaped.len()
        );
        assert!(
            java_shaped.contains("com.acme.billing.Ledger.commit"),
            "{java_shaped}"
        );
        assert!(
            java_shaped.contains("com.acme.billing.App.main"),
            "{java_shaped}"
        );
        assert!(java_shaped.contains("in stdout:"), "{java_shaped}");

        // 5. Redaction safety: a secret in a stack trace is redacted before collapsing and never leaks.
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "zY9xW8vU7tS6rQ5pO4nM3lK2jI1hG0fE9dC8");
        let ruby_secret = ruby.replace("connection reset", &format!("token={secret}"));
        let redacted_trace =
            match shape_text_preview(&ruby_secret, 4096, root, "stdout", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected collapsed redacted Ruby trace"),
            };
        assert!(!redacted_trace.contains(&secret), "{redacted_trace}");
        assert!(redacted_trace.contains("[redacted:"), "{redacted_trace}");
    }

    #[test]
    fn structured_logview_folds_repetitive_chatter_and_skips_plain_exports() {
        let root = Path::new("/workspace");

        // Plain numbered output must NOT be routed to logview.
        let numbered: String = (1..=500).map(|i| format!("line {i} ok\n")).collect();
        assert!(!looks_like_structured_logs(&numbered));
        assert!(matches!(
            shape_text_preview(&numbered, 1024, root, "stdout", false, None),
            ShapedText::Fallback
        ));

        // Timestamped / level-prefixed repetitive logs with embedded warnings/errors -> logview.
        let mut logs = String::new();
        for i in 1..=300 {
            logs.push_str(&format!(
                "2026-04-01T12:00:{:02}.{:03}Z INFO worker polling queue batch={} latency={}ms\n",
                i % 60,
                i % 1000,
                i,
                3 + (i % 5)
            ));
            if i == 150 {
                logs.push_str(
                    "2026-04-01T12:02:30.000Z ERROR worker failed to commit order_id=ORD-991: deadlock detected\n",
                );
            }
            if i == 250 {
                logs.push_str(
                    "2026-04-01T12:04:10.000Z WARN worker retry queue depth exceeded 500\n",
                );
            }
        }
        assert!(logs.len() > 20_000, "logs.len()={}", logs.len());
        assert!(looks_like_structured_logs(&logs));

        let folded = match shape_text_preview(&logs, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview folding for repetitive timestamped logs"),
        };
        assert!(folded.len() <= 4096);
        assert!(
            folded.len() * 10 < logs.len(),
            "expected >90% reduction on timestamped logs: raw={}, folded={}",
            logs.len(),
            folded.len()
        );
        assert!(folded.contains("deadlock detected"), "{folded}");
        assert!(
            folded.contains("retry queue depth exceeded 500"),
            "{folded}"
        );
        assert!(folded.contains("[stdout:151]"), "{folded}");

        // Secrets in structured logs are redacted before folding and never leak.
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "mN1oP2qR3sT4uV5wX6yZ7aB8cD9eF0gH1iJ2");
        let logs_with_secret = logs.replace("deadlock detected", &format!("auth={secret}"));
        let safe = match shape_text_preview(
            &logs_with_secret,
            4096,
            root,
            "stdout",
            false,
            Some(redactor),
        ) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected redacted logview"),
        };
        assert!(!safe.contains(&secret), "{safe}");
        assert!(safe.contains("[redacted:"), "{safe}");
    }

    #[test]
    fn intent_dedup_surfaces_distinct_matches_past_boilerplate_and_periodic_windows() {
        let dir = tempfile::TempDir::new().unwrap();

        // Case 1: 250 timestamp-varying boilerplate matches before 10 distinct matches.
        let mut lines = String::new();
        for i in 1..=250 {
            lines.push_str(&format!(
                "2026-04-01T10:{:02}:{:02}Z WARN payments timeout retrying\n",
                (i / 60) % 60,
                i % 60
            ));
        }
        let distinct_reasons = [
            "stripe_eu_504",
            "adyen_tls_reset",
            "card_vault_eof",
            "ledger_deadlock",
            "fx_quote_stale",
            "fraud_rpc_timeout",
            "bank_ach_rejected",
            "webhook_dns_nxdomain",
            "kms_sign_throttled",
            "redis_cluster_failover",
        ];
        for reason in distinct_reasons {
            lines.push_str(&format!(
                "2026-04-01T10:15:00Z ERROR payments timeout fatal cause={reason} detail=checkout_pipeline_v2\n"
            ));
        }
        let path = dir.path().join("boilerplate.log");
        fs::write(&path, &lines).unwrap();

        // Baseline focus::preview gets swamped by boilerplate and misses the distinct causes.
        let baseline = String::from_utf8(
            justless_core::focus::preview(&path, "payments timeout", 2048, "justless", "run-1")
                .unwrap(),
        )
        .unwrap();
        let baseline_distinct = distinct_reasons
            .iter()
            .filter(|&&r| baseline.contains(r))
            .count();

        let deduped = String::from_utf8(
            intent_preview(&path, "payments timeout", 2048, "justless", "run-1").unwrap(),
        )
        .unwrap();
        assert!(deduped.len() <= 2048, "len={}", deduped.len());
        let deduped_distinct = distinct_reasons
            .iter()
            .filter(|&&r| deduped.contains(r))
            .count();
        assert_eq!(
            deduped_distinct,
            distinct_reasons.len(),
            "expected all {} distinct causes (baseline got {baseline_distinct}):\n{deduped}",
            distinct_reasons.len()
        );
        assert!(deduped.contains("duplicates collapsed"), "{deduped}");
        assert!(deduped.len() < lines.len() / 8);

        // Case 2: One long line with periodic boilerplate chunks followed by distinct records.
        let mut long_line =
            r#"{"service":"payments","status":"timeout","reason":"retry"}, "#.repeat(90);
        for tag in [
            "vault_unreachable",
            "stripe_504",
            "ledger_deadlock",
            "kms_eof",
        ] {
            long_line.push_str(&format!(
                r#"{{"service":"payments","status":"timeout","reason":"{tag}","unique":true}}, "#
            ));
        }
        long_line.push('\n');
        let long_path = dir.path().join("long.log");
        fs::write(&long_path, &long_line).unwrap();

        let long_preview = String::from_utf8(
            intent_preview(&long_path, "payments timeout", 2048, "justless", "run-2").unwrap(),
        )
        .unwrap();
        assert!(long_preview.len() <= 2048, "len={}", long_preview.len());
        for tag in [
            "vault_unreachable",
            "stripe_504",
            "ledger_deadlock",
            "kms_eof",
        ] {
            assert!(
                long_preview.contains(tag),
                "missing distinct window {tag} in:\n{long_preview}"
            );
        }
        // Only one boilerplate window should appear, not a flood of identical repeats.
        let retry_windows = long_preview
            .lines()
            .filter(|l| {
                l.starts_with("stdout:1:")
                    && l.contains("\"reason\":\"retry\"")
                    && !l.contains("vault_unreachable")
            })
            .count();
        assert!(
            retry_windows <= 1,
            "expected at most 1 boilerplate window, got {retry_windows}:\n{long_preview}"
        );
    }

    #[test]
    fn exec_run_end_to_end_shapes_json_logs_and_stacktraces_with_exact_archive() {
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join(".justless.toml"), "").unwrap();
        let ws = Workspace::discover(Some(dir.path())).unwrap();

        let run_case = |args: &[&str]| -> (i32, serde_json::Value, PathBuf) {
            let before: HashSet<String> = fs::read_dir(ws.state.join("runs"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            let argv: Vec<&str> = std::iter::once("exec")
                .chain(args.iter().copied())
                .collect();
            let matches = command().try_get_matches_from(argv).unwrap();
            let status = run(&ws, &matches).unwrap();
            let new_dir = fs::read_dir(ws.state.join("runs"))
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    p.join("record.json").is_file()
                        && !before.contains(&p.file_name().unwrap().to_string_lossy().into_owned())
                })
                .expect("new run directory");
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(new_dir.join("record.json")).unwrap()).unwrap();
            (status, record, new_dir)
        };

        // 1. JSON-emitting script: shrinks dramatically and archives exact raw JSON.
        let json_script = r#"
printf '[\n'
i=1
while [ $i -le 120 ]; do
  sep=","
  if [ $i -eq 120 ]; then sep=""; fi
  printf '  {"id": %d, "service": "orders", "user": {"name": "user%d", "tier": "pro"}, "ok": true}%s\n' "$i" "$i" "$sep"
  i=$((i + 1))
done
printf ']\n'
"#;
        let (status, rec, run_dir) = run_case(&["--lang", "sh", json_script]);
        assert_eq!(status, 0);
        let raw_json = rec["raw_bytes"].as_u64().unwrap();
        let preview_json = rec["preview_bytes"].as_u64().unwrap();
        assert!(raw_json > 10_000, "raw_json={raw_json}");
        assert!(
            preview_json <= 4096 && preview_json * 3 < raw_json,
            "expected deep-schema jsonview shrinkage: raw={raw_json}, preview={preview_json}"
        );
        let archived_json = fs::read_to_string(run_dir.join("stdout")).unwrap();
        assert_eq!(archived_json.len() as u64, raw_json);
        let parsed: serde_json::Value = serde_json::from_str(&archived_json).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 120);

        // 2. Failing script with deep Python traceback on stdout (exit 7 preserved + archived exact).
        let trace_script = r#"
echo "Traceback (most recent call last):"
echo '  File ".justless/runs/run-x/script.py", line 9, in main'
echo "    sync()"
i=1
while [ $i -le 45 ]; do
  printf '  File "/usr/lib/python3.12/site-packages/urllib3/connectionpool.py", line %d, in urlopen\n' "$((100 + i))"
  echo "    response = self._make_request(conn, method, url, timeout=timeout, chunked=chunked)"
  i=$((i + 1))
done
echo '  File "src/sync.py", line 31, in sync'
echo "    raise RuntimeError('upstream 503')"
echo "RuntimeError: upstream 503"
exit 7
"#;
        let (status, rec, run_dir) = run_case(&["--lang", "sh", trace_script]);
        assert_eq!(status, 7);
        let raw_trace = rec["raw_bytes"].as_u64().unwrap();
        let preview_trace = rec["preview_bytes"].as_u64().unwrap();
        assert!(raw_trace > 4096, "raw_trace={raw_trace}");
        assert!(
            preview_trace * 4 < raw_trace,
            "expected >75% trace reduction: raw={raw_trace}, preview={preview_trace}"
        );
        assert_eq!(
            fs::metadata(run_dir.join("stdout")).unwrap().len(),
            raw_trace
        );

        // 3. Repetitive structured-log script (> 15 KB -> folded under 1 KB).
        let log_script = r#"
i=1
while [ $i -le 260 ]; do
  printf '2026-04-01T12:00:%02d.%03dZ INFO worker polling batch=%d latency=4ms\n' "$((i % 60))" "$((i % 1000))" "$i"
  if [ $i -eq 130 ]; then
    echo "2026-04-01T12:02:10.000Z ERROR worker commit failed: deadlock on orders"
  fi
  i=$((i + 1))
done
"#;
        let (status, rec, run_dir) = run_case(&["--lang", "sh", log_script]);
        assert_eq!(status, 0);
        let raw_logs = rec["raw_bytes"].as_u64().unwrap();
        let preview_logs = rec["preview_bytes"].as_u64().unwrap();
        assert!(raw_logs > 15_000, "raw_logs={raw_logs}");
        assert!(
            preview_logs * 10 < raw_logs,
            "expected >90% logview reduction: raw={raw_logs}, preview={preview_logs}"
        );
        assert_eq!(
            fs::metadata(run_dir.join("stdout")).unwrap().len(),
            raw_logs
        );
    }

    #[test]
    fn csvview_exec_redacts_before_formatting_and_replays_exact_original_csv() {
        let root = Path::new("/workspace");
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "qR7sT8uV9wX0yZ1aB2cD3eF4gH5iJ6kL7mN8");

        // 1. Redaction MUST run before csvview formatting (Tier 1 & Tier 2),
        // and stderr must never route through csvview.
        let mut tier1_csv =
            String::from("\"id\",\"service\",\"env\",\"token\",\"status\",\"amount\"\n");
        for i in 1..=50 {
            let status = if i % 20 == 0 { "err" } else { "ok" };
            tier1_csv.push_str(&format!(
                "\"{i}\",\"billing\",\"production\",\"{secret}\",\"{status}\",\"{:.2}\"\n",
                10.0 + (i as f64) * 1.25
            ));
        }
        assert!(matches!(
            shape_text_preview(&tier1_csv, 4096, root, "stderr", false, Some(redactor)),
            ShapedText::Fallback
        ));
        let shaped_t1 =
            match shape_text_preview(&tier1_csv, 4096, root, "stdout", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected redacted Tier 1 csvview"),
            };
        assert!(
            shaped_t1.starts_with("[CSV 50 rows × 6 cols"),
            "{shaped_t1}"
        );
        assert!(shaped_t1.len() <= 4096);
        assert!(shaped_t1.len() * 2 < tier1_csv.len());
        assert!(
            !shaped_t1.contains(&secret),
            "secret leaked into Tier 1 csvview:\n{shaped_t1}"
        );
        assert!(shaped_t1.contains("[redacted:"), "{shaped_t1}");

        let mut tier2_csv = String::from(
            "id,timestamp,service,env,region,status,api_token,latency_ms,amount_usd,note\n",
        );
        let regions = ["us-east-1", "eu-west-1", "us-west-2", "ap-south-1"];
        for i in 1..=1000 {
            let status = if i % 25 == 0 { "timeout" } else { "ok" };
            let tok = if i == 1 || i == 500 || i == 1000 {
                secret.as_str()
            } else {
                "public_key"
            };
            tier2_csv.push_str(&format!(
                "{i},2026-04-01T{:02}:{:02}:00Z,checkout,prod,{},{status},{tok},{},{:.2},trace_span_{i:06}\n",
                (i / 60) % 24,
                i % 60,
                regions[i % 4],
                12 + (i * 13) % 900,
                1.50 + (i as f64) * 0.75
            ));
        }
        assert!(tier2_csv.len() > 80_000, "raw={}", tier2_csv.len());
        let shaped_t2 =
            match shape_text_preview(&tier2_csv, 4096, root, "stdout", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected redacted Tier 2 csvview"),
            };
        assert!(
            shaped_t2.starts_with("[CSV 1000 rows × 10 cols · exact data in full log]\n"),
            "{shaped_t2}"
        );
        assert!(shaped_t2.len() <= 4096);
        assert!(
            shaped_t2.len() * 20 < tier2_csv.len(),
            "expected >95% reduction: raw={}, shaped={}",
            tier2_csv.len(),
            shaped_t2.len()
        );
        assert!(
            !shaped_t2.contains(&secret),
            "secret leaked into Tier 2 csvview:\n{shaped_t2}"
        );
        assert!(shaped_t2.contains("[redacted:"), "{shaped_t2}");
        assert!(shaped_t2.contains("[stdout:10-997]"), "{shaped_t2}");

        // 2. End-to-end `exec::run` emitting a 1,000-row ~100 KB CSV: preview shrinks >95%
        // via csvview while the archive and `capture::log` replay the exact original CSV.
        let dir = tempfile::TempDir::new().unwrap();
        fs::write(dir.path().join(".justless.toml"), "").unwrap();
        let ws = Workspace::discover(Some(dir.path())).unwrap();

        let csv_script = r#"
printf 'id,timestamp,service,env,region,status,active,latency_ms,amount_usd,request_note\n'
i=1
while [ $i -le 1000 ]; do
  case $((i % 4)) in
    0) region=us-east-1 ;;
    1) region=eu-west-1 ;;
    2) region=us-west-2 ;;
    *) region=ap-south-1 ;;
  esac
  if [ $((i % 25)) -eq 0 ]; then
    status=timeout
  elif [ $((i % 50)) -eq 1 ]; then
    status=err
  else
    status=ok
  fi
  if [ $((i % 3)) -eq 0 ]; then active=false; else active=true; fi
  if [ $((i % 100)) -eq 0 ]; then latency=""; else latency=$((4 + (i * 19) % 1847)); fi
  printf '%d,2026-01-01T%02d:%02d:00Z,checkout,prod,%s,%s,%s,%s,%d.50,checkout_trace_span_%06d_shard_%d\n' \
    "$i" "$(((i / 60) % 24))" "$((i % 60))" "$region" "$status" "$active" "$latency" "$((1 + (i % 400)))" "$i" "$((i % 16))"
  i=$((i + 1))
done
"#;
        let matches = command()
            .try_get_matches_from(["exec", "--lang", "sh", csv_script])
            .unwrap();
        let status = run(&ws, &matches).unwrap();
        assert_eq!(status, 0);

        let run_dir = fs::read_dir(ws.state.join("runs"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.join("record.json").is_file())
            .expect("recorded CSV run directory");
        let rec: serde_json::Value =
            serde_json::from_slice(&fs::read(run_dir.join("record.json")).unwrap()).unwrap();
        let raw_bytes = rec["raw_bytes"].as_u64().unwrap();
        let preview_bytes = rec["preview_bytes"].as_u64().unwrap();
        assert!(raw_bytes >= 95_000, "raw_bytes={raw_bytes}");
        assert!(
            preview_bytes <= 4096 && preview_bytes * 20 < raw_bytes,
            "expected >95% csvview reduction: raw={raw_bytes}, preview={preview_bytes}"
        );

        let stdout_path = run_dir.join("stdout");
        let archived = fs::read_to_string(&stdout_path).unwrap();
        assert_eq!(archived.len() as u64, raw_bytes);
        let archived_lines: Vec<&str> = archived.lines().collect();
        assert_eq!(archived_lines.len(), 1001);
        assert_eq!(
            archived_lines[0],
            "id,timestamp,service,env,region,status,active,latency_ms,amount_usd,request_note"
        );
        assert!(
            archived_lines[1].starts_with("1,2026-01-01T00:01:00Z,checkout,prod,eu-west-1,err,")
        );
        assert!(
            archived_lines[1000]
                .starts_with("1000,2026-01-01T16:40:00Z,checkout,prod,us-east-1,timeout,")
        );

        // Verify `shape_stdout` produces the Tier 2 CSV schema preview pointing at exact lines.
        let run_id = run_dir.file_name().unwrap().to_string_lossy().into_owned();
        let preview = String::from_utf8(
            shape_stdout(
                &stdout_path,
                &run_id,
                4096,
                None,
                &ws.root,
                "justless",
                false,
            )
            .unwrap()
            .expect("csvview preview"),
        )
        .unwrap();
        assert!(
            preview.starts_with("[CSV 1000 rows × 10 cols · exact data in full log]\n"),
            "{preview}"
        );
        assert!(
            preview.contains("... 988 rows omitted [stdout:10-997] ..."),
            "{preview}"
        );
        assert!(archived_lines[9].starts_with("9,"));
        assert!(archived_lines[996].starts_with("996,"));

        // Verify `justless log` (`capture::log`) replays exact original bytes and exact omitted range.
        let replayed_all =
            crate::capture::log(&run_dir, &[crate::capture::Stream::Stdout], 1, usize::MAX)
                .unwrap();
        assert_eq!(replayed_all, raw_bytes);
        let expected_omitted_bytes: usize =
            archived_lines[9..=996].iter().map(|l| l.len() + 1).sum();
        let replayed_slice =
            crate::capture::log(&run_dir, &[crate::capture::Stream::Stdout], 10, 997).unwrap();
        assert_eq!(replayed_slice as usize, expected_omitted_bytes);
    }

    #[test]
    fn lossless_only_mode_skips_lossy_logs_and_outline_while_keeping_bijective_views() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // 1. Structured logs are lossy -> Fallback in lossless_only mode, and shape_stdout returns None.
        let mut logs = String::new();
        for i in 0..80 {
            logs.push_str(&format!(
                "2026-11-26T10:00:{:02}Z INFO service=api req={i} ok\n",
                i % 60
            ));
        }
        assert!(matches!(
            shape_text_preview_with_mode(&logs, 1024, root, "stdout", false, None, true),
            ShapedText::Fallback
        ));
        let log_file = root.join("logs.out");
        fs::write(&log_file, &logs).unwrap();
        assert!(
            shape_stdout_with_mode(
                &log_file, "run-1", 1024, None, root, "justless", false, true, None
            )
            .unwrap()
            .is_none()
        );

        // 2. Bijective JSON compacts without clipping even when budget is tiny.
        let mut rows = String::from("[");
        for i in 0..60 {
            if i > 0 {
                rows.push(',');
            }
            rows.push_str(&format!(
                "{{\"id\":{i},\"service\":\"svc-{i}\",\"env\":\"prod\",\"region\":\"us-east-1\"}}"
            ));
        }
        rows.push(']');
        let json_shaped =
            match shape_text_preview_with_mode(&rows, 512, root, "stdout", false, None, true) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected bijective jsonview in lossless_only mode"),
            };
        assert!(json_shaped.len() < rows.len());
        assert!(!json_shaped.contains("more lines of this view"));
        assert!(json_shaped.contains("svc-0") && json_shaped.contains("svc-59"));
    }

    #[test]
    fn ansi_fast_path_and_wave8_to_11_compatibility_in_exec_shaper() {
        let root = Path::new("/workspace");

        // 1. Zero-alloc ANSI fast path borrows plain strings and strips colored ones.
        assert!(matches!(strip_ansi("plain log line"), Cow::Borrowed(_)));
        assert_eq!(strip_ansi("\x1b[31merror\x1b[0m"), "error");

        // 2. UTF-8 BOM RFC 4180 CSV compacts in both default and lossless_only modes.
        let mut bom_csv =
            String::from("\u{feff}\"id\",\"service\",\"env\",\"status\",\"amount\"\n");
        for i in 1..=60 {
            let status = if i % 20 == 0 { "err" } else { "ok" };
            bom_csv.push_str(&format!(
                "\"{i}\",\"checkout\",\"prod\",\"{status}\",\"{:.2}\"\n",
                10.0 + (i as f64) * 0.5
            ));
        }
        let csv_lossless =
            match shape_text_preview_with_mode(&bom_csv, 512, root, "stdout", false, None, true) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected bijective csvview for UTF-8 BOM CSV in lossless_only mode"),
            };
        assert!(
            csv_lossless.starts_with("[CSV 60 rows × 5 cols"),
            "{csv_lossless}"
        );
        assert!(!csv_lossless.contains("rows omitted"), "{csv_lossless}");
        assert!(csv_lossless.contains("service=checkout"), "{csv_lossless}");
        assert!(csv_lossless.len() < bom_csv.len());

        // 3. Escaped-pipe Markdown table compacts cleanly in lossless_only and bounded modes.
        let mut md_table =
            String::from("| id | env | expr | status |\n| --- | --- | --- | --- |\n");
        for i in 1..=40 {
            let status = if i == 17 { "fail" } else { "pass" };
            md_table.push_str(&format!("| {i:03} | prod | a \\| b_{i:02} | {status} |\n"));
        }
        let table_lossless =
            match shape_text_preview_with_mode(&md_table, 512, root, "stdout", false, None, true) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected bijective tableview for escaped-pipe table"),
            };
        assert!(
            table_lossless.starts_with("[table: 40 rows, TSV;"),
            "{table_lossless}"
        );
        assert!(
            table_lossless.contains(r"a \\| b_17") || table_lossless.contains("a | b_17"),
            "{table_lossless}"
        );
        assert!(table_lossless.len() < md_table.len());

        // 4. Zap/Pino/K8s JSON & plain klog bursts route to logview, and respect lossless_only.
        let mut json_burst = String::new();
        for i in 1..=40 {
            json_burst.push_str(&format!(
                r#"{{"time":{},"level":30,"service":"gateway","msg":"ok /orders/{i} 200 {}ms"}}"#,
                1_712_001_700_000u64 + (i as u64) * 1000,
                i + 2
            ));
            json_burst.push('\n');
        }
        json_burst.push_str(
            r#"{"time":1712001750000,"level":50,"service":"gateway","msg":"upstream timeout","route":"/checkout","req_id":"req-42"}"#,
        );
        json_burst.push('\n');
        let folded_json = match shape_text_preview(&json_burst, 2048, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview folding for Pino JSON burst"),
        };
        assert!(folded_json.contains("×40"), "{folded_json}");
        assert!(
            folded_json.contains("upstream timeout") && folded_json.contains("req_id=req-42"),
            "{folded_json}"
        );

        let mut klog_burst = String::new();
        for i in 1..=40 {
            klog_burst.push_str(&format!(
                "I1125 10:00:{:02}.123456       1 sync.go:88] Synced pod default/web-{i:04}\n",
                i % 60
            ));
        }
        klog_burst.push_str(
            "E1125 10:01:00.654321       1 sync.go:104] Failed to bind volume pvc-orders\n",
        );
        let folded_klog = match shape_text_preview(&klog_burst, 2048, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview folding for klog burst"),
        };
        assert!(folded_klog.contains("×40"), "{folded_klog}");
        assert!(
            folded_klog.contains("Failed to bind volume pvc-orders"),
            "{folded_klog}"
        );
        assert!(matches!(
            shape_text_preview_with_mode(&klog_burst, 2048, root, "stdout", false, None, true),
            ShapedText::Fallback
        ));

        // 5. Rust and Dart/Flutter stacktraces collapse external frames while lossless_only skips them.
        let mut rust_trace = String::from(
            "thread 'main' panicked at src/billing.rs:42:5:\noverflow\nstack backtrace:\n",
        );
        rust_trace.push_str("   0: billing::charge\n             at ./src/billing.rs:42:5\n");
        for i in 1..=12 {
            rust_trace.push_str(&format!(
                "   {i}: std::rt::lang_start_internal\n             at /rustc/abcdef/library/std/src/rt.rs:{}\n",
                100 + i
            ));
        }
        let rust_collapsed =
            match shape_text_preview(&rust_trace, 4096, root, "stderr", false, None) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected Rust stacktrace collapse"),
            };
        assert!(
            rust_collapsed.contains("src/billing.rs:42:5"),
            "{rust_collapsed}"
        );
        assert!(
            rust_collapsed.contains("runtime/dependency frames"),
            "{rust_collapsed}"
        );
        assert!(matches!(
            shape_text_preview_with_mode(&rust_trace, 4096, root, "stderr", false, None, true),
            ShapedText::Fallback
        ));

        let mut dart_trace = String::from("Unhandled exception:\nStateError: bad state\n");
        dart_trace.push_str("#0      CheckoutBloc.submit (package:app/checkout.dart:88:7)\n");
        for i in 1..=12 {
            dart_trace.push_str(&format!(
                "#{i:<6} _rootRunUnary (dart:async/zone.dart:{}:47)\n",
                1400 + i
            ));
        }
        let dart_collapsed =
            match shape_text_preview(&dart_trace, 4096, root, "stderr", false, None) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected Dart stacktrace collapse"),
            };
        assert!(
            dart_collapsed.contains("package:app/checkout.dart:88:7"),
            "{dart_collapsed}"
        );
        assert!(
            dart_collapsed.contains("runtime/dependency frames"),
            "{dart_collapsed}"
        );
        assert!(matches!(
            shape_text_preview_with_mode(&dart_trace, 4096, root, "stderr", false, None, true),
            ShapedText::Fallback
        ));
    }

    #[test]
    fn wave15_to_17_stacktraces_dotnet_php_elixir_and_ruby34_collapse_cleanly() {
        let root = Path::new("/workspace");
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "aB1cD2eF3gH4iJ5kL6mN7oP8qR9sT0uV1wX2");

        // 1. .NET / C# stacktrace
        let mut dotnet = String::from(
            "Unhandled exception. System.InvalidOperationException: Ledger batch locked\n",
        );
        dotnet.push_str("   at Acme.Billing.LedgerService.Commit(String id) in /workspace/src/LedgerService.cs:line 88\n");
        for i in 0..35 {
            dotnet.push_str(&format!(
                "   at Microsoft.AspNetCore.Mvc.Infrastructure.ActionMethodExecutor.Execute(Object target, Object[] args) in /_/src/Mvc/Executor.cs:line {}\n",
                100 + i
            ));
        }
        dotnet.push_str(
            "   at Acme.Billing.Program.Main(String[] args) in /workspace/src/Program.cs:line 14\n",
        );
        let dotnet_shaped = match shape_text_preview(&dotnet, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected .NET stacktrace collapse"),
        };
        assert!(dotnet_shaped.len() * 4 < dotnet.len(), "{dotnet_shaped}");
        assert!(
            dotnet_shaped.contains("LedgerService.cs:line 88"),
            "{dotnet_shaped}"
        );
        assert!(
            dotnet_shaped.contains("Program.cs:line 14"),
            "{dotnet_shaped}"
        );
        assert!(
            dotnet_shaped.contains("runtime/dependency frames"),
            "{dotnet_shaped}"
        );
        assert!(dotnet_shaped.contains("in stdout:"), "{dotnet_shaped}");

        // 2. PHP / Laravel / Symfony stacktrace
        let mut php = String::from(
            "Fatal error: Uncaught RuntimeException: Invoice lock failed in /workspace/app/Services/Billing.php:42\nStack trace:\n",
        );
        php.push_str(
            "#0 /workspace/app/Services/Billing.php(42): App\\Services\\Billing->commit()\n",
        );
        for i in 1..=35 {
            php.push_str(&format!(
                "#{i} /workspace/vendor/laravel/framework/src/Illuminate/Pipeline/Pipeline.php({}): Illuminate\\Pipeline\\Pipeline->Illuminate\\Pipeline\\{{closure}}()\n",
                140 + i
            ));
        }
        php.push_str("#36 /workspace/public/index.php(17): Illuminate\\Foundation\\Application->handleRequest()\n#37 {main}\n");
        let php_shaped = match shape_text_preview(&php, 4096, root, "stderr", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected PHP stacktrace collapse"),
        };
        assert!(php_shaped.len() * 4 < php.len(), "{php_shaped}");
        assert!(
            php_shaped.contains("/workspace/app/Services/Billing.php(42)"),
            "{php_shaped}"
        );
        assert!(
            php_shaped.contains("/workspace/public/index.php(17)"),
            "{php_shaped}"
        );
        assert!(php_shaped.contains("in stderr:"), "{php_shaped}");

        // 3. Elixir / OTP stacktrace
        let mut elixir = String::from("** (RuntimeError) checkout timeout\n");
        elixir.push_str("    (my_app 0.1.0) lib/my_app/checkout.ex:48: MyApp.Checkout.submit/2\n");
        for i in 0..35 {
            elixir.push_str(&format!(
                "    (phoenix 1.7.14) lib/phoenix/router.ex:{}: Phoenix.Router.__call__/5\n",
                420 + i
            ));
        }
        elixir.push_str(
            "    (my_app 0.1.0) lib/my_app_web/endpoint.ex:12: MyAppWeb.Endpoint.call/2\n",
        );
        let elixir_shaped = match shape_text_preview(&elixir, 4096, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected Elixir stacktrace collapse"),
        };
        assert!(elixir_shaped.len() * 4 < elixir.len(), "{elixir_shaped}");
        assert!(
            elixir_shaped.contains("lib/my_app/checkout.ex:48"),
            "{elixir_shaped}"
        );
        assert!(
            elixir_shaped.contains("lib/my_app_web/endpoint.ex:12"),
            "{elixir_shaped}"
        );
        assert!(elixir_shaped.contains("phoenix"), "{elixir_shaped}");
        assert!(elixir_shaped.contains("in stdout:"), "{elixir_shaped}");

        // 4. Ruby 3.4 single-quoted frames + secret redaction BEFORE collapsing
        let mut ruby34 =
            format!("app/checkout.rb:12:in 'Checkout#charge': auth={secret} (RuntimeError)\n");
        ruby34.push_str("\tfrom /workspace/app/worker.rb:31:in 'Worker#perform'\n");
        for i in 0..35 {
            ruby34.push_str(&format!(
                "\tfrom /usr/local/bundle/gems/sidekiq-7.2.0/lib/sidekiq/processor.rb:{}:in 'Sidekiq::Processor#dispatch'\n",
                200 + i
            ));
        }
        ruby34.push_str("\tfrom /workspace/bin/worker:9:in '<main>'\n");
        let ruby_shaped =
            match shape_text_preview(&ruby34, 4096, root, "stderr", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected Ruby 3.4 stacktrace collapse"),
            };
        assert!(
            !ruby_shaped.contains(&secret),
            "secret leaked:\n{ruby_shaped}"
        );
        assert!(ruby_shaped.contains("[redacted:"), "{ruby_shaped}");
        assert!(ruby_shaped.contains("sidekiq"), "{ruby_shaped}");
        assert!(
            ruby_shaped.contains("/workspace/app/worker.rb:31"),
            "{ruby_shaped}"
        );
        assert!(ruby_shaped.contains("in stderr:"), "{ruby_shaped}");
    }

    #[test]
    fn wave15_to_17_logview_handles_logfmt_clf_envoy_and_slash_timestamps() {
        let root = Path::new("/workspace");
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "kL3mN4oP5qR6sT7uV8wX9yZ0aB1cD2eF3gH4");

        // 1. Logfmt (quoted level + unquoted level + ts+msg without level) with pinned error
        let mut logfmt = String::new();
        for i in 1..=120 {
            logfmt.push_str(&format!(
                "time=2026-12-27T10:00:{:02}Z level=\"info\" component=ingester msg=\"flushed batch\" batch_id=b-{i:04} latency={}ms\n",
                i % 60,
                5 + i % 15
            ));
        }
        logfmt.push_str(&format!(
            "time=2026-12-27T10:03:01Z level=\"error\" component=ingester msg=\"parquet write failed\" err=\"disk_full\" token={secret}\n"
        ));
        assert!(looks_like_structured_logs(&logfmt));
        let folded_lf =
            match shape_text_preview(&logfmt, 2048, root, "stdout", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected logview for logfmt stream"),
            };
        assert!(folded_lf.len() <= 2048);
        assert!(folded_lf.len() * 8 < logfmt.len(), "{folded_lf}");
        assert!(folded_lf.contains("parquet write failed"), "{folded_lf}");
        assert!(folded_lf.contains("[stdout:121]"), "{folded_lf}");
        assert!(!folded_lf.contains(&secret), "secret leaked:\n{folded_lf}");
        assert!(folded_lf.contains("[redacted:"), "{folded_lf}");

        // 2. CLF / Combined HTTP access logs (Nginx/Apache) pinning 503 while folding 200s
        let mut clf = String::new();
        for i in 1..=160 {
            clf.push_str(&format!(
                "10.0.1.{} - - [27/Dec/2026:10:00:{:02} +0000] \"GET /api/v1/orders/{} HTTP/1.1\" 200 {} \"-\" \"curl/8.7.1\"\n",
                (i % 40) + 1,
                i % 60,
                1000 + i,
                400 + i
            ));
        }
        clf.push_str(&format!(
            "10.0.1.9 - - [27/Dec/2026:10:03:11 +0000] \"POST /api/v1/checkout?key={secret} HTTP/1.1\" 503 182 \"-\" \"curl/8.7.1\"\n"
        ));
        assert!(looks_like_structured_logs(&clf));
        let folded_clf = match shape_text_preview(&clf, 2048, root, "stdout", false, Some(redactor))
        {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview for CLF HTTP access logs"),
        };
        assert!(folded_clf.len() <= 2048);
        assert!(folded_clf.len() * 8 < clf.len(), "{folded_clf}");
        assert!(folded_clf.contains("503"), "{folded_clf}");
        assert!(folded_clf.contains("[stdout:161]"), "{folded_clf}");
        assert!(
            !folded_clf.contains(&secret),
            "secret leaked:\n{folded_clf}"
        );
        assert!(folded_clf.contains("[redacted:"), "{folded_clf}");

        // 3. Envoy timestamped access logs & Go slash-dated logs
        let mut envoy = String::new();
        for i in 1..=80 {
            envoy.push_str(&format!(
                "[2026-12-27T10:00:{:02}.123Z] \"GET /api/items/{i} HTTP/1.1\" 200 - 0 512 4 3 \"-\" \"envoy\"\n",
                i % 60
            ));
        }
        envoy.push_str(
            "[2026-12-27T10:01:40.456Z] \"POST /api/charge HTTP/1.1\" 502 UF 0 98 102 100 \"-\" \"envoy\"\n",
        );
        assert!(looks_like_structured_logs(&envoy));
        let folded_envoy = match shape_text_preview(&envoy, 2048, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview for Envoy access logs"),
        };
        assert!(folded_envoy.contains("502"), "{folded_envoy}");
        assert!(folded_envoy.contains("[stdout:81]"), "{folded_envoy}");

        let mut go_slash = String::new();
        for i in 1..=80 {
            go_slash.push_str(&format!(
                "2026/12/27 10:00:{:02} worker synced shard={i} ok\n",
                i % 60
            ));
        }
        go_slash.push_str("2026/12/27 10:02:00 ERROR shard-9 checksum mismatch\n");
        assert!(looks_like_structured_logs(&go_slash));
        let folded_go = match shape_text_preview(&go_slash, 2048, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview for Go slash-dated logs"),
        };
        assert!(folded_go.contains("checksum mismatch"), "{folded_go}");
        assert!(folded_go.contains("[stdout:81]"), "{folded_go}");
    }

    #[test]
    fn deptree_auto_shaping_covers_all_15_ecosystems_and_fails_closed_on_non_trees() {
        let root = Path::new("/workspace");

        // 1. cargo tree (forward)
        let mut cargo = String::from("acme-app v0.1.0 (/workspace)\n");
        for i in 0..25 {
            cargo.push_str(&format!(
                "├── service_{i:02} v1.0.{i}\n│   ├── serde v1.0.219\n│   │   └── serde_derive v1.0.219 (proc-macro)\n│   └── syn v2.0.98 (*)\n"
            ));
        }
        cargo.push_str("└── anyhow v1.0.95\n");

        // 2. npm ls
        let mut npm = String::from("acme-web@1.0.0 /workspace\n");
        for i in 0..25 {
            npm.push_str(&format!(
                "├── pkg-{i:02}@1.2.{i}\n│   ├── lodash@4.17.21 deduped\n│   └── chalk@5.3.0\n"
            ));
        }
        npm.push_str("└── UNMET PEER DEPENDENCY react@^19.0.0\n");

        // 3. pnpm list
        let mut pnpm = String::from("acme-web@1.0.0 /workspace\n\ndependencies:\n");
        for i in 0..25 {
            pnpm.push_str(&format!(
                "├── mod-{i:02} 1.0.{i}\n│   ├── debug 4.3.7\n│   └── ms 2.1.3\n"
            ));
        }
        pnpm.push_str("└── zod 3.24.1\n");

        // 4. yarn list
        let mut yarn = String::from("yarn list v1.22.22\n");
        for i in 0..25 {
            yarn.push_str(&format!(
                "├─ lib-{i:02}@2.0.{i}\n│  ├─ tslib@2.8.1\n│  └─ semver@7.6.3\n"
            ));
        }
        yarn.push_str("└─ express@4.21.1\n");

        // 5. pipdeptree
        let mut pip = String::new();
        for i in 0..20 {
            pip.push_str(&format!(
                "service-{i:02}==1.0.{i}\n├── requests [required: >=2.31, installed: 2.32.3]\n│   ├── urllib3 [required: >=1.21.1, installed: 2.2.3]\n│   └── certifi [required: >=2017.4.17, installed: 2024.8.30]\n└── pydantic [required: >=2.0, installed: 2.9.2]\n"
            ));
        }

        // 6. uv tree
        let mut uv = String::from("acme-py v0.1.0\n");
        for i in 0..25 {
            uv.push_str(&format!(
                "├── svc-{i:02} v1.0.{i} (group: dev)\n│   ├── httpx v0.27.2\n│   └── anyio v4.6.2 (*)\n"
            ));
        }
        uv.push_str("└── pytest v8.3.4\n");

        // 7. go mod graph
        let mut gomod = String::new();
        for i in 0..45 {
            gomod.push_str(&format!(
                "github.com/acme/app github.com/acme/mod{i:02}@v1.2.{i}\n"
            ));
            gomod.push_str(&format!(
                "github.com/acme/mod{i:02}@v1.2.{i} golang.org/x/sys@v0.27.0\n"
            ));
            gomod.push_str(&format!(
                "github.com/acme/mod{i:02}@v1.2.{i} golang.org/x/net@v0.31.0\n"
            ));
        }

        // 8. mvn dependency:tree (must route to deptree, NOT logview!)
        let mut mvn = String::from(
            "[INFO] Scanning for projects...\n[INFO] --- dependency:3.8.0:tree (default-cli) @ billing ---\n[INFO] com.acme:billing:jar:1.0.0\n",
        );
        for i in 0..25 {
            mvn.push_str(&format!(
                "[INFO] +- com.acme:mod-{i:02}:jar:1.0.{i}:compile\n[INFO] |  +- org.slf4j:slf4j-api:jar:2.0.16:compile\n[INFO] |  \\- com.fasterxml.jackson.core:jackson-databind:jar:2.18.1:compile\n"
            ));
        }
        mvn.push_str("[INFO] \\- junit:junit:jar:4.13.2:test\n[INFO] BUILD SUCCESS\n");

        // 9. gradle dependencies
        let mut gradle = String::from(
            "> Task :dependencies\ncompileClasspath - Compile classpath for source set 'main'.\n",
        );
        for i in 0..25 {
            gradle.push_str(&format!(
                "+--- com.acme:mod-{i:02}:1.0.{i}\n|    +--- org.slf4j:slf4j-api:2.0.16\n|    \\--- com.google.guava:guava:32.1.3-jre -> 33.3.1-jre\n"
            ));
        }
        gradle.push_str("\\--- org.jetbrains.kotlin:kotlin-stdlib:2.0.21\n");

        // 10. dart pub deps
        let mut dart = String::from("Dart SDK 3.6.0\nacme_app 1.0.0\n\ndependencies:\n");
        for i in 0..25 {
            dart.push_str(&format!(
                "|-- pkg_{i:02} 1.0.{i}\n|   |-- collection 1.19.0\n|   `-- meta 1.16.0\n"
            ));
        }
        dart.push_str("`-- http 1.2.2\n");

        // 11. poetry show --tree
        let mut poetry = String::new();
        for i in 0..20 {
            poetry.push_str(&format!(
                "service-{i:02} 1.0.{i} Internal microservice package\n├── requests >=2.31,<3.0\n│   ├── urllib3 >=1.21.1,<3\n│   └── certifi >=2017.4.17\n└── typing-extensions >=4.12.0\n"
            ));
        }

        // 12. composer show --tree
        let mut composer = String::new();
        for i in 0..20 {
            composer.push_str(&format!(
                "acme/service-{i:02} v1.0.{i} Service module\n├── psr/log ^3.0\n├── symfony/http-foundation ^7.1\n│   └── symfony/polyfill-mbstring ~1.15\n└── php >=8.2\n"
            ));
        }

        // 13. mix deps.tree
        let mut mix = String::from("acme_app\n");
        for i in 0..25 {
            mix.push_str(&format!(
                "├── svc_{i:02} ~> 1.0 (Hex package)\n│   ├── jason ~> 1.4 (Hex package)\n│   └── telemetry ~> 1.2 (Hex package)\n"
            ));
        }
        mix.push_str("└── phoenix ~> 1.7 (Hex package)\n");

        // 14. swift package show-dependencies
        let mut swift = String::from("AcmeApp</workspace>\n");
        for i in 0..25 {
            swift.push_str(&format!(
                "├── svc-{i:02}<https://github.com/acme/svc-{i:02}.git@1.0.{i}>\n│   ├── swift-nio<https://github.com/apple/swift-nio.git@2.70.0>\n│   └── swift-log<https://github.com/apple/swift-log.git@1.6.1>\n"
            ));
        }
        swift.push_str(
            "└── swift-argument-parser<https://github.com/apple/swift-argument-parser.git@1.5.0>\n",
        );

        // 15. dotnet list package
        let mut dotnet = String::from(
            "Project 'Acme.Billing' has the following package references\n   [net8.0]:\n   Top-level Package                     Requested   Resolved\n",
        );
        for i in 0..20 {
            dotnet.push_str(&format!(
                "   > Acme.Module.{i:02}                       1.0.{i}       1.0.{i}\n"
            ));
        }
        dotnet.push_str("\n   Transitive Package                    Resolved\n");
        for i in 0..45 {
            dotnet.push_str(&format!(
                "   > System.Runtime.Helper.{i:02}             8.0.{}\n",
                i % 10
            ));
        }

        for (name, sample, expected_marker) in [
            ("cargo tree", cargo.as_str(), "cargo tree"),
            ("npm ls", npm.as_str(), "npm ls"),
            ("pnpm list", pnpm.as_str(), "pnpm list"),
            ("yarn list", yarn.as_str(), "yarn list"),
            ("pipdeptree", pip.as_str(), "pipdeptree"),
            ("uv tree", uv.as_str(), "uv tree"),
            ("go mod graph", gomod.as_str(), "go mod graph"),
            ("mvn dependency:tree", mvn.as_str(), "mvn dependency:tree"),
            (
                "gradle dependencies",
                gradle.as_str(),
                "gradle dependencies",
            ),
            ("dart pub deps", dart.as_str(), "dart pub deps"),
            ("poetry show --tree", poetry.as_str(), "poetry show --tree"),
            (
                "composer show --tree",
                composer.as_str(),
                "composer show --tree",
            ),
            ("mix deps.tree", mix.as_str(), "mix deps.tree"),
            (
                "swift deps",
                swift.as_str(),
                "swift package show-dependencies",
            ),
            (
                "dotnet list package",
                dotnet.as_str(),
                "dotnet list package",
            ),
        ] {
            let shaped = match shape_text_preview(sample, 1600, root, "stdout", false, None) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected deptree view for {name}"),
            };
            assert!(
                shaped.len() <= 1600 && shaped.len() < sample.len(),
                "{name}: len={} raw={}",
                shaped.len(),
                sample.len()
            );
            assert!(
                shaped.contains(expected_marker),
                "{name}: expected {expected_marker:?} in:\n{shaped}"
            );
            assert!(
                shaped.contains("[stdout:"),
                "{name}: expected archive pointer in:\n{shaped}"
            );
            // lossless_only mode skips lossy deptree compaction.
            assert!(
                matches!(
                    shape_text_preview_with_mode(sample, 1600, root, "stdout", false, None, true),
                    ShapedText::Fallback
                ),
                "{name}: lossless_only must skip deptree"
            );
        }

        // Negative control: plain filesystem `tree` listing must NOT trigger deptree.
        let mut fs_tree = String::from(".\n");
        for i in 0..40 {
            fs_tree.push_str(&format!(
                "├── dir_{i:02}\n│   ├── main.rs\n│   └── mod.rs\n"
            ));
        }
        fs_tree.push_str("└── Cargo.toml\n");
        assert!(matches!(
            shape_text_preview(&fs_tree, 1024, root, "stdout", false, None),
            ShapedText::Fallback
        ));

        // Secret redaction runs BEFORE deptree formatting.
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "pQ5rS6tU7vW8xY9zA0bC1dE2fG3hI4jK5lM6");
        let npm_secret = npm.replace("react@^19.0.0", &format!("token={secret}"));
        let safe_npm =
            match shape_text_preview(&npm_secret, 1600, root, "stdout", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected redacted npm deptree"),
            };
        assert!(!safe_npm.contains(&secret), "secret leaked:\n{safe_npm}");
        assert!(safe_npm.contains("[redacted:"), "{safe_npm}");
    }

    #[test]
    fn unified_diff_buildkit_and_failure_first_stderr_edge_cases() {
        let root = Path::new("/workspace");
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "uV7wX8yZ9aB0cD1eF2gH3iJ4kL5mN6oP7qR8");

        // 1. Unified diff emitted on stdout compacts with archive pointers and redacts secrets first.
        let mut diff = String::new();
        for f in 0..8 {
            diff.push_str(&format!(
                "diff --git a/src/mod_{f}.rs b/src/mod_{f}.rs\nindex 1111111..2222222 100644\n--- a/src/mod_{f}.rs\n+++ b/src/mod_{f}.rs\n@@ -1,22 +1,22 @@\n"
            ));
            for line in 0..18 {
                diff.push_str(&format!(
                    " fn unchanged_{f}_{line}() {{ /* context padding */ }}\n"
                ));
            }
            if f == 0 {
                diff.push_str(&format!(
                    "-const TOKEN: &str = \"{secret}\";\n+const TOKEN: &str = \"\";\n"
                ));
            } else {
                diff.push_str(&format!("-let v = {f};\n+let v = {};\n", f + 1));
            }
        }
        assert!(diff.len() > 5000);
        let shaped_diff =
            match shape_text_preview(&diff, 2048, root, "stdout", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected unified diff compaction"),
            };
        assert!(shaped_diff.len() <= 2048 && shaped_diff.len() < diff.len());
        assert!(shaped_diff.contains("src/mod_0.rs"), "{shaped_diff}");
        assert!(
            !shaped_diff.contains(&secret),
            "secret leaked:\n{shaped_diff}"
        );

        // 2. BuildKit transcript compacts cleanly on stdout and stderr.
        let mut bk = String::from(
            "#1 [internal] load build definition from Dockerfile\n#1 transferring dockerfile: 412B done\n#1 DONE 0.0s\n#2 [internal] load metadata for docker.io/library/rust:1.91\n#2 DONE 0.4s\n#3 [builder 1/4] FROM docker.io/library/rust:1.91\n#3 CACHED\n#4 [builder 2/4] RUN cargo build --release\n",
        );
        for i in 0..80 {
            bk.push_str(&format!(
                "#4 1.{i:02}    Compiling crate_dep_{i:02} v1.0.{i} (/usr/local/cargo/registry/src)\n"
            ));
        }
        bk.push_str("#4 DONE 12.3s\n#5 exporting to image\n#5 DONE 0.2s\n");
        let shaped_bk = match shape_text_preview(&bk, 1024, root, "stderr", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected BuildKit compaction"),
        };
        assert!(shaped_bk.len() <= 1024 && shaped_bk.len() < bk.len());
        assert!(shaped_bk.contains("[stderr:"), "{shaped_bk}");

        // 3. Oversized stderr error + stacktrace compacts failure-first instead of blind Fallback.
        let mut stderr_dump = String::new();
        for i in 1..=140 {
            stderr_dump.push_str(&format!(
                "processing item {i:03} payload_chunk_abcdefghijklmnopqrstuvwxyz_0123456789\n"
            ));
        }
        stderr_dump.push_str(&format!(
            "Fatal error: Uncaught RuntimeException: upstream token={secret} rejected in /workspace/app/Pay.php:91\nStack trace:\n"
        ));
        stderr_dump.push_str("#0 /workspace/app/Pay.php(91): App\\Pay->charge()\n");
        for i in 1..=20 {
            stderr_dump.push_str(&format!(
                "#{i} /workspace/vendor/guzzlehttp/guzzle/src/Client.php({}): GuzzleHttp\\Client->send()\n",
                100 + i
            ));
        }
        stderr_dump.push_str("#21 /workspace/app/Cli.php(12): App\\Pay->run()\n#22 {main}\n");
        for i in 1..=60 {
            stderr_dump.push_str(&format!(
                "cleanup step {i:03} trailing_noise_abcdefghijklmnopqrstuvwxyz_0123456789\n"
            ));
        }
        assert!(stderr_dump.len() > 10_000);
        let shaped_err =
            match shape_text_preview(&stderr_dump, 1536, root, "stderr", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected failure-first stderr compaction"),
            };
        assert!(shaped_err.len() <= 1536, "len={}", shaped_err.len());
        assert!(
            shaped_err.contains("Fatal error: Uncaught RuntimeException"),
            "{shaped_err}"
        );
        assert!(
            shaped_err.contains("/workspace/app/Pay.php(91)"),
            "{shaped_err}"
        );
        assert!(shaped_err.contains("[stderr:141-"), "{shaped_err}");
        assert!(
            !shaped_err.contains(&secret),
            "secret leaked:\n{shaped_err}"
        );
        assert!(shaped_err.contains("[redacted:"), "{shaped_err}");

        // 4. Failing stdout (exit != 0) with embedded diagnostics does NOT blindly truncate the middle.
        let dir = tempfile::tempdir().unwrap();
        let failing_out = dir.path().join("failing.out");
        let mut out_body = String::new();
        for i in 1..=120 {
            out_body.push_str(&format!(
                "step {i:03} normal progress output padding_0123456789\n"
            ));
        }
        out_body.push_str("** (RuntimeError) checkout invariant broken\n");
        out_body.push_str("    (my_app 0.1.0) lib/checkout.ex:19: MyApp.Checkout.run/1\n");
        for i in 1..=120 {
            out_body.push_str(&format!(
                "after {i:03} normal teardown output padding_0123456789\n"
            ));
        }
        fs::write(&failing_out, &out_body).unwrap();
        let shaped_fail = shape_stdout_with_mode(
            &failing_out,
            "run-fail",
            1024,
            None,
            root,
            "justless",
            false,
            false,
            Some(1),
        )
        .unwrap()
        .expect("failure-first stdout preview");
        let shaped_fail_str = String::from_utf8(shaped_fail).unwrap();
        assert!(shaped_fail_str.len() <= 1024);
        assert!(
            shaped_fail_str.contains("** (RuntimeError) checkout invariant broken"),
            "{shaped_fail_str}"
        );
        assert!(
            shaped_fail_str.contains("justless log run-fail --stream stdout"),
            "{shaped_fail_str}"
        );

        // 5. Empty and binary/NUL inputs fail safe without panicking.
        assert!(matches!(
            shape_text_preview("", 1024, root, "stdout", false, None),
            ShapedText::Fallback
        ));
        assert!(matches!(
            shape_text_preview("{\"a\":1}\0binary", 1024, root, "stdout", false, None),
            ShapedText::Fallback
        ));
        let bin_file = dir.path().join("bin.out");
        let mut bin_bytes = vec![0xffu8, 0xfe, 0x00, b'\n'];
        bin_bytes.extend_from_slice(&[b'x'; 2048]);
        fs::write(&bin_file, &bin_bytes).unwrap();
        let _ = shape_stdout_with_mode(
            &bin_file,
            "run-bin",
            1024,
            None,
            root,
            "justless",
            false,
            false,
            Some(0),
        )
        .unwrap();
    }

    #[test]
    fn wave29_logview_routes_rust_tracing_python_uvicorn_structlog_serilog_clef_and_otel_json() {
        let root = Path::new("/workspace");
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "aB1cD2eF3gH4iJ5kL6mN7oP8qR9sT0uV1wX2");

        // 1. Rust `tracing-subscriber` (with and without timestamps) & `env_logger`
        let mut rust_logs = String::new();
        for i in 1..=60 {
            let ss = i % 60;
            rust_logs.push_str(&format!(
                "2026-12-27T10:00:{ss:02}.{i:06}Z  INFO request{{req_id=req-{i:04}}}: orders_svc::http: handled GET /api/orders/{} status=200 latency_ms=1.{i}\n",
                1000 + i
            ));
            if i <= 20 {
                rust_logs.push_str(&format!(
                    "[2026-12-27T10:00:{ss:02}Z INFO  orders_svc::worker] synced batch id={i} elapsed=5ms\n"
                ));
            }
        }
        rust_logs.push_str(&format!(
            "[2026-12-27T10:01:23Z ERROR orders_svc::db] pool exhausted auth={secret}\n"
        ));
        assert!(looks_like_structured_logs(&rust_logs));
        let shaped_rust =
            match shape_text_preview(&rust_logs, 2048, root, "stdout", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected logview for Rust tracing/env_logger"),
            };
        assert!(shaped_rust.len() <= 2048 && shaped_rust.len() * 4 < rust_logs.len());
        assert!(shaped_rust.contains("pool exhausted"), "{shaped_rust}");
        assert!(shaped_rust.contains("[stdout:81]"), "{shaped_rust}");
        assert!(
            !shaped_rust.contains(&secret),
            "secret leaked:\n{shaped_rust}"
        );
        assert!(shaped_rust.contains("[redacted:"), "{shaped_rust}");

        // Un-timestamped Rust `tracing-subscriber` (`without_time()`).
        let mut nots_tracing = String::new();
        for i in 1..=40 {
            nots_tracing.push_str(&format!(
                "  info orders_svc::http: handled GET /health/{i} status=200 latency_ms={i}ms\n"
            ));
        }
        nots_tracing.push_str("  error orders_svc::db: write timeout shard=4\n");
        assert!(looks_like_structured_logs(&nots_tracing));
        let shaped_nots = match shape_text_preview(&nots_tracing, 2048, root, "stdout", false, None)
        {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview for untimestamped tracing-subscriber"),
        };
        assert!(shaped_nots.contains("write timeout"), "{shaped_nots}");
        assert!(shaped_nots.contains("[stdout:41]"), "{shaped_nots}");

        // 2. Python `uvicorn` + `gunicorn` + `logging` + un-timestamped `structlog` ConsoleRenderer
        let mut py_logs = String::new();
        for i in 1..=50 {
            py_logs.push_str(&format!(
                "INFO:     127.0.0.1:{} - \"GET /health HTTP/1.1\" 200 OK\n",
                50000 + i
            ));
        }
        for i in 1..=25 {
            py_logs.push_str(&format!(
                "[2026-12-27 10:00:{:02} +0000] [12001] [INFO] Worker heartbeat ok\n",
                i % 60
            ));
        }
        py_logs.push_str(
            "INFO:     10.0.0.9:51125 - \"POST /api/orders HTTP/1.1\" 500 Internal Server Error\n",
        );
        py_logs.push_str("[2026-12-27 10:01:15 +0000] [12001] [CRITICAL] WORKER TIMEOUT\n");
        assert!(looks_like_structured_logs(&py_logs));
        let shaped_py = match shape_text_preview(&py_logs, 2048, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview for Python uvicorn/gunicorn"),
        };
        assert!(
            shaped_py.contains("500 Internal Server Error"),
            "{shaped_py}"
        );
        assert!(shaped_py.contains("WORKER TIMEOUT"), "{shaped_py}");
        assert!(shaped_py.contains("×50"), "{shaped_py}");

        // Un-timestamped `structlog` ConsoleRenderer (`[info     ]`) + Python `logging.basicConfig()`
        let mut structlog = String::new();
        for i in 1..=40 {
            structlog.push_str(&format!(
                "[info     ] order_synced                   order_id={i} latency_ms=2.{i}\n"
            ));
            structlog.push_str(&format!("INFO:app.orders:processed order {}\n", 9000 + i));
        }
        structlog
            .push_str("[error    ] payment_failed                 order_id=9999 err=declined\n");
        assert!(looks_like_structured_logs(&structlog));
        let shaped_sl = match shape_text_preview(&structlog, 2048, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview for untimestamped structlog/logging"),
        };
        assert!(shaped_sl.contains("payment_failed"), "{shaped_sl}");
        assert!(shaped_sl.contains("[stdout:81]"), "{shaped_sl}");

        // 3. Serilog CLEF NDJSON (both with `@l` and default-Info without `@l`) routes to logview, NOT jsonview!
        let mut clef = String::new();
        for i in 1..=40 {
            clef.push_str(&format!(
                r#"{{"@t":"2026-12-27T10:01:{:02}.0000000Z","@mt":"Processed invoice {{Id}}","@m":"Processed invoice {i}","SourceContext":"Billing.Worker","Id":{i}}}"#,
                i % 60
            ));
            clef.push('\n');
        }
        clef.push_str(&format!(
            r#"{{"@t":"2026-12-27T10:01:45.0000000Z","@m":"Failed to settle invoice 99 token={secret}","@l":"Error","SourceContext":"Billing.Worker"}}"#
        ));
        clef.push('\n');
        assert!(looks_like_json_logs(&clef));
        assert!(looks_like_structured_logs(&clef));
        let shaped_clef =
            match shape_text_preview(&clef, 2048, root, "stdout", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected logview for Serilog CLEF NDJSON"),
            };
        assert!(
            shaped_clef.contains("Errors & warnings:")
                && shaped_clef.contains("Failed to settle invoice 99"),
            "expected logview folding (not jsonview):\n{shaped_clef}"
        );
        assert!(shaped_clef.contains("[stdout:41]"), "{shaped_clef}");
        assert!(!shaped_clef.contains(&secret), "{shaped_clef}");
        assert!(shaped_clef.contains("[redacted:"), "{shaped_clef}");

        // 4. OpenTelemetry OTLP JSON NDJSON routes to logview, NOT jsonview!
        let mut otlp = String::new();
        for i in 1..=40 {
            let ns = 1_766_829_600_000_000_000u64 + (i as u64) * 1_000_000_000;
            otlp.push_str(&format!(
                r#"{{"timeUnixNano":"{ns}","severityNumber":9,"body":{{"stringValue":"synced span batch {i}"}},"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"otel-ingest"}}}}]}}}}"#
            ));
            otlp.push('\n');
        }
        otlp.push_str(
            r#"{"timeUnixNano":"1766829645000000000","severityText":"ERROR","severityNumber":17,"body":{"stringValue":"exporter dropped batch"},"resource":{"service.name":"otel-ingest"},"attributes":{"http.response.status_code":503}}"#,
        );
        otlp.push('\n');
        assert!(looks_like_json_logs(&otlp));
        let shaped_otlp = match shape_text_preview(&otlp, 2048, root, "stdout", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected logview for OTLP JSON NDJSON"),
        };
        assert!(
            shaped_otlp.contains("Errors & warnings:")
                && shaped_otlp.contains("exporter dropped batch"),
            "expected logview folding (not jsonview):\n{shaped_otlp}"
        );
        assert!(shaped_otlp.contains("[stdout:41]"), "{shaped_otlp}");

        // Negative control: plain non-log NDJSON data must NOT route to logview.
        let mut plain_ndjson = String::new();
        for i in 1..=20 {
            plain_ndjson.push_str(&format!(
                r#"{{"id":{i},"sku":"SKU-{i:04}","qty":{}}}"#,
                i * 2
            ));
            plain_ndjson.push('\n');
        }
        assert!(!looks_like_json_logs(&plain_ndjson));
        assert!(!looks_like_structured_logs(&plain_ndjson));
    }

    #[test]
    fn wave29_swift_asan_tsan_ubsan_gdb_and_3level_chained_exceptions_in_exec() {
        let root = Path::new("/workspace");
        let redactor = test_redactor();
        let secret = format!("ghp_{}", "zY9xW8vU7tS6rQ5pO4nM3lK2jI1hG0fE9dC8");

        // 1. Swift/Apple crash backtrace through native collapse AND oversized failure-first
        let mut swift_big = String::new();
        for i in 1..=80 {
            swift_big.push_str(&format!(
                "setup step {i:03} padding_text_for_swift_crash_test_0123456789\n"
            ));
        }
        swift_big.push_str(&format!(
            "Fatal error: Unexpectedly found nil while unwrapping an Optional value token={secret}\n"
        ));
        swift_big.push_str("Thread 0 Crashed:\n");
        swift_big.push_str("0   libswiftCore.dylib              0x0000000190011223 _assertionFailure(_:_:file:line:flags:) + 264\n");
        swift_big.push_str("1   MyApp                           0x0000000104a2b3c4 OrderService.create(_:) + 124 (OrderService.swift:42)\n");
        for i in 2..=12 {
            swift_big.push_str(&format!(
                "{i:<3} SwiftUI                         0x00000001a23456{i:02} ViewGraph.step{i}() + 44\n"
            ));
        }
        swift_big.push_str("13  MyApp                           0x0000000104a10004 main + 32\n");
        for i in 1..=40 {
            swift_big.push_str(&format!(
                "teardown step {i:03} trailing_noise_padding_0123456789\n"
            ));
        }
        let swift_shaped =
            match shape_text_preview(&swift_big, 1536, root, "stderr", false, Some(redactor)) {
                ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
                _ => panic!("expected failure-first Swift crash compaction"),
            };
        assert!(swift_shaped.len() <= 1536, "len={}", swift_shaped.len());
        assert!(
            swift_shaped.contains("Fatal error: Unexpectedly found nil"),
            "{swift_shaped}"
        );
        assert!(swift_shaped.contains("Thread 0 Crashed:"), "{swift_shaped}");
        assert!(
            swift_shaped.contains("OrderService.swift:42"),
            "{swift_shaped}"
        );
        assert!(swift_shaped.contains("SwiftUI"), "{swift_shaped}");
        assert!(!swift_shaped.contains(&secret), "{swift_shaped}");
        assert!(swift_shaped.contains("[redacted:"), "{swift_shaped}");

        // 2. C/C++ ASan + UBSan + GDB backtrace through failure-first stderr compaction
        let mut asan_big = String::new();
        for i in 1..=80 {
            asan_big.push_str(&format!(
                "running native suite step {i:03} padding_0123456789abcdef\n"
            ));
        }
        asan_big.push_str(
            "==12345==ERROR: AddressSanitizer: heap-use-after-free on address 0x602000000010\n",
        );
        asan_big.push_str("READ of size 8 at 0x602000000010 thread T0\n");
        asan_big.push_str(
            "    #0 0x55a123456789 in OrderService::create() /workspace/src/orders.cpp:42:5\n",
        );
        for i in 1..=10 {
            asan_big.push_str(&format!(
                "    #{i} 0x7f8a123450{i:02} in std::__invoke_impl<void> (/usr/lib/x86_64-linux-gnu/libstdc++.so.6+0x123{i:02})\n"
            ));
        }
        asan_big.push_str("    #11 0x55a123450001 in main /workspace/src/main.cpp:18:3\n");
        asan_big.push_str(
            "SUMMARY: AddressSanitizer: heap-use-after-free /workspace/src/orders.cpp:42:5 in OrderService::create()\n",
        );
        let asan_shaped = match shape_text_preview(&asan_big, 1536, root, "stderr", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected failure-first ASan compaction"),
        };
        assert!(asan_shaped.len() <= 1536, "len={}", asan_shaped.len());
        assert!(
            asan_shaped.contains("==12345==ERROR: AddressSanitizer: heap-use-after-free"),
            "{asan_shaped}"
        );
        assert!(
            asan_shaped.contains("/workspace/src/orders.cpp:42:5"),
            "{asan_shaped}"
        );
        assert!(
            asan_shaped.contains("runtime/dependency frames (libstdc++)"),
            "{asan_shaped}"
        );
        assert!(
            asan_shaped.contains("/workspace/src/main.cpp:18:3"),
            "{asan_shaped}"
        );

        // 3. 3-level Python chained exception inside oversized stderr keeps ALL 3 causes!
        let mut py_chain = String::new();
        for i in 1..=80 {
            py_chain.push_str(&format!(
                "worker preflight line {i:03} padding_0123456789abcdef\n"
            ));
        }
        py_chain.push_str(concat!(
            "Traceback (most recent call last):\n",
            "  File \"/workspace/.venv/lib/python3.11/site-packages/sqlalchemy/engine/base.py\", line 1418, in execute\n",
            "    return meth(self, params)\n",
            "  File \"/workspace/.venv/lib/python3.11/site-packages/sqlalchemy/engine/base.py\", line 1638, in _exec\n",
            "    return self._ctx()\n",
            "  File \"/workspace/.venv/lib/python3.11/site-packages/sqlalchemy/engine/base.py\", line 1967, in _single\n",
            "    self.dialect.do_execute()\n",
            "  File \"/workspace/src/db.py\", line 29, in insert_order\n",
            "    cursor.execute(sql)\n",
            "psycopg.errors.UniqueViolation: duplicate key value\n",
            "\n",
            "The above exception was the direct cause of the following exception:\n",
            "\n",
            "Traceback (most recent call last):\n",
            "  File \"/workspace/src/orders.py\", line 42, in create_order\n",
            "    return insert_order(order)\n",
            "RuntimeError: failed to create order\n",
            "\n",
            "During handling of the above exception, another exception occurred:\n",
            "\n",
            "Traceback (most recent call last):\n",
            "  File \"/workspace/src/api.py\", line 18, in post_order\n",
            "    return create_order(body)\n",
            "ValueError: request rejected\n",
        ));
        let py_shaped = match shape_text_preview(&py_chain, 2048, root, "stderr", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected failure-first 3-level Python chained exception"),
        };
        assert!(py_shaped.len() <= 2048, "len={}", py_shaped.len());
        assert!(
            py_shaped.contains("psycopg.errors.UniqueViolation: duplicate key value"),
            "level 1 cause missing:\n{py_shaped}"
        );
        assert!(
            py_shaped.contains("RuntimeError: failed to create order"),
            "level 2 cause missing:\n{py_shaped}"
        );
        assert!(
            py_shaped.contains("ValueError: request rejected"),
            "level 3 cause missing:\n{py_shaped}"
        );
        assert!(py_shaped.contains("/workspace/src/db.py"), "{py_shaped}");
        assert!(
            py_shaped.contains("/workspace/src/orders.py"),
            "{py_shaped}"
        );
        assert!(py_shaped.contains("/workspace/src/api.py"), "{py_shaped}");
        assert!(
            py_shaped.contains("runtime/dependency frames (sqlalchemy)"),
            "{py_shaped}"
        );

        // 4. 3-level Java `Caused by:` and `.NET` `---> System.*` chains stay intact!
        let mut dotnet_big = String::new();
        for i in 1..=80 {
            dotnet_big.push_str(&format!(
                "dotnet startup line {i:03} padding_0123456789abcdef\n"
            ));
        }
        dotnet_big.push_str(concat!(
            "System.InvalidOperationException: Order processing failed\n",
            " ---> System.Net.Http.HttpRequestException: Connection refused (payments:443)\n",
            " ---> System.Net.Sockets.SocketException (111): Connection refused\n",
            "   at System.Net.Sockets.Socket.ThrowException(SocketError error)\n",
            "   at System.Net.Sockets.Socket.GetResult(Int16 token)\n",
            "   at System.Net.Sockets.Socket.Wait(Task connectTask)\n",
            "   at System.Net.Http.HttpConnectionPool.ConnectToTcpHostAsync(String host)\n",
            "   --- End of inner exception stack trace ---\n",
            "   at MyApp.Clients.PaymentClient.ChargeAsync(Order order) in /workspace/src/PaymentClient.cs:line 54\n",
            "   --- End of inner exception stack trace ---\n",
            "   at MyApp.Api.OrdersController.Post() in /workspace/src/OrdersController.cs:line 28\n",
        ));
        let dn_shaped = match shape_text_preview(&dotnet_big, 2048, root, "stderr", false, None) {
            ShapedText::Ready(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("expected failure-first 3-level .NET chained exception"),
        };
        assert!(dn_shaped.len() <= 2048);
        assert!(
            dn_shaped.contains("System.InvalidOperationException: Order processing failed"),
            "{dn_shaped}"
        );
        assert!(
            dn_shaped.contains("---> System.Net.Http.HttpRequestException:"),
            "{dn_shaped}"
        );
        assert!(
            dn_shaped.contains("---> System.Net.Sockets.SocketException"),
            "{dn_shaped}"
        );
        assert!(
            dn_shaped.contains("PaymentClient.cs:line 54")
                && dn_shaped.contains("OrdersController.cs:line 28"),
            "{dn_shaped}"
        );
    }
}
