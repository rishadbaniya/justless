//! `justless mcp`: a stdio Model Context Protocol server for the read-only
//! navigation commands, and project-level setup for MCP clients.
//!
//! Protocol: MCP revision 2026-07-28
//! <https://modelcontextprotocol.io/specification/2026-07-28>. A request that
//! declares `_meta["io.modelcontextprotocol/protocolVersion"]` is served
//! statelessly, as that revision requires. Clients that predate it open with
//! the `initialize` handshake of revisions 2024-11-05 through 2025-11-25, which
//! this dual-era server also answers
//! <https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning#backward-compatibility-with-initialization-based-versions>.
//!
//! Messages are newline-delimited JSON-RPC 2.0 on stdin and stdout, and stdout
//! carries nothing else. A client that negotiates 2025-03-26 may also send a
//! batch array on one line, which is answered with one array. Each tool call runs the equivalent CLI command in a
//! child process, so command output can never interleave with protocol
//! messages. Mutating commands (`run`, `edit`, `mask`, `init`) are not exposed,
//! so the client's own permission flow still governs every change.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufRead, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgMatches, Command};
use serde_json::{Map, Value, json};
use toml_edit::{Array, DocumentMut, Item, Table};

use justless_core::workspace::{Workspace, lock_state, private_dir, write_text};

/// Revisions served statelessly through per-request `_meta`.
const MODERN_VERSIONS: &[&str] = &["2026-07-28"];
/// Revisions negotiated through `initialize`, newest first.
const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// The only revision whose clients may send JSON-RPC batches.
const BATCH_VERSION: &str = "2025-03-26";

const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const UNSUPPORTED_VERSION: i64 = -32022;

/// Tool lists never change while the server runs.
const LIST_TTL_MS: u64 = 3_600_000;

const INSTRUCTIONS: &str = "Justless indexes this repository's source, docs and configuration. \
Use these tools before reading whole files or grepping. `map` orients you in an unfamiliar \
repository (supports explain, cycles, unused). For a how or where question, start with `lookup`, \
which ranks the code, docs and config that best match it (add logs=true for captured logs or \
graph=true to trace paths). `pack` gathers budgeted evidence for a task, with links, changes and \
recent failures. `context` shows source around a location, symbol, Git diff or captured run; \
repeated `context`/`pack` reads in a session return deltas unless fresh=true. `query` and `path` \
follow symbols and the links between them. `affected` lists what depends on a symbol, file or the \
Git changes, and the tests to run. `review` builds a blast-radius PR review pack with risk and \
coverage gaps. `find` searches literal text. `read` (file or files) with outline=true lists \
symbols so `expand` or `code` can fetch only the lines you need. `filters` inspects active and \
built-in output filters and hook routing. `log`, `search`, `history`, `recall` and `resume` \
reopen captured runs, archived tool outputs and recent activity. Pass json=true on tools that \
support it for structured output. File paths are relative to the repository root; `budget` is \
max output bytes.";

pub fn command() -> Command<'static> {
    Command::new("mcp")
        .about(
            "Serve read-only navigation tools over MCP stdio, or add the server to client config",
        )
        .arg(
            Arg::new("install")
                .long("install")
                .value_name("CLIENT")
                .multiple_values(true)
                .multiple_occurrences(true)
                .possible_values(Client::NAMES)
                .help("Add the server to a client's project config instead of serving"),
        )
        .arg(
            Arg::new("global")
                .long("global")
                .requires("install")
                .help("With --install, write to the client's user-level MCP config where supported (claude, cursor, codex, gemini, kiro, agy, windsurf)"),
        )
}

pub fn run(workspace: &Workspace, matches: &ArgMatches) -> Result<()> {
    if let Some(names) = matches.values_of("install") {
        let clients = names.map(Client::parse).collect::<Result<BTreeSet<_>>>()?;
        return install_with_scope(workspace, &clients, matches.is_present("global"));
    }
    serve(workspace)
}

// ---------------------------------------------------------------------------
// Protocol loop

/// A paged log is accounted for by the server once it knows the delivered size.
pub const PAGED_REPLAY: &str = "JUSTLESS_PAGED_REPLAY";

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

fn new_session() -> String {
    let seq = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    let seed = format!(
        "mcp-{}-{}-{seq}",
        std::process::id(),
        justless_state::history::now_ms()
    );
    format!(
        "mcp-{}",
        &justless_state::capture::source_digest(seed.as_bytes())[..24]
    )
}

#[derive(Clone, Copy)]
enum Paged<'a> {
    Log(&'a Map<String, Value>),
    Recall(&'a Map<String, Value>),
}

struct Server {
    root: PathBuf,
    /// The served project, where a run a `log` page replays is looked up first.
    workspace: Workspace,
    exe: PathBuf,
    /// Stable per-server session key passed to `context` and `pack` so repeated
    /// reads return `seen::Memory` deltas instead of reprinting unchanged code.
    session: String,
    initialized: bool,
    /// The revision negotiated through `initialize`.
    version: Option<&'static str>,
}

struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }
}

fn serve(workspace: &Workspace) -> Result<()> {
    let mut server = Server {
        root: workspace.root.clone(),
        workspace: workspace.clone(),
        exe: std::env::current_exe().context("locate the justless executable")?,
        session: new_session(),
        initialized: false,
        version: None,
    };
    eprintln!("justless mcp: serving {} over stdio", server.root.display());
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if let Some(response) = server.handle(&line) {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

fn reply(id: Value, outcome: Result<Value, RpcError>) -> Value {
    match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => {
            let mut body = json!({"code": error.code, "message": error.message});
            if let Some(data) = error.data {
                body["data"] = data;
            }
            json!({"jsonrpc": "2.0", "id": id, "error": body})
        }
    }
}

fn supported_versions() -> Vec<&'static str> {
    MODERN_VERSIONS
        .iter()
        .chain(LEGACY_VERSIONS)
        .copied()
        .collect()
}

fn server_info() -> Value {
    json!({"name": "justless", "title": "Justless", "version": env!("CARGO_PKG_VERSION")})
}

fn capabilities() -> Value {
    json!({"tools": {"listChanged": false}})
}

impl Server {
    /// Returns the response line for a request, or `None` for notifications
    /// and for responses the client sends back.
    fn handle(&mut self, line: &[u8]) -> Option<Value> {
        let message = match serde_json::from_slice::<Value>(line) {
            Ok(message) => message,
            Err(error) => {
                return Some(reply(
                    Value::Null,
                    Err(RpcError::new(PARSE_ERROR, format!("parse error: {error}"))),
                ));
            }
        };
        // Revision 2025-03-26 requires servers to accept JSON-RPC batches. The
        // other revisions send one message per line.
        match message {
            Value::Array(batch) if self.version == Some(BATCH_VERSION) => {
                if batch.is_empty() {
                    return Some(reply(
                        Value::Null,
                        Err(RpcError::new(INVALID_REQUEST, "empty batch")),
                    ));
                }
                let replies = batch
                    .into_iter()
                    .filter_map(|message| self.message(message))
                    .collect::<Vec<_>>();
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            message => self.message(message),
        }
    }

    fn message(&mut self, message: Value) -> Option<Value> {
        let Value::Object(message) = message else {
            return Some(reply(
                Value::Null,
                Err(RpcError::new(
                    INVALID_REQUEST,
                    "expected one JSON-RPC message object per line",
                )),
            ));
        };
        let id = message.get("id");
        let valid_id = match id {
            Some(Value::String(_)) => true,
            Some(Value::Number(number)) => number.is_i64() || number.is_u64(),
            _ => false,
        };
        let reply_id = if valid_id {
            id.cloned().unwrap()
        } else {
            Value::Null
        };
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(reply(
                reply_id,
                Err(RpcError::new(INVALID_REQUEST, "jsonrpc must be \"2.0\"")),
            ));
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            if id.is_some() && (message.contains_key("result") || message.contains_key("error")) {
                return None;
            }
            return Some(reply(
                reply_id,
                Err(RpcError::new(INVALID_REQUEST, "expected a method")),
            ));
        };
        // Notifications (initialized, cancelled, ...) need no work: every
        // request completes before the next line is read.
        id?;
        if !valid_id {
            return Some(reply(
                Value::Null,
                Err(RpcError::new(
                    INVALID_REQUEST,
                    "id must be a string or an integer",
                )),
            ));
        }
        let empty = Map::new();
        let outcome = match message.get("params") {
            None | Some(Value::Null) => self.request(method, &empty),
            Some(Value::Object(params)) => self.request(method, params),
            Some(_) => Err(RpcError::params("params must be an object")),
        };
        Some(reply(reply_id, outcome))
    }

    fn request(&mut self, method: &str, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let meta = match params.get("_meta") {
            None | Some(Value::Null) => None,
            Some(meta @ Value::Object(_)) => Some(meta),
            Some(_) => return Err(RpcError::params("_meta must be an object")),
        };
        let modern = match meta.and_then(|meta| meta.get(VERSION_KEY)) {
            Some(version) => {
                check_request_meta(meta.unwrap(), version)?;
                true
            }
            None => false,
        };
        if !modern {
            match method {
                "initialize" => return self.initialize(params),
                "ping" => return Ok(json!({})),
                _ if !self.initialized => {
                    return Err(RpcError::params(format!(
                        "missing _meta[\"{VERSION_KEY}\"]: declare a protocol version on each \
                         request or send initialize first (supported: {})",
                        supported_versions().join(", ")
                    )));
                }
                _ => {}
            }
        }
        let mut result = match method {
            "ping" => json!({}),
            "server/discover" if modern => json!({
                "supportedVersions": supported_versions(),
                "capabilities": capabilities(),
                "instructions": INSTRUCTIONS,
                "ttlMs": LIST_TTL_MS,
                "cacheScope": "public",
            }),
            "tools/list" => {
                let tools = TOOLS.iter().map(Tool::definition).collect::<Vec<_>>();
                if modern {
                    json!({"tools": tools, "ttlMs": LIST_TTL_MS, "cacheScope": "public"})
                } else {
                    json!({"tools": tools})
                }
            }
            "tools/call" => self.call(params)?,
            _ => {
                return Err(RpcError::new(
                    METHOD_NOT_FOUND,
                    format!("method not found: {method}"),
                ));
            }
        };
        if modern {
            result["resultType"] = json!("complete");
            result["_meta"] = json!({ SERVER_INFO_KEY: server_info() });
        }
        Ok(result)
    }

    fn initialize(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .filter(|version| !version.is_empty())
            .ok_or_else(|| RpcError::params("initialize requires a non-empty protocolVersion"))?;
        let version = LEGACY_VERSIONS
            .iter()
            .find(|version| **version == requested)
            .unwrap_or(&LEGACY_VERSIONS[0]);
        self.initialized = true;
        self.version = Some(version);
        Ok(json!({
            "protocolVersion": version,
            "capabilities": capabilities(),
            "serverInfo": server_info(),
            "instructions": INSTRUCTIONS,
        }))
    }

    fn call(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| RpcError::params("tools/call requires a non-empty tool name"))?;
        let tool = TOOLS
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| RpcError::params(format!("Unknown tool: {name}")))?;
        let empty = Map::new();
        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(arguments)) => arguments,
            Some(_) => return Err(RpcError::params("arguments must be an object")),
        };
        if let Some(message) = exclusive(tool.name, arguments) {
            return Err(RpcError::params(message));
        }
        Ok(match tool.argv(arguments) {
            Ok(mut argv) => {
                if uses_session(tool.name, arguments) {
                    argv.insert(1, format!("--session={}", self.session));
                }
                let paged = match tool.name {
                    "log" => Some(Paged::Log(arguments)),
                    "recall" => Some(Paged::Recall(arguments)),
                    _ => None,
                };
                self.execute(&argv, paged)
            }
            // Invalid arguments are tool execution errors, so the model can
            // correct them and retry.
            Err(message) => tool_result(vec![message], true),
        })
    }

    /// Runs one command. `log` and `recall` pass their arguments so long
    /// outputs are paged on line boundaries.
    fn execute(&self, argv: &[String], paged: Option<Paged<'_>>) -> Value {
        // The agent's shell may start anywhere, so a command a result prints for it,
        // such as lookup's `Next:` line, names this root.
        let mut command = Process::new(&self.exe);
        if matches!(paged, Some(Paged::Log(_))) {
            command.env(PAGED_REPLAY, "1");
        }
        let output = command
            .arg("--root")
            .arg(&self.root)
            .args(argv)
            .current_dir(&self.root)
            .env(justless_core::workspace::ORIGIN_UNKNOWN, "1")
            .stdin(Stdio::null())
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                return tool_result(vec![format!("could not run justless: {error}")], true);
            }
        };
        let failed = !output.status.success();
        let mut texts = Vec::new();
        match paged.filter(|_| !failed) {
            Some(Paged::Log(arguments)) => {
                texts = log_pages(&output, arguments, &self.root);
            }
            Some(Paged::Recall(arguments)) => {
                texts = recall_pages(&output, arguments, &self.root);
            }
            None => {
                for stream in [&output.stdout, &output.stderr] {
                    if !stream.is_empty() {
                        texts.push(String::from_utf8_lossy(stream).into_owned());
                    }
                }
            }
        }
        if texts.is_empty() {
            texts.push(if failed {
                format!("justless exited with {}", output.status)
            } else {
                "(no output)".into()
            });
        }
        if let Some(Paged::Log(arguments)) = paged.filter(|_| !failed) {
            self.measure_page(arguments, texts.iter().map(String::len).sum());
        }
        tool_result(texts, failed)
    }

    /// Records the page and its delivered byte count together after pagination,
    /// against the run in whichever registered project holds it, as `log` found it.
    fn measure_page(&self, arguments: &Map<String, Value>, bytes: usize) {
        let Some(Ok(run)) = arguments
            .get("run_id")
            .map(|value| validate(&RUN_ID, value))
        else {
            return;
        };
        let Ok((_, directory, _)) = justless_state::capture::locate_run(&self.workspace, &run)
        else {
            return;
        };
        let whole = arguments.get("from").and_then(Value::as_u64).unwrap_or(1) == 1
            && arguments.get("to").is_none_or(Value::is_null);
        let retrieval = if whole {
            justless_state::history::Retrieval::Full
        } else {
            justless_state::history::Retrieval::Range
        };
        justless_state::history::recall(&directory, retrieval, Some(bytes as u64));
    }
}

/// Bytes of replayed output in one `log` result. Clients limit tool results
/// (Claude Code to 25,000 tokens by default), so longer output is paged by line.
const LOG_PAGE: usize = 32 * 1024;

/// A successful `log` replay as one text per stream. A replay that exceeds
/// `LOG_PAGE` ends on a line boundary with the arguments for the next page.
/// `root` is the server's: the shell the agent runs a printed command in may start
/// anywhere, so that command always names it.
fn log_pages(
    output: &std::process::Output,
    arguments: &Map<String, Value>,
    root: &std::path::Path,
) -> Vec<String> {
    let run = arguments["run_id"].as_str().unwrap_or_default();
    let root = justless_core::workspace::shell_quote(root);
    let from = arguments
        .get("from")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let to = arguments.get("to").and_then(Value::as_u64);
    let to_hint = to.map(|to| format!(", to={to}")).unwrap_or_default();
    let mut left = LOG_PAGE;
    let mut texts = Vec::new();
    // The child replays stdout to stdout and stderr to stderr.
    for (stream, bytes) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        if bytes.is_empty() {
            continue;
        }
        if bytes.len() <= left {
            left -= bytes.len();
            texts.push(String::from_utf8_lossy(bytes).into_owned());
            continue;
        }
        let shown = match bytes[..left].iter().rposition(|&b| b == b'\n') {
            Some(newline) => newline + 1,
            // Cut inside a line only when that line alone exceeds a page.
            None if left == LOG_PAGE => floor_utf8_boundary(bytes, left),
            None => 0,
        };
        let lines = bytes[..shown].iter().filter(|&&b| b == b'\n').count() as u64;
        let mut text = String::from_utf8_lossy(&bytes[..shown]).into_owned();
        let hint = if shown == 0 {
            format!(
                "[justless: {stream} not shown, the page is full. Call log with stream=\"{stream}\", from={from}{to_hint}.]"
            )
        } else if lines == 0 {
            // One line is longer than a page.
            format!(
                "\n[justless: {stream} line {from} is longer than {LOG_PAGE} bytes and was cut. \
                 Run `justless --root {root} log {run} --stream {stream} --from {from} --to {from}` in a shell \
                 for the whole line, or call log with stream=\"{stream}\", from={}{to_hint} to continue.]",
                from + 1
            )
        } else {
            let last = from + lines - 1;
            format!(
                "[justless: {stream} page ends at line {last} after {LOG_PAGE} bytes. \
                 Call log with stream=\"{stream}\", from={}{to_hint} for more.]",
                last + 1
            )
        };
        text.push_str(&hint);
        texts.push(text);
        // A later stream starts its own page.
        left = 0;
    }
    texts
}

/// Whether this MCP tool call supports per-process `--session` dedup via `seen::Memory`.
fn uses_session(tool: &str, arguments: &Map<String, Value>) -> bool {
    match tool {
        "pack" | "read" | "expand" => true,
        "context" => {
            arguments.get("at").is_some_and(|v| !v.is_null())
                || arguments.get("symbol").is_some_and(|v| !v.is_null())
        }
        _ => false,
    }
}

/// Largest byte index <= `limit` that does not split a UTF-8 code point.
fn floor_utf8_boundary(bytes: &[u8], limit: usize) -> usize {
    let mut end = limit.min(bytes.len());
    if end == bytes.len() {
        return end;
    }
    let mut stepped = 0;
    while end > 0 && stepped < 3 && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
        stepped += 1;
    }
    if end == 0 || (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        limit.min(bytes.len())
    } else {
        end
    }
}

/// A successful `recall` result, paged to `LOG_PAGE` on line boundaries so
/// large archived observations cannot flood context in one tool response.
fn recall_pages(
    output: &std::process::Output,
    arguments: &Map<String, Value>,
    root: &std::path::Path,
) -> Vec<String> {
    let mut texts = Vec::new();
    let bytes = &output.stdout;
    if !bytes.is_empty() {
        if bytes.len() <= LOG_PAGE {
            texts.push(String::from_utf8_lossy(bytes).into_owned());
        } else {
            let cut = match bytes[..LOG_PAGE].iter().rposition(|&b| b == b'\n') {
                Some(newline) => newline + 1,
                None => floor_utf8_boundary(bytes, LOG_PAGE),
            };
            let shown = &bytes[..cut];
            let lines = shown.iter().filter(|&&b| b == b'\n').count() as u64;
            let mut text = String::from_utf8_lossy(shown).into_owned();
            let list = arguments.get("list") == Some(&Value::Bool(true));
            let grep = arguments.get("grep").and_then(Value::as_str);
            let id = arguments
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let from = arguments
                .get("from")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1);
            let to = arguments.get("to").and_then(Value::as_u64);
            let to_hint = to.map(|to| format!(", to={to}")).unwrap_or_default();
            let hint = if list {
                let prefix = if text.ends_with('\n') { "" } else { "\n" };
                format!(
                    "{prefix}[justless: recall list truncated after {LOG_PAGE} bytes. Call recall with list=true and a smaller limit.]"
                )
            } else if let Some(needle) = grep {
                let prefix = if text.ends_with('\n') { "" } else { "\n" };
                let next_from = text
                    .lines()
                    .rev()
                    .find_map(|line| line.split_once(": ")?.0.parse::<u64>().ok())
                    .map(|n| n + 1);
                match next_from {
                    Some(next) => format!(
                        "{prefix}[justless: recall grep truncated after {LOG_PAGE} bytes. Call recall with id=\"{id}\", grep={needle:?}, from={next}{to_hint} for more.]"
                    ),
                    None => format!(
                        "{prefix}[justless: recall grep truncated after {LOG_PAGE} bytes. Call recall with id=\"{id}\", grep={needle:?} and a smaller limit.]"
                    ),
                }
            } else if lines == 0 {
                let root = justless_core::workspace::shell_quote(root);
                format!(
                    "\n[justless: recall line {from} is longer than {LOG_PAGE} bytes and was cut. \
                     Run `justless --root {root} recall {id} --from {from} --to {from}` in a shell \
                     for the whole line, or call recall with id=\"{id}\", from={}{to_hint} to continue.]",
                    from + 1
                )
            } else {
                let last = from + lines - 1;
                format!(
                    "[justless: recall page ends at line {last} after {LOG_PAGE} bytes. \
                     Call recall with id=\"{id}\", from={}{to_hint} for more, or grep=\"TEXT\" to filter.]",
                    last + 1
                )
            };
            text.push_str(&hint);
            texts.push(text);
        }
    }
    if !output.stderr.is_empty() {
        texts.push(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    texts
}

fn check_request_meta(meta: &Value, version: &Value) -> Result<(), RpcError> {
    let requested = version
        .as_str()
        .ok_or_else(|| RpcError::params(format!("_meta[\"{VERSION_KEY}\"] must be a string")))?;
    if !supported_versions().contains(&requested) {
        return Err(RpcError {
            code: UNSUPPORTED_VERSION,
            message: "Unsupported protocol version".into(),
            data: Some(json!({"supported": supported_versions(), "requested": requested})),
        });
    }
    if !meta.get(CAPABILITIES_KEY).is_some_and(Value::is_object) {
        return Err(RpcError::params(format!(
            "missing _meta[\"{CAPABILITIES_KEY}\"]"
        )));
    }
    Ok(())
}

fn tool_result(texts: Vec<String>, is_error: bool) -> Value {
    let content = texts
        .into_iter()
        .map(|text| json!({"type": "text", "text": text}))
        .collect::<Vec<_>>();
    json!({"content": content, "isError": is_error})
}

// ---------------------------------------------------------------------------
// Tools

#[derive(Clone, Copy)]
enum Kind {
    Text,
    /// A workspace-relative file path.
    File,
    /// One or more workspace-relative file paths passed as positionals.
    Files,
    /// One or more `FILE:SELECTOR` batch expand targets passed as positionals.
    ExpandTargets,
    /// `PATH:LINE` or `PATH:START-END`.
    Location,
    /// `|` or `,`-separated outline entry kind filter (e.g. `operation|schema`).
    EntryKinds,
    /// `|`-separated outline entry name/signature filter (e.g. `orders|invoice`).
    EntryFilter,
    RunId,
    RecallId,
    GitRef,
    Count(u64, u64),
    Flag,
    Choice(&'static [&'static str]),
    /// One or more workspace-relative files or directories, each passed as
    /// its own option.
    Paths,
    /// One or more strings, each passed as its own option.
    Texts,
    /// One or more command words passed as positionals (e.g. `filters show -- CMD...`).
    Command,
}

#[derive(Clone, Copy)]
struct Param {
    name: &'static str,
    /// Long CLI option; `None` passes the value as a positional argument.
    flag: Option<&'static str>,
    kind: Kind,
    required: bool,
    /// Short help text; omitted from the JSON schema when empty and the
    /// parameter name/type/enum is self-explanatory.
    help: &'static str,
}

/// Validates how a tool's arguments combine.
type Check = fn(&Map<String, Value>) -> Result<(), String>;

/// Arguments a tool never takes together, as (tool, argument, argument). A call
/// that sets both is malformed, an invalid-params error rather than a tool error.
const EXCLUSIVE: &[(&str, &str, &str)] = &[
    ("map", "cycles", "explain"),
    ("map", "unused", "explain"),
    ("map", "unused", "cycles"),
    ("filters", "command", "check"),
];

/// The pair of [`EXCLUSIVE`] arguments a call sets, if it sets one. `false` and
/// `null` leave an argument unset.
fn exclusive(tool: &str, arguments: &Map<String, Value>) -> Option<String> {
    let set = |name: &str| {
        arguments
            .get(name)
            .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
    };
    EXCLUSIVE
        .iter()
        .find(|&&(name, one, other)| name == tool && set(one) && set(other))
        .map(|(_, one, other)| format!("{tool}: `{one}` cannot be combined with `{other}`"))
}

struct Tool {
    name: &'static str,
    command: &'static str,
    description: &'static str,
    params: &'static [Param],
    check: Option<Check>,
}

const MAX_TEXT: usize = 4096;
const MAX_LINE: u64 = 100_000_000;
const MAX_LIST_ITEMS: usize = 256;
pub use justless_core::text::MCP_MAX_LIMIT as MAX_LIMIT;
const STREAMS: &[&str] = &["both", "stdout", "stderr"];

const fn positional(name: &'static str, kind: Kind, help: &'static str) -> Param {
    Param {
        name,
        flag: None,
        kind,
        required: true,
        help,
    }
}

const fn option(name: &'static str, flag: &'static str, kind: Kind, help: &'static str) -> Param {
    Param {
        name,
        flag: Some(flag),
        kind,
        required: false,
        help,
    }
}

const BUDGET: Param = option("budget", "budget", Kind::Count(128, 1_000_000), "");
const FILE: Param = positional("file", Kind::File, "");
const RUN_ID: Param = positional("run_id", Kind::RunId, "");
const STREAM: Param = option("stream", "stream", Kind::Choice(STREAMS), "");
const BASE: Param = option("base", "base", Kind::GitRef, "");
const JSON: Param = option("json", "json", Kind::Flag, "");

const TOOLS: &[Tool] = &[
    Tool {
        name: "query",
        command: "query",
        description: "Trace symbol before grepping: def, refs, callers.",
        params: &[
            positional("symbol", Kind::Text, ""),
            option(
                "view",
                "view",
                Kind::Choice(&[
                    "definition",
                    "references",
                    "callers",
                    "tests",
                    "dependencies",
                    "all",
                ]),
                "",
            ),
            option("exclude", "exclude", Kind::Texts, ""),
            BUDGET,
        ],
        check: None,
    },
    Tool {
        name: "path",
        command: "path",
        description: "Shortest call, HTTP or SQL path between symbols.",
        params: &[
            positional("from", Kind::Text, ""),
            positional("to", Kind::Text, ""),
            BUDGET,
        ],
        check: None,
    },
    Tool {
        name: "find",
        command: "find",
        description: "Exact literal text search in repo files.",
        params: &[
            positional("text", Kind::Text, ""),
            option("ignore_case", "ignore-case", Kind::Flag, ""),
            option("path", "path", Kind::Paths, ""),
            option("glob", "glob", Kind::Texts, ""),
            option("limit", "limit", Kind::Count(1, MAX_LIMIT as u64), ""),
            option("after", "after", Kind::Text, ""),
            BUDGET,
            JSON,
        ],
        check: None,
    },
    Tool {
        name: "lookup",
        command: "lookup",
        description: "Answer how/where: rank code, docs, logs.",
        params: &[
            positional("question", Kind::Text, ""),
            option("limit", "limit", Kind::Count(1, 50), ""),
            option("logs", "logs", Kind::Flag, ""),
            option("graph", "graph", Kind::Flag, ""),
            BUDGET,
            JSON,
        ],
        check: None,
    },
    Tool {
        name: "context",
        command: "context",
        description: "Targeted source: at, symbol, diff, run_id.",
        params: &[
            option("at", "at", Kind::Location, "PATH:LINE[-END]"),
            option("symbol", "symbol", Kind::Text, ""),
            option("changes", "changes", Kind::Flag, ""),
            option("run_id", "run", Kind::RunId, ""),
            option("staged", "staged", Kind::Flag, ""),
            BASE,
            option("fresh", "fresh", Kind::Flag, ""),
            BUDGET,
        ],
        check: Some(context_input),
    },
    Tool {
        name: "code",
        command: "code",
        description: "Exact numbered lines from a known range.",
        params: &[
            FILE,
            option("from", "from", Kind::Count(1, MAX_LINE), ""),
            Param {
                required: true,
                ..option("to", "to", Kind::Count(1, MAX_LINE), "")
            },
            BUDGET,
        ],
        check: Some(range_input),
    },
    Tool {
        name: "read",
        command: "read",
        description: "Small file(s) verbatim, or outline + rev.",
        params: &[
            Param {
                required: false,
                ..FILE
            },
            Param {
                required: false,
                ..positional("files", Kind::Files, "")
            },
            option("outline", "outline", Kind::Flag, ""),
            option("match", "match", Kind::EntryFilter, ""),
            option("filter", "filter", Kind::EntryFilter, ""),
            option("kind", "kind", Kind::EntryKinds, ""),
            option("depth", "depth", Kind::Count(1, 32), ""),
            option("limit", "limit", Kind::Count(1, MAX_LIMIT as u64), ""),
            option("after", "after", Kind::Text, ""),
            option("fresh", "fresh", Kind::Flag, ""),
            BUDGET,
            JSON,
        ],
        check: Some(read_input),
    },
    Tool {
        name: "expand",
        command: "expand",
        description: "Exact source: symbol, REV#ROW or L10-20.",
        params: &[
            Param {
                required: false,
                ..FILE
            },
            Param {
                required: false,
                ..positional("selector", Kind::Text, "Symbol/REV#ROW/L10-20")
            },
            Param {
                required: false,
                ..positional("targets", Kind::ExpandTargets, "FILE:SEL")
            },
            option("revision", "revision", Kind::Text, ""),
            option("fresh", "fresh", Kind::Flag, ""),
            JSON,
        ],
        check: Some(expand_input),
    },
    Tool {
        name: "pack",
        command: "pack",
        description: "Task pack: symbols & source before raw reads.",
        params: &[
            positional("question", Kind::Text, ""),
            option("fresh", "fresh", Kind::Flag, ""),
            BUDGET,
        ],
        check: None,
    },
    Tool {
        name: "map",
        command: "map",
        description: "Start to orient: PageRank hubs & modules.",
        params: &[
            option("explain", "explain", Kind::Text, ""),
            option("cycles", "cycles", Kind::Flag, ""),
            option("unused", "unused", Kind::Flag, ""),
            BUDGET,
            JSON,
        ],
        check: None,
    },
    Tool {
        name: "affected",
        command: "affected",
        description: "Blast radius: dependents & tests to run.",
        params: &[
            Param {
                required: false,
                ..positional("target", Kind::Text, "")
            },
            option("changes", "changes", Kind::Flag, ""),
            option("staged", "staged", Kind::Flag, ""),
            BASE,
            option("depth", "depth", Kind::Count(1, 32), ""),
            BUDGET,
            JSON,
        ],
        check: Some(affected_input),
    },
    Tool {
        name: "review",
        command: "review",
        description: "Blast-radius PR review: risk & untested.",
        params: &[
            option("staged", "staged", Kind::Flag, ""),
            BASE,
            option("depth", "depth", Kind::Count(1, 5), ""),
            BUDGET,
            JSON,
        ],
        check: Some(review_input),
    },
    Tool {
        name: "filters",
        command: "filters",
        description: "Inspect active & built-in output filters.",
        params: &[
            Param {
                required: false,
                ..positional("command", Kind::Command, "")
            },
            Param {
                name: "check",
                flag: None,
                kind: Kind::Flag,
                required: false,
                help: "",
            },
            JSON,
        ],
        check: Some(filters_input),
    },
    Tool {
        name: "log",
        command: "log",
        description: "Captured run output (paged, secrets redacted).",
        params: &[
            RUN_ID,
            STREAM,
            option("from", "from", Kind::Count(1, MAX_LINE), ""),
            option("to", "to", Kind::Count(1, MAX_LINE), ""),
        ],
        check: Some(range_input),
    },
    Tool {
        name: "search",
        command: "search",
        description: "Search literal text in one captured log.",
        params: &[
            RUN_ID,
            positional("text", Kind::Text, ""),
            STREAM,
            option("limit", "limit", Kind::Count(1, MAX_LIMIT as u64), ""),
        ],
        check: None,
    },
    Tool {
        name: "history",
        command: "history",
        description: "List recent runs, or search across logs.",
        params: &[
            Param {
                required: false,
                ..positional("text", Kind::Text, "")
            },
            option("oldest", "oldest", Kind::Flag, ""),
            option("limit", "limit", Kind::Count(1, MAX_LIMIT as u64), ""),
            BUDGET,
        ],
        check: None,
    },
    Tool {
        name: "recall",
        command: "recall",
        description: "Recover archived tool result or list IDs.",
        params: &[
            Param {
                required: false,
                ..positional("id", Kind::RecallId, "")
            },
            option("from", "from", Kind::Count(1, MAX_LINE), ""),
            option("to", "to", Kind::Count(1, MAX_LINE), ""),
            option("grep", "grep", Kind::Text, ""),
            option("limit", "limit", Kind::Count(1, MAX_LIMIT as u64), ""),
            option("list", "list", Kind::Flag, ""),
        ],
        check: Some(recall_input),
    },
    Tool {
        name: "resume",
        command: "resume",
        description: "Recent runs, inspected source, stale files.",
        params: &[BUDGET],
        check: None,
    },
    Tool {
        name: "stats",
        command: "stats",
        description: "Measured bytes/tokens saved per command.",
        params: &[
            option("days", "days", Kind::Count(1, 3650), ""),
            option("sessions", "sessions", Kind::Flag, ""),
            JSON,
        ],
        check: None,
    },
];

fn context_input(arguments: &Map<String, Value>) -> Result<(), String> {
    let diff = base_input(arguments)?;
    let at = arguments.get("at").is_some_and(|value| !value.is_null());
    let symbol = arguments
        .get("symbol")
        .is_some_and(|value| !value.is_null());
    let run = arguments
        .get("run_id")
        .is_some_and(|value| !value.is_null());
    if usize::from(diff) + usize::from(at) + usize::from(symbol) + usize::from(run) != 1 {
        return Err(
            "pass exactly one of `at`, `symbol`, `run_id`, or diff (`changes: true`, `staged: true` or `base`)"
                .into(),
        );
    }
    Ok(())
}

fn read_input(arguments: &Map<String, Value>) -> Result<(), String> {
    let file = arguments.get("file").is_some_and(|value| !value.is_null());
    let files = arguments.get("files").is_some_and(|value| !value.is_null());
    if file == files {
        return Err(if file {
            "pass `file` or `files`, not both".into()
        } else {
            "missing required argument `file` or `files`".into()
        });
    }
    let has_match = arguments.get("match").is_some_and(|value| !value.is_null());
    let has_filter = arguments
        .get("filter")
        .is_some_and(|value| !value.is_null());
    if has_match && has_filter {
        return Err("pass `match` or `filter`, not both".into());
    }
    Ok(())
}

fn expand_input(arguments: &Map<String, Value>) -> Result<(), String> {
    let file = arguments.get("file").is_some_and(|value| !value.is_null());
    let selector = arguments
        .get("selector")
        .is_some_and(|value| !value.is_null());
    let targets = arguments
        .get("targets")
        .is_some_and(|value| !value.is_null());
    if targets && (file || selector) {
        return Err("pass `targets` or `file` + `selector`, not both".into());
    }
    if !targets && (!file || !selector) {
        return Err("pass `file` + `selector`, or `targets`".into());
    }
    if targets
        && arguments
            .get("revision")
            .is_some_and(|value| !value.is_null())
    {
        return Err(
            "`revision` applies to `file` + `selector`, not `targets`; embed REV#ROW in each target"
                .into(),
        );
    }
    Ok(())
}

fn range_input(arguments: &Map<String, Value>) -> Result<(), String> {
    if let (Some(from), Some(to)) = (
        arguments.get("from").and_then(Value::as_u64),
        arguments.get("to").and_then(Value::as_u64),
    ) && from > to
    {
        return Err("`from` must not be after `to`".into());
    }
    Ok(())
}

fn recall_input(arguments: &Map<String, Value>) -> Result<(), String> {
    let list = arguments.get("list") == Some(&Value::Bool(true));
    let id = arguments.get("id").is_some_and(|value| !value.is_null());
    if list == id {
        return Err("pass exactly one of `id` or `list: true`".into());
    }
    let from = arguments.get("from").and_then(Value::as_u64);
    let to = arguments.get("to").and_then(Value::as_u64);
    let grep = arguments.get("grep").is_some_and(|value| !value.is_null());
    if list && (from.is_some() || to.is_some() || grep) {
        return Err("`from`, `to` and `grep` apply to `id`, not `list: true`".into());
    }
    range_input(arguments)
}

/// Whether Git diff mode is selected (`changes: true`, `staged: true` or
/// `base`), after rejecting the conflicting combination of `staged` and `base`.
fn base_input(arguments: &Map<String, Value>) -> Result<bool, String> {
    let changes = arguments.get("changes") == Some(&Value::Bool(true));
    let staged = arguments.get("staged") == Some(&Value::Bool(true));
    let base = arguments.get("base").is_some_and(|value| !value.is_null());
    if staged && base {
        return Err("pass `staged` or `base`, not both".into());
    }
    Ok(changes || staged || base)
}

fn affected_input(arguments: &Map<String, Value>) -> Result<(), String> {
    let diff = base_input(arguments)?;
    let target = arguments
        .get("target")
        .is_some_and(|value| !value.is_null());
    if diff == target {
        return Err(
            "pass exactly one of `target` or diff (`changes: true`, `staged: true` or `base`)"
                .into(),
        );
    }
    Ok(())
}

fn review_input(arguments: &Map<String, Value>) -> Result<(), String> {
    let staged = arguments.get("staged") == Some(&Value::Bool(true));
    if staged && arguments.get("base").is_some_and(|value| !value.is_null()) {
        return Err("pass `staged` or `base`, not both".into());
    }
    Ok(())
}

fn filters_input(arguments: &Map<String, Value>) -> Result<(), String> {
    let check = arguments.get("check") == Some(&Value::Bool(true));
    if check
        && arguments
            .get("command")
            .is_some_and(|value| !value.is_null())
    {
        return Err("pass `command` or `check: true`, not both".into());
    }
    Ok(())
}

impl Tool {
    fn definition(&self) -> Value {
        let mut properties = Map::new();
        for param in self.params {
            // The tool list is sent with every model request, so schemas carry only
            // types, choices and short help where the name/type is not self-evident.
            // Arguments are validated in full on call.
            let mut schema = match param.kind {
                Kind::Text
                | Kind::File
                | Kind::Location
                | Kind::EntryKinds
                | Kind::EntryFilter
                | Kind::RunId
                | Kind::RecallId
                | Kind::GitRef => {
                    json!({"type": "string"})
                }
                Kind::Count(..) => json!({"type": "integer"}),
                Kind::Flag => json!({"type": "boolean"}),
                Kind::Choice(values) => json!({"type": "string", "enum": values}),
                Kind::Paths | Kind::Texts | Kind::Files | Kind::ExpandTargets | Kind::Command => {
                    json!({"type": "array", "items": {"type": "string"}})
                }
            };
            if !param.help.is_empty() {
                schema["description"] = json!(param.help);
            }
            properties.insert(param.name.into(), schema);
        }
        let required = self
            .params
            .iter()
            .filter(|param| param.required)
            .map(|param| param.name)
            .collect::<Vec<_>>();
        let mut schema = json!({"type": "object", "properties": properties});
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": schema,
            "annotations": {"readOnlyHint": true},
        })
    }

    /// Builds the CLI arguments after `--root`. Options use `--name=value`
    /// and positionals follow `--`, so no value can be read as an option.
    fn argv(&self, arguments: &Map<String, Value>) -> Result<Vec<String>, String> {
        for key in arguments.keys() {
            if !self.params.iter().any(|param| param.name == key) {
                let known = self
                    .params
                    .iter()
                    .map(|param| param.name)
                    .collect::<Vec<_>>();
                return Err(if known.is_empty() {
                    format!("unknown argument `{key}`: {} takes no arguments", self.name)
                } else {
                    format!(
                        "unknown argument `{key}` for {}; expected {}",
                        self.name,
                        known.join(", ")
                    )
                });
            }
        }
        let mut argv = vec![self.command.to_owned()];
        let mut positionals = Vec::new();
        for param in self.params {
            let Some(value) = arguments.get(param.name).filter(|value| !value.is_null()) else {
                if param.required {
                    return Err(format!("missing required argument `{}`", param.name));
                }
                continue;
            };
            if let Kind::Paths | Kind::Texts | Kind::Files | Kind::ExpandTargets | Kind::Command =
                param.kind
            {
                let items = match value {
                    Value::String(_) => std::slice::from_ref(value),
                    Value::Array(items) => items.as_slice(),
                    _ => {
                        return Err(format!(
                            "`{}` must be a string or a list of strings",
                            param.name
                        ));
                    }
                };
                if matches!(
                    param.kind,
                    Kind::Files | Kind::ExpandTargets | Kind::Command
                ) && items.is_empty()
                {
                    return Err(format!("`{}` must not be empty", param.name));
                }
                if items.len() > MAX_LIST_ITEMS {
                    return Err(format!(
                        "`{}` accepts at most {MAX_LIST_ITEMS} items",
                        param.name
                    ));
                }
                for item in items {
                    let text = validate(param, item)?;
                    match param.flag {
                        Some(flag) => argv.push(format!("--{flag}={text}")),
                        None => positionals.push(text),
                    }
                }
                continue;
            }
            if let Kind::Flag = param.kind {
                match value {
                    Value::Bool(true) => {
                        if let Some(flag) = param.flag {
                            argv.push(format!("--{flag}"));
                        }
                    }
                    Value::Bool(false) => {}
                    _ => return Err(format!("`{}` must be true or false", param.name)),
                }
                continue;
            }
            let text = validate(param, value)?;
            match param.flag {
                Some(flag) => argv.push(format!("--{flag}={text}")),
                None => positionals.push(text),
            }
        }
        if let Some(check) = self.check {
            check(arguments)?;
        }
        if self.name == "filters" {
            let sub = if !positionals.is_empty() {
                "show"
            } else if arguments.get("check") == Some(&Value::Bool(true)) {
                "check"
            } else {
                "list"
            };
            argv.insert(1, sub.to_owned());
        }
        if !positionals.is_empty() {
            argv.push("--".into());
            argv.extend(positionals);
        }
        Ok(argv)
    }
}

fn validate(param: &Param, value: &Value) -> Result<String, String> {
    let name = param.name;
    if let Kind::Count(minimum, maximum) = param.kind {
        return match value.as_u64() {
            Some(number) if (minimum..=maximum).contains(&number) => Ok(number.to_string()),
            _ => Err(format!(
                "`{name}` must be an integer from {minimum} to {maximum}"
            )),
        };
    }
    let Some(text) = value.as_str() else {
        return Err(format!("`{name}` must be a string"));
    };
    ensure_text(name, text)?;
    let normalized = match param.kind {
        Kind::File | Kind::Files => normalize_relative(text, false),
        Kind::ExpandTargets => {
            let bytes = text.as_bytes();
            let drive = bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'/' | b'\\');
            let touches_state = Path::new(text).components().any(|part| {
                matches!(
                    part,
                    Component::Normal(seg)
                        if seg.to_string_lossy().split('\\').any(|piece| {
                            let piece = piece.split_once(':').map_or(piece, |(p, _)| p);
                            piece.eq_ignore_ascii_case(".justless")
                        })
                )
            });
            (!drive && !touches_state)
                .then(|| text.split_once(':'))
                .flatten()
                .and_then(|(file, selector)| {
                    let file = normalize_relative(file, false)?;
                    (!selector.is_empty() && !selector.starts_with(':'))
                        .then(|| format!("{file}:{selector}"))
                })
        }
        Kind::Paths => normalize_relative(text, true),
        Kind::Location => text.rsplit_once(':').and_then(|(file, lines)| {
            let file = normalize_relative(file, false)?;
            let parse_line = |bound: &str| -> Option<u64> {
                if bound.is_empty() || !bound.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let line = bound.parse::<u64>().ok()?;
                (1..=MAX_LINE).contains(&line).then_some(line)
            };
            match lines.split_once('-') {
                Some((start, end)) => {
                    let start = parse_line(start)?;
                    let end = parse_line(end)?;
                    (start <= end).then(|| format!("{file}:{start}-{end}"))
                }
                None => {
                    let line = parse_line(lines)?;
                    Some(format!("{file}:{line}"))
                }
            }
        }),
        Kind::RunId => text
            .strip_prefix("run-")
            .is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
            .then(|| text.to_owned()),
        // A 64-character recall ID, or a tool_use ID the proxy archived.
        Kind::RecallId => (text.len() <= 200
            && !text.starts_with('-')
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'))
        .then(|| text.to_owned()),
        Kind::GitRef => (!text.starts_with('-')
            && !text.chars().any(|c| c.is_control() || c.is_whitespace()))
        .then(|| text.to_owned()),
        Kind::EntryKinds => {
            let trimmed = text.trim();
            let valid = !trimmed.is_empty()
                && !text.chars().any(char::is_control)
                && !trimmed.starts_with('-')
                && trimmed.split(['|', ',']).all(|part| {
                    let part = part.trim();
                    !part.is_empty()
                        && !part.starts_with('-')
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                });
            valid.then(|| trimmed.to_owned())
        }
        Kind::EntryFilter => {
            let trimmed = text.trim();
            let valid = !trimmed.is_empty()
                && !text.chars().any(char::is_control)
                && !trimmed.starts_with('-')
                && trimmed.split('|').all(|part| {
                    let part = part.trim();
                    !part.is_empty() && !part.starts_with('-')
                });
            valid.then(|| trimmed.to_owned())
        }
        Kind::Choice(values) => values.contains(&text).then(|| text.to_owned()),
        _ => Some(text.to_owned()),
    };
    if let Some(value) = normalized {
        return Ok(value);
    }
    Err(match param.kind {
        Kind::File => format!("`{name}` must be a workspace-relative path such as src/main.rs"),
        Kind::Files => {
            format!("`{name}` must be workspace-relative paths such as src/main.rs")
        }
        Kind::ExpandTargets => {
            format!(
                "`{name}` entries must look like src/a.rs:foo or src/b.rs:L10-30 with workspace-relative paths"
            )
        }
        Kind::Paths => format!(
            "`{name}` must be a workspace-relative path or a list of them, such as src or src/main.rs"
        ),
        Kind::Location => format!("`{name}` must look like src/lib.rs:40 or src/lib.rs:40-52"),
        Kind::RunId => format!("`{name}` must be a run ID such as run-1a2b3c"),
        Kind::RecallId => format!("`{name}` must be a recall ID or a tool_use ID"),
        Kind::GitRef => format!("`{name}` must be a Git ref such as main or HEAD~1"),
        Kind::EntryKinds => format!(
            "`{name}` must be one or more entry kinds separated by `|` or `,` (such as operation|schema)"
        ),
        Kind::EntryFilter => format!(
            "`{name}` must be one or more non-flag filter terms separated by `|` without control characters (such as orders|invoice)"
        ),
        Kind::Choice(values) => format!("`{name}` must be one of {}", values.join(", ")),
        _ => format!("invalid `{name}`"),
    })
}

fn ensure_text(name: &str, text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Err(format!("`{name}` must not be empty"));
    }
    if text.len() > MAX_TEXT {
        return Err(format!("`{name}` is longer than {MAX_TEXT} bytes"));
    }
    if text.contains('\0') {
        return Err(format!("`{name}` must not contain NUL"));
    }
    Ok(())
}

/// Normalizes a workspace-relative path by dropping redundant `.` segments
/// while rejecting absolute paths and `..`. When `allow_dot` is true, `.`
/// itself resolves to `"."` (for directory scopes such as `find --path`).
fn normalize_relative(text: &str, allow_dot: bool) -> Option<String> {
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes.get(2), None | Some(b'/' | b'\\'))
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in Path::new(text).components() {
        match part {
            Component::Normal(segment) => parts.push(segment.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    // Any `.justless/` segment (at the workspace root or in a nested project)
    // holds raw, unredacted run archives and internal state, which only `log`,
    // `search` and the other history tools may show (redacted). Also guard
    // Windows-style backslash segments (`..\` or `.justless\`) cross-platform.
    if parts.iter().any(|segment| {
        segment
            .split('\\')
            .any(|piece| piece == ".." || piece.eq_ignore_ascii_case(".justless"))
    }) {
        return None;
    }
    if parts.is_empty() {
        allow_dot.then(|| ".".to_owned())
    } else {
        Some(parts.join("/"))
    }
}

// ---------------------------------------------------------------------------
// Client setup

/// MCP clients with a verified config file (project-level, or user-level for
/// Antigravity CLI's `~/.gemini/config/mcp_config.json` and Windsurf's
/// `~/.codeium/windsurf/mcp_config.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Client {
    Claude,
    Cursor,
    Gemini,
    VsCode,
    Codex,
    Agy,
    Windsurf,
    Cline,
    Roo,
    Kiro,
    Kilo,
}

use justless_core::workspace::user_home as home_dir;

fn kiro_mcp_path(kiro_home: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    kiro_home
        .or_else(|| home.map(|home| home.join(".kiro")))
        .map(|dir| dir.join("settings").join("mcp.json"))
}

fn claude_mcp_path(claude_config_dir: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    claude_config_dir
        .or(home)
        .map(|dir| dir.join(".claude.json"))
}

impl Client {
    pub const NAMES: [&'static str; 11] = [
        "claude", "cursor", "gemini", "vscode", "codex", "agy", "windsurf", "cline", "roo", "kiro",
        "kilo",
    ];

    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "claude" => Self::Claude,
            "cursor" => Self::Cursor,
            "gemini" => Self::Gemini,
            "vscode" => Self::VsCode,
            "codex" => Self::Codex,
            "agy" => Self::Agy,
            "windsurf" => Self::Windsurf,
            "cline" => Self::Cline,
            "roo" => Self::Roo,
            "kiro" => Self::Kiro,
            "kilo" => Self::Kilo,
            _ => bail!("unknown MCP client: {name}"),
        })
    }

    pub fn for_agent(agent: crate::agents::Agent) -> Option<Self> {
        use crate::agents::Agent;
        match agent {
            Agent::Claude => Some(Self::Claude),
            Agent::Cursor => Some(Self::Cursor),
            Agent::Gemini => Some(Self::Gemini),
            Agent::Codex => Some(Self::Codex),
            Agent::Copilot => Some(Self::VsCode),
            Agent::Agy => Some(Self::Agy),
            Agent::Windsurf => Some(Self::Windsurf),
            Agent::Cline => Some(Self::Cline),
            Agent::Roo => Some(Self::Roo),
            Agent::Kiro => Some(Self::Kiro),
            Agent::Kilo => Some(Self::Kilo),
            Agent::OpenCode => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Cursor => "Cursor",
            Self::Gemini => "Gemini CLI",
            Self::VsCode => "VS Code",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity CLI",
            Self::Windsurf => "Windsurf",
            Self::Cline => "Cline",
            Self::Roo => "Roo Code",
            Self::Kiro => "Kiro",
            Self::Kilo => "Kilo Code",
        }
    }

    /// Whether this client's default MCP config is user-level rather than project-local.
    pub fn is_global(self) -> bool {
        matches!(self, Self::Agy | Self::Windsurf)
    }

    /// Project config file, relative to the workspace root (or the global file
    /// name for `Client::Agy` and `Client::Windsurf`; use [`Self::path`] for the
    /// resolved path).
    ///
    /// Sources, checked 2026-11-18:
    /// - Claude Code `.mcp.json` `mcpServers`, stdio when `type` is absent:
    ///   <https://code.claude.com/docs/en/mcp>
    /// - Cursor `.cursor/mcp.json` `mcpServers`, `type: "stdio"`,
    ///   `${workspaceFolder}`: <https://cursor.com/docs/context/mcp>
    /// - Gemini CLI `.gemini/settings.json` `mcpServers`:
    ///   <https://geminicli.com/docs/tools/mcp-server/>
    /// - VS Code `.vscode/mcp.json` `servers`, `type: "stdio"`,
    ///   `${workspaceFolder}`:
    ///   <https://code.visualstudio.com/docs/copilot/reference/mcp-configuration>
    /// - Codex `.codex/config.toml` `[mcp_servers.NAME]`, trusted projects only:
    ///   <https://learn.chatgpt.com/docs/extend/mcp?surface=cli>
    /// - Antigravity CLI `~/.gemini/config/mcp_config.json` `mcpServers` (global)
    /// - Windsurf `~/.codeium/windsurf/mcp_config.json` `mcpServers` (global)
    /// - Cline `.cline/mcp.json` `mcpServers` (portable project-local config,
    ///   avoiding OS-dependent VS Code `globalStorage` paths)
    /// - Roo Code `.roo/mcp.json` `mcpServers` (project-local)
    /// - Kiro `.kiro/settings/mcp.json` `mcpServers` (project-local; user-level
    ///   `$KIRO_HOME/settings/mcp.json` or `~/.kiro/settings/mcp.json` with `--global`)
    /// - Kilo Code `.kilocode/mcp.json` `mcpServers` (project-local)
    pub fn file(self) -> &'static str {
        match self {
            Self::Claude => ".mcp.json",
            Self::Cursor => ".cursor/mcp.json",
            Self::Gemini => ".gemini/settings.json",
            Self::VsCode => ".vscode/mcp.json",
            Self::Codex => ".codex/config.toml",
            Self::Agy => "~/.gemini/config/mcp_config.json",
            Self::Windsurf => "~/.codeium/windsurf/mcp_config.json",
            Self::Cline => ".cline/mcp.json",
            Self::Roo => ".roo/mcp.json",
            Self::Kiro => ".kiro/settings/mcp.json",
            Self::Kilo => ".kilocode/mcp.json",
        }
    }

    /// User-level MCP config path for clients that support `--global` (or are always global).
    pub fn user_path(self) -> Option<Result<PathBuf>> {
        match self {
            Self::Claude => {
                let claude_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from);
                Some(
                    claude_mcp_path(claude_config_dir, home_dir())
                        .context("no home directory to find Claude Code MCP config in"),
                )
            }
            Self::Cursor => Some(
                crate::global::config_dir(crate::agents::Agent::Cursor)
                    .context("no home directory to find Cursor MCP config in")
                    .map(|dir| dir.join("mcp.json")),
            ),
            Self::Codex => Some(
                crate::global::config_dir(crate::agents::Agent::Codex)
                    .context("no home directory to find Codex MCP config in")
                    .map(|dir| dir.join("config.toml")),
            ),
            Self::Gemini => Some(
                crate::global::config_dir(crate::agents::Agent::Gemini)
                    .context("no home directory to find Gemini CLI MCP config in")
                    .map(|dir| dir.join("settings.json")),
            ),
            Self::Agy => Some(
                crate::global::config_dir(crate::agents::Agent::Agy)
                    .context("no home directory to find Antigravity MCP config in")
                    .map(|dir| dir.join("mcp_config.json")),
            ),
            Self::Windsurf => Some(
                home_dir()
                    .context("no home directory to find Windsurf MCP config in")
                    .map(|home| {
                        home.join(".codeium")
                            .join("windsurf")
                            .join("mcp_config.json")
                    }),
            ),
            Self::Kiro => {
                let kiro_home = std::env::var_os("KIRO_HOME")
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from);
                Some(
                    kiro_mcp_path(kiro_home, home_dir())
                        .context("no home directory to find Kiro MCP config in"),
                )
            }
            _ => None,
        }
    }

    pub fn path(self, workspace: &Workspace) -> Result<PathBuf> {
        if self.is_global() {
            return self.user_path().expect("global MCP client has a user_path");
        }
        Ok(workspace.root.join(self.file()))
    }

    pub fn servers_key(self) -> &'static str {
        match self {
            Self::VsCode => "servers",
            Self::Codex => "mcp_servers",
            _ => "mcpServers",
        }
    }

    /// The `justless` server entry. Cursor and VS Code expand
    /// `${workspaceFolder}`. The other clients' docs do not state the
    /// server's working directory, so their entry relies on it being inside
    /// the project, where the root is discovered like any other command.
    pub fn server_entry(self) -> Value {
        match self {
            Self::Cursor | Self::VsCode => json!({
                "type": "stdio",
                "command": "justless",
                "args": ["mcp", "--root", "${workspaceFolder}"],
            }),
            Self::Claude
            | Self::Gemini
            | Self::Codex
            | Self::Agy
            | Self::Windsurf
            | Self::Cline
            | Self::Roo
            | Self::Kiro
            | Self::Kilo => {
                json!({"command": "justless", "args": ["mcp"]})
            }
        }
    }
}

/// A client's config file and its merged contents, or `None` when it
/// already lists a `justless` server.
pub struct ConfigFile {
    pub client: Client,
    pub path: PathBuf,
    pub contents: Option<String>,
}

/// Renders each client's config with the `justless` server added.
/// Every other key is preserved, and an existing `justless` entry is kept
/// as it is.
pub fn config_entries(
    workspace: &Workspace,
    clients: &BTreeSet<Client>,
) -> Result<Vec<ConfigFile>> {
    config_entries_with_scope(workspace, clients, false)
}

fn config_entries_with_scope(
    workspace: &Workspace,
    clients: &BTreeSet<Client>,
    global: bool,
) -> Result<Vec<ConfigFile>> {
    clients
        .iter()
        .map(|&client| {
            let is_user = global || client.is_global();
            let path = if global {
                client.user_path().with_context(|| {
                    format!(
                        "{} does not have a user-level MCP config supported by --global; omit --global to configure {}",
                        client.label(),
                        client.file()
                    )
                })??
            } else {
                client.path(workspace)?
            };
            let display = if is_user {
                path.display().to_string()
            } else {
                client.file().to_owned()
            };
            if is_user {
                if let Some(directory) = path.parent() {
                    match fs::symlink_metadata(directory) {
                        Ok(metadata) => ensure!(
                            metadata.is_dir(),
                            "{} must be a directory",
                            directory.display()
                        ),
                        Err(error) if error.kind() == ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("inspect {}", directory.display()));
                        }
                    }
                }
            } else if let Ok(relative) = path.strip_prefix(&workspace.root)
                && let Some(parent) = relative.parent()
            {
                let mut current = workspace.root.clone();
                for component in parent.components() {
                    current.push(component);
                    match fs::symlink_metadata(&current) {
                        Ok(metadata) => ensure!(
                            metadata.is_dir(),
                            "{} must be a directory",
                            current.display()
                        ),
                        Err(error) if error.kind() == ErrorKind::NotFound => break,
                        Err(error) => {
                            return Err(error)
                                .with_context(|| format!("inspect {}", current.display()));
                        }
                    }
                }
            }
            let original = read_regular(&path)?;
            let contents = if client == Client::Codex {
                merge_toml(&display, &original, &client.server_entry())?
            } else {
                merge_json(
                    &display,
                    &original,
                    client.servers_key(),
                    client.server_entry(),
                )?
            };
            Ok(ConfigFile {
                client,
                path,
                contents,
            })
        })
        .collect()
}

fn merge_json(relative: &str, original: &str, key: &str, entry: Value) -> Result<Option<String>> {
    let mut config: Value = if original.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(original).with_context(|| {
            format!("decode {relative}; if it has comments, add the justless entry by hand")
        })?
    };
    let servers = config
        .as_object_mut()
        .with_context(|| format!("{relative} must contain an object"))?
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("{key} in {relative} must contain an object"))?;
    if servers.contains_key("justless") {
        return Ok(None);
    }
    servers.insert("justless".into(), entry);
    Ok(Some(format!(
        "{}\n",
        serde_json::to_string_pretty(&config)?
    )))
}

fn merge_toml(relative: &str, original: &str, entry: &Value) -> Result<Option<String>> {
    let mut document = original
        .parse::<DocumentMut>()
        .with_context(|| format!("decode {relative}"))?;
    let servers = document
        .as_table_mut()
        .entry("mcp_servers")
        .or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        })
        .as_table_like_mut()
        .with_context(|| format!("mcp_servers in {relative} must be a table"))?;
    if servers.contains_key("justless") {
        return Ok(None);
    }
    let mut table = Table::new();
    table.insert(
        "command",
        toml_edit::value(entry["command"].as_str().unwrap()),
    );
    let args = entry["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Array>();
    table.insert("args", toml_edit::value(args));
    servers.insert("justless", Item::Table(table));
    Ok(Some(document.to_string()))
}

fn read_regular(path: &Path) -> Result<String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "{} must be a regular file",
                path.display()
            );
            justless_core::text::read_regular_to_string_nofollow(path)
                .with_context(|| format!("read {}", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

/// Build the CLI argv for MCP tool `name` with JSON `args`, or `None` if `name`
/// is not an exposed read-only MCP tool.
pub fn tool_argv(
    name: &str,
    args: &Map<String, Value>,
) -> Option<std::result::Result<Vec<String>, String>> {
    TOOLS
        .iter()
        .find(|tool| tool.name == name)
        .map(|t| t.argv(args))
}

#[cfg(test)]
fn install(workspace: &Workspace, clients: &BTreeSet<Client>) -> Result<()> {
    install_with_scope(workspace, clients, false)
}

pub fn clients_for_agents(agents: &[crate::agents::Agent]) -> BTreeSet<Client> {
    agents
        .iter()
        .filter_map(|&agent| Client::for_agent(agent))
        .collect()
}

pub fn install_for_agents(workspace: &Workspace, agents: &[crate::agents::Agent]) -> Result<()> {
    let clients = clients_for_agents(agents);
    for &agent in agents {
        if Client::for_agent(agent).is_none() {
            println!("OpenCode: no MCP config (uses its plugin instead)");
        }
    }
    if !clients.is_empty() {
        install_with_scope(workspace, &clients, false)?;
    }
    Ok(())
}

fn install_with_scope(
    workspace: &Workspace,
    clients: &BTreeSet<Client>,
    global: bool,
) -> Result<()> {
    // Validate every selected file before creating state or writing anything.
    config_entries_with_scope(workspace, clients, global)?;
    let project_local = !global && clients.iter().any(|client| !client.is_global());
    let _guard = if project_local {
        workspace.prepare_state()?;
        Some(lock_state(&workspace.state.join("setup.lock"))?)
    } else {
        None
    };
    let files = config_entries_with_scope(workspace, clients, global)?;
    // Absolute paths show which project or user config was changed.
    for file in files {
        let path = file.path.display();
        let is_user = global || file.client.is_global();
        match file.contents {
            Some(contents) => {
                let parent = file.path.parent().context("config directory")?;
                if is_user {
                    if fs::symlink_metadata(parent).is_err() {
                        fs::create_dir_all(parent)
                            .with_context(|| format!("create {}", parent.display()))?;
                    }
                } else {
                    crate::uninstall::remember(workspace, &file.path, &contents);
                    let mut missing = Vec::new();
                    for ancestor in parent.ancestors() {
                        if ancestor == workspace.root || ancestor.exists() {
                            break;
                        }
                        missing.push(ancestor);
                    }
                    for dir in missing.into_iter().rev() {
                        private_dir(dir)?;
                    }
                    if parent != workspace.root {
                        private_dir(parent)?;
                    }
                }
                write_text(&file.path, &contents)?;
                println!("{}: added justless to {path}", file.client.label());
            }
            None => println!("{}: {path} already lists justless", file.client.label()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitStatus;

    fn tool(name: &str) -> &'static Tool {
        TOOLS.iter().find(|tool| tool.name == name).unwrap()
    }

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn ok_output(stdout: Vec<u8>, stderr: Vec<u8>) -> std::process::Output {
        std::process::Output {
            status: ExitStatus::default(),
            stdout,
            stderr,
        }
    }

    #[test]
    fn tools_list_schema_is_valid_and_compact() {
        let defs: Vec<Value> = TOOLS.iter().map(Tool::definition).collect();
        assert_eq!(defs.len(), 19);
        let serialized = serde_json::to_string(&defs).unwrap();
        assert!(
            serialized.len() < 6_200,
            "slimmed tools/list should stay compact, got {} bytes",
            serialized.len()
        );
        for def in &defs {
            assert_eq!(def["inputSchema"]["type"], "object", "{def:#}");
            assert_eq!(def["annotations"]["readOnlyHint"], true, "{def:#}");
            let desc = def["description"].as_str().unwrap();
            assert!(
                (40..=200).contains(&desc.len()),
                "{}: {} bytes ({desc:?})",
                def["name"],
                desc.len()
            );
            let props = def["inputSchema"]["properties"].as_object().unwrap();
            assert!(!props.contains_key("unredacted"), "{def:#}");
        }
        let by_name = |name: &str| defs.iter().find(|d| d["name"] == name).unwrap();
        assert!(
            by_name("log")["description"]
                .as_str()
                .unwrap()
                .contains("secrets redacted")
        );

        let recall = &by_name("recall")["inputSchema"];
        assert!(recall.get("required").is_none());
        let rprops = recall["properties"].as_object().unwrap();
        assert_eq!(rprops["id"]["type"], "string");
        assert_eq!(rprops["from"]["type"], "integer");
        assert_eq!(rprops["to"]["type"], "integer");
        assert_eq!(rprops["grep"]["type"], "string");
        assert_eq!(rprops["limit"]["type"], "integer");
        assert_eq!(rprops["list"]["type"], "boolean");

        let read = &by_name("read")["inputSchema"];
        assert!(read.get("required").is_none());
        assert_eq!(read["properties"]["file"]["type"], "string");
        assert_eq!(read["properties"]["files"]["type"], "array");
        assert_eq!(read["properties"]["files"]["items"]["type"], "string");
        assert_eq!(read["properties"]["kind"]["type"], "string");

        let ctx = &by_name("context")["inputSchema"]["properties"];
        assert_eq!(ctx["symbol"]["type"], "string");
        assert_eq!(ctx["fresh"]["type"], "boolean");

        assert_eq!(
            by_name("pack")["inputSchema"]["properties"]["fresh"]["type"],
            "boolean"
        );
        assert_eq!(
            by_name("lookup")["inputSchema"]["properties"]["logs"]["type"],
            "boolean"
        );
        assert_eq!(
            by_name("lookup")["inputSchema"]["properties"]["graph"]["type"],
            "boolean"
        );
        assert_eq!(
            by_name("map")["inputSchema"]["properties"]["explain"]["type"],
            "string"
        );
        let review = &by_name("review")["inputSchema"];
        assert!(review.get("required").is_none());
        let rev_props = review["properties"].as_object().unwrap();
        assert_eq!(rev_props["base"]["type"], "string");
        assert_eq!(rev_props["depth"]["type"], "integer");
        assert_eq!(rev_props["budget"]["type"], "integer");
        assert_eq!(rev_props["json"]["type"], "boolean");

        for name in [
            "find", "lookup", "read", "expand", "map", "affected", "review", "filters", "stats",
        ] {
            assert_eq!(
                by_name(name)["inputSchema"]["properties"]["json"]["type"],
                "boolean",
                "{name} should expose boolean `json`"
            );
        }
        let filters = &by_name("filters")["inputSchema"];
        assert!(filters.get("required").is_none());
        let fprops = filters["properties"].as_object().unwrap();
        assert_eq!(fprops["command"]["type"], "array");
        assert_eq!(fprops["command"]["items"]["type"], "string");
        assert_eq!(fprops["check"]["type"], "boolean");
        assert_eq!(fprops["json"]["type"], "boolean");
    }

    #[test]
    fn argv_handles_parity_and_recall_options_and_validation() {
        // Multi-file read
        assert_eq!(
            tool("read")
                .argv(&map(
                    json!({"files": ["./src/a.rs", "src/b.rs"], "outline": true})
                ))
                .unwrap(),
            ["read", "--outline", "--", "src/a.rs", "src/b.rs"]
        );
        assert!(tool("read").argv(&map(json!({}))).is_err());
        assert!(
            tool("read")
                .argv(&map(json!({"file": "a.rs", "files": ["b.rs"]})))
                .is_err()
        );
        assert!(tool("read").argv(&map(json!({"files": []}))).is_err());
        assert!(
            tool("read")
                .argv(&map(json!({"files": ["../outside.rs"]})))
                .is_err()
        );
        assert!(tool("read").argv(&map(json!({"files": ["."]}))).is_err());

        // Context symbol + fresh
        assert_eq!(
            tool("context")
                .argv(&map(json!({"symbol": "foo::bar", "fresh": true})))
                .unwrap(),
            ["context", "--symbol=foo::bar", "--fresh"]
        );
        assert!(
            tool("context")
                .argv(&map(json!({"symbol": "foo", "at": "a.rs:1"})))
                .is_err()
        );

        // Pack fresh & Lookup logs
        assert_eq!(
            tool("pack")
                .argv(&map(json!({"question": "how", "fresh": true})))
                .unwrap(),
            ["pack", "--fresh", "--", "how"]
        );
        assert_eq!(
            tool("lookup")
                .argv(&map(json!({"question": "err", "logs": true})))
                .unwrap(),
            ["lookup", "--logs", "--", "err"]
        );
        assert_eq!(
            tool("lookup")
                .argv(&map(json!({"question": "orders", "graph": true})))
                .unwrap(),
            ["lookup", "--graph", "--", "orders"]
        );
        assert_eq!(
            tool("map")
                .argv(&map(json!({"explain": "would_route", "budget": 1200})))
                .unwrap(),
            ["map", "--explain=would_route", "--budget=1200"]
        );
        assert_eq!(
            tool("review")
                .argv(&map(json!({"base": "main", "depth": 3, "budget": 2048})))
                .unwrap(),
            ["review", "--base=main", "--depth=3", "--budget=2048"]
        );
        assert_eq!(tool("review").argv(&map(json!({}))).unwrap(), ["review"]);
        assert!(tool("review").argv(&map(json!({"depth": 0}))).is_err());
        assert!(tool("review").argv(&map(json!({"depth": 6}))).is_err());

        // Recall filters and list
        assert_eq!(
            tool("recall")
                .argv(&map(
                    json!({"id": "toolu_01", "from": 2, "to": 10, "grep": "err", "limit": 5})
                ))
                .unwrap(),
            [
                "recall",
                "--from=2",
                "--to=10",
                "--grep=err",
                "--limit=5",
                "--",
                "toolu_01"
            ]
        );
        assert_eq!(
            tool("recall")
                .argv(&map(json!({"list": true, "limit": 5})))
                .unwrap(),
            ["recall", "--limit=5", "--list"]
        );
        assert!(tool("recall").argv(&map(json!({}))).is_err());
        assert!(
            tool("recall")
                .argv(&map(json!({"id": "toolu_01", "list": true})))
                .is_err()
        );
        assert!(
            tool("recall")
                .argv(&map(json!({"list": true, "from": 1})))
                .is_err()
        );
        assert!(
            tool("recall")
                .argv(&map(json!({"list": true, "grep": "x"})))
                .is_err()
        );
        assert!(
            tool("recall")
                .argv(&map(json!({"id": "toolu_01", "from": 10, "to": 2})))
                .is_err()
        );
    }

    #[test]
    fn session_selection_and_key_uniqueness() {
        assert!(uses_session("pack", &map(json!({"question": "x"}))));
        assert!(uses_session(
            "pack",
            &map(json!({"question": "x", "fresh": true}))
        ));
        assert!(uses_session("context", &map(json!({"symbol": "foo"}))));
        assert!(uses_session("context", &map(json!({"at": "a.rs:1"}))));
        assert!(!uses_session("context", &map(json!({"changes": true}))));
        assert!(!uses_session("context", &map(json!({"run_id": "run-1"}))));
        assert!(uses_session("read", &map(json!({"file": "a.rs"}))));
        assert!(uses_session(
            "expand",
            &map(json!({"file": "a.rs", "selector": "L1-10"}))
        ));
        assert!(!uses_session("query", &map(json!({"symbol": "foo"}))));

        let a = new_session();
        let b = new_session();
        assert!(a.starts_with("mcp-") && a.len() == 28);
        assert_ne!(a, b);
    }

    #[test]
    fn recall_pages_bounds_multiline_single_line_grep_and_list() {
        let root = Path::new("/repo");

        // Short output passes through verbatim.
        let short = recall_pages(
            &ok_output(b"hello\nworld\n".to_vec(), Vec::new()),
            &map(json!({"id": "toolu_1"})),
            root,
        );
        assert_eq!(short, ["hello\nworld\n"]);

        // Large multiline output pages cleanly on a line boundary with `from=` + `to=`.
        let mut rows = String::new();
        for i in 1..=5000 {
            rows.push_str(&format!("row {i:05}\n"));
        }
        let paged = recall_pages(
            &ok_output(rows.into_bytes(), Vec::new()),
            &map(json!({"id": "toolu_big", "from": 10, "to": 4000})),
            root,
        );
        assert_eq!(paged.len(), 1);
        assert!(paged[0].starts_with("row 00001\n"));
        assert!(
            paged[0].contains("recall page ends at line 3285 after 32768 bytes"),
            "{}",
            &paged[0][paged[0].len() - 200..]
        );
        assert!(
            paged[0].contains("id=\"toolu_big\", from=3286, to=4000 for more"),
            "{}",
            &paged[0][paged[0].len() - 200..]
        );

        // Single line exceeding LOG_PAGE with multi-byte UTF-8 cuts cleanly at a char boundary.
        let mut long_line = "a".repeat(LOG_PAGE - 2);
        long_line.push('🦀');
        long_line.push_str(&"b".repeat(1000));
        let cut = recall_pages(
            &ok_output(long_line.into_bytes(), Vec::new()),
            &map(json!({"id": "toolu_long"})),
            root,
        );
        assert_eq!(cut.len(), 1);
        assert!(!cut[0].contains('\u{FFFD}'));
        assert!(cut[0].contains("recall line 1 is longer than 32768 bytes and was cut"));
        assert!(cut[0].contains("justless --root /repo recall toolu_long --from 1 --to 1"));
        assert!(cut[0].contains("id=\"toolu_long\", from=2 to continue"));

        // Large grep output truncates cleanly and hints the next line number.
        let mut grep_out = String::new();
        for i in 1..=3000 {
            grep_out.push_str(&format!("{}: match text here\n", i * 2));
        }
        let grepped = recall_pages(
            &ok_output(grep_out.into_bytes(), Vec::new()),
            &map(json!({"id": "toolu_g", "grep": "match"})),
            root,
        );
        assert_eq!(grepped.len(), 1);
        assert!(
            grepped[0].contains("recall grep truncated after 32768 bytes"),
            "{}",
            &grepped[0][grepped[0].len() - 200..]
        );
        assert!(grepped[0].contains("from="));

        // Large list output truncates cleanly.
        let list_out = "toolu_x  Bash  echo hi  1.0 KB  1m ago\n".repeat(1000);
        let listed = recall_pages(
            &ok_output(list_out.into_bytes(), Vec::new()),
            &map(json!({"list": true})),
            root,
        );
        assert_eq!(listed.len(), 1);
        assert!(listed[0].contains("recall list truncated after 32768 bytes"));
    }

    #[test]
    fn windsurf_cline_and_roo_mcp_clients_merge_and_preserve_existing_keys() {
        assert_eq!(Client::parse("windsurf").unwrap(), Client::Windsurf);
        assert_eq!(Client::parse("cline").unwrap(), Client::Cline);
        assert_eq!(Client::parse("roo").unwrap(), Client::Roo);

        assert!(Client::Windsurf.is_global());
        assert_eq!(
            Client::Windsurf.file(),
            "~/.codeium/windsurf/mcp_config.json"
        );
        assert_eq!(Client::Windsurf.servers_key(), "mcpServers");
        assert_eq!(
            Client::Windsurf.server_entry(),
            json!({"command": "justless", "args": ["mcp"]})
        );

        assert!(!Client::Cline.is_global());
        assert_eq!(Client::Cline.file(), ".cline/mcp.json");
        assert_eq!(Client::Cline.servers_key(), "mcpServers");

        assert!(!Client::Roo.is_global());
        assert_eq!(Client::Roo.file(), ".roo/mcp.json");
        assert_eq!(Client::Roo.servers_key(), "mcpServers");

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        fs::create_dir_all(root.join(".roo")).unwrap();
        fs::write(
            root.join(".roo/mcp.json"),
            r#"{"otherKey":true,"mcpServers":{"docs":{"command":"docs-mcp"}}}"#,
        )
        .unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let clients = BTreeSet::from([Client::Cline, Client::Roo]);
        install(&ws, &clients).unwrap();

        let roo: Value =
            serde_json::from_str(&fs::read_to_string(root.join(".roo/mcp.json")).unwrap()).unwrap();
        assert_eq!(roo["otherKey"], true);
        assert_eq!(roo["mcpServers"]["docs"]["command"], "docs-mcp");
        assert_eq!(
            roo["mcpServers"]["justless"],
            json!({"command": "justless", "args": ["mcp"]})
        );

        let cline: Value =
            serde_json::from_str(&fs::read_to_string(root.join(".cline/mcp.json")).unwrap())
                .unwrap();
        assert_eq!(
            cline["mcpServers"]["justless"],
            json!({"command": "justless", "args": ["mcp"]})
        );

        // Second install is idempotent.
        let entries = config_entries(&ws, &clients).unwrap();
        assert!(entries.iter().all(|file| file.contents.is_none()));
    }

    #[test]
    fn kiro_and_kilo_mcp_clients_project_and_kiro_home_global() {
        assert_eq!(Client::parse("kiro").unwrap(), Client::Kiro);
        assert_eq!(Client::parse("kilo").unwrap(), Client::Kilo);
        assert!(!Client::Kiro.is_global());
        assert!(!Client::Kilo.is_global());
        assert_eq!(Client::Kiro.file(), ".kiro/settings/mcp.json");
        assert_eq!(Client::Kilo.file(), ".kilocode/mcp.json");
        assert_eq!(Client::Kiro.servers_key(), "mcpServers");
        assert_eq!(Client::Kilo.servers_key(), "mcpServers");
        assert_eq!(
            kiro_mcp_path(
                Some(PathBuf::from("/custom/kiro")),
                Some(PathBuf::from("/home/u"))
            ),
            Some(PathBuf::from("/custom/kiro/settings/mcp.json"))
        );
        assert_eq!(
            kiro_mcp_path(None, Some(PathBuf::from("/home/u"))),
            Some(PathBuf::from("/home/u/.kiro/settings/mcp.json"))
        );

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("package.json"), "{}\n").unwrap();
        fs::create_dir_all(root.join(".kiro/settings")).unwrap();
        fs::write(
            root.join(".kiro/settings/mcp.json"),
            r#"{"otherKey":1,"mcpServers":{"docs":{"command":"docs-mcp"}}}"#,
        )
        .unwrap();

        let ws = Workspace::discover_from(&root).unwrap();
        let clients = BTreeSet::from([Client::Kiro, Client::Kilo]);
        install(&ws, &clients).unwrap();

        let kiro: Value = serde_json::from_str(
            &fs::read_to_string(root.join(".kiro/settings/mcp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(kiro["otherKey"], 1);
        assert_eq!(kiro["mcpServers"]["docs"]["command"], "docs-mcp");
        assert_eq!(
            kiro["mcpServers"]["justless"],
            json!({"command": "justless", "args": ["mcp"]})
        );

        let kilo: Value =
            serde_json::from_str(&fs::read_to_string(root.join(".kilocode/mcp.json")).unwrap())
                .unwrap();
        assert_eq!(
            kilo["mcpServers"]["justless"],
            json!({"command": "justless", "args": ["mcp"]})
        );

        let entries = config_entries(&ws, &clients).unwrap();
        assert!(entries.iter().all(|file| file.contents.is_none()));
    }

    #[test]
    fn graph_tools_highlight_when_to_use_them_within_slim_schema() {
        let defs: Vec<Value> = TOOLS.iter().map(Tool::definition).collect();
        let bytes = serde_json::to_string(&defs).unwrap().len();
        assert!(
            bytes <= 6_600,
            "tools/list schema must stay <= 6.6 KB, got {bytes} bytes"
        );
        let desc = |name: &str| tool(name).description;
        assert!(desc("map").contains("orient") && desc("map").contains("PageRank"));
        assert!(desc("query").contains("before grepping"));
        assert!(desc("path").contains("HTTP or SQL"));
        assert!(desc("lookup").contains("how/where"));
        assert!(desc("context").contains("Targeted source"));
        assert!(desc("pack").contains("before raw reads"));
        assert!(desc("affected").contains("Blast radius"));
        assert!(desc("review").contains("Blast-radius") && desc("review").contains("untested"));
    }

    #[test]
    fn map_cycles_is_a_flag_that_excludes_explain() {
        let definition = tool("map").definition();
        let properties = definition["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(
            properties.keys().collect::<Vec<_>>(),
            ["explain", "cycles", "unused", "budget", "json"]
        );
        assert_eq!(properties["cycles"]["type"], "boolean");
        assert_eq!(properties["unused"]["type"], "boolean");
        assert_eq!(properties["json"]["type"], "boolean");
        let defs: Vec<Value> = TOOLS.iter().map(Tool::definition).collect();
        let bytes = serde_json::to_string(&defs).unwrap().len();
        assert!(bytes < 6_200, "tools/list grew to {bytes} bytes");

        let argv = |arguments: Value| tool("map").argv(&map(arguments));
        assert_eq!(
            argv(json!({"cycles": true, "budget": 900})).unwrap(),
            ["map", "--cycles", "--budget=900"]
        );
        assert_eq!(argv(json!({"cycles": false})).unwrap(), ["map"]);
        // The HTML explorer writes files, so it stays out of reach.
        for hidden in ["html", "out", "changed", "staged", "base"] {
            assert!(argv(json!({hidden: true})).is_err(), "{hidden}");
        }

        let both = map(json!({"cycles": true, "explain": "f"}));
        assert_eq!(
            exclusive("map", &both).as_deref(),
            Some("map: `cycles` cannot be combined with `explain`")
        );
        assert_eq!(exclusive("context", &both), None);
        for unset in [json!(false), Value::Null] {
            let cycles_unset = map(json!({"cycles": unset, "explain": "f"}));
            assert_eq!(exclusive("map", &cycles_unset), None);
            let explain_unset = map(json!({"cycles": true, "explain": unset}));
            assert_eq!(exclusive("map", &explain_unset), None);
        }

        let temp = tempfile::tempdir().unwrap();
        let ws = Workspace::discover_from(temp.path()).unwrap();
        let mut server = Server {
            root: ws.root.clone(),
            workspace: ws,
            exe: PathBuf::from("justless"),
            session: new_session(),
            initialized: true,
            version: Some(LEGACY_VERSIONS[0]),
        };
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "map", "arguments": {"cycles": true, "explain": "f"}}});
        let reply = server
            .handle(request.to_string().as_bytes())
            .expect("JSON-RPC error reply");
        assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{reply}");
    }

    #[test]
    fn map_unused_is_a_flag_that_excludes_explain_and_cycles() {
        let definition = tool("map").definition();
        let properties = definition["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(properties["unused"]["type"], "boolean");

        let argv = |arguments: Value| tool("map").argv(&map(arguments));
        assert_eq!(
            argv(json!({"unused": true, "budget": 900})).unwrap(),
            ["map", "--unused", "--budget=900"]
        );
        assert_eq!(argv(json!({"unused": false})).unwrap(), ["map"]);

        let with_explain = map(json!({"unused": true, "explain": "f"}));
        assert_eq!(
            exclusive("map", &with_explain).as_deref(),
            Some("map: `unused` cannot be combined with `explain`")
        );
        let with_cycles = map(json!({"unused": true, "cycles": true}));
        assert_eq!(
            exclusive("map", &with_cycles).as_deref(),
            Some("map: `unused` cannot be combined with `cycles`")
        );
        for unset in [json!(false), Value::Null] {
            let unused_unset_explain = map(json!({"unused": unset, "explain": "f"}));
            assert_eq!(exclusive("map", &unused_unset_explain), None);
            let unused_unset_cycles = map(json!({"unused": unset, "cycles": true}));
            assert_eq!(exclusive("map", &unused_unset_cycles), None);
            let explain_unset = map(json!({"unused": true, "explain": unset}));
            assert_eq!(exclusive("map", &explain_unset), None);
            let cycles_unset = map(json!({"unused": true, "cycles": unset}));
            assert_eq!(exclusive("map", &cycles_unset), None);
        }

        let temp = tempfile::tempdir().unwrap();
        let ws = Workspace::discover_from(temp.path()).unwrap();
        let mut server = Server {
            root: ws.root.clone(),
            workspace: ws,
            exe: PathBuf::from("justless"),
            session: new_session(),
            initialized: true,
            version: Some(LEGACY_VERSIONS[0]),
        };
        for (id, arguments) in [
            (1, json!({"unused": true, "explain": "f"})),
            (2, json!({"unused": true, "cycles": true})),
        ] {
            let request = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "map", "arguments": arguments}});
            let reply = server
                .handle(request.to_string().as_bytes())
                .expect("JSON-RPC error reply");
            assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{reply}");
        }
    }

    #[test]
    fn option_injection_and_malformed_params_are_hardened_within_compact_schema() {
        // 1. All 19 tools stay read-only and the schema stays < 6,200 bytes.
        let defs: Vec<Value> = TOOLS.iter().map(Tool::definition).collect();
        assert_eq!(defs.len(), 19);
        let schema_bytes = serde_json::to_string(&defs).unwrap().len();
        assert!(
            schema_bytes < 6_200,
            "tools/list schema must stay < 6,200 B, got {schema_bytes}"
        );
        for forbidden in [
            "edit", "rename", "move", "run", "exec", "init", "mask", "doctor", "test",
        ] {
            assert!(
                !TOOLS.iter().any(|t| t.name == forbidden),
                "mutating/unscoped tool {forbidden} must never be exposed"
            );
        }

        // 2. Every positional tool places `--` before untrusted `-`-prefixed values,
        //    and the real CLI parser treats them as positional data, never flags.
        let cases: &[(&str, Value, &[&str])] = &[
            (
                "query",
                json!({"symbol": "--html"}),
                &["query", "--", "--html"],
            ),
            (
                "query",
                json!({"symbol": "--help"}),
                &["query", "--", "--help"],
            ),
            (
                "path",
                json!({"from": "--help", "to": "-V"}),
                &["path", "--", "--help", "-V"],
            ),
            ("find", json!({"text": "--json"}), &["find", "--", "--json"]),
            (
                "lookup",
                json!({"question": "--help"}),
                &["lookup", "--", "--help"],
            ),
            (
                "read",
                json!({"file": "-flag.rs"}),
                &["read", "--", "-flag.rs"],
            ),
            (
                "read",
                json!({"files": ["./-flag.rs", "--outline"]}),
                &["read", "--", "-flag.rs", "--outline"],
            ),
            (
                "code",
                json!({"file": "-flag.rs", "to": 5}),
                &["code", "--to=5", "--", "-flag.rs"],
            ),
            (
                "expand",
                json!({"file": "-flag.rs", "selector": "--json"}),
                &["expand", "--", "-flag.rs", "--json"],
            ),
            (
                "pack",
                json!({"question": "--fresh"}),
                &["pack", "--", "--fresh"],
            ),
            (
                "affected",
                json!({"target": "--json"}),
                &["affected", "--", "--json"],
            ),
            (
                "search",
                json!({"run_id": "run-abc", "text": "--unredacted"}),
                &["search", "--", "run-abc", "--unredacted"],
            ),
            (
                "history",
                json!({"text": "--oldest"}),
                &["history", "--", "--oldest"],
            ),
            (
                "filters",
                json!({"command": ["--json", "--help"]}),
                &["filters", "show", "--", "--json", "--help"],
            ),
        ];
        for (name, args, expected) in cases {
            let argv = tool(name).argv(&map(args.clone())).unwrap();
            assert_eq!(argv, *expected, "{name}");
        }
        // Option values use `--flag=value`, so `map --explain=--html` never triggers `--html`.
        let map_argv = tool("map")
            .argv(&map(json!({"explain": "--html"})))
            .unwrap();
        assert_eq!(map_argv, ["map", "--explain=--html"]);

        // 3. Malformed ranges, locations, recall IDs, and Git refs are rejected cleanly.
        for (name, bad) in [
            ("code", json!({"file": "src/a.rs", "from": 20, "to": 10})),
            ("log", json!({"run_id": "run-abc", "from": 20, "to": 10})),
            ("context", json!({"at": "src/a.rs:0"})),
            ("context", json!({"at": "src/a.rs:50-10"})),
            ("context", json!({"at": "src/a.rs:999999999999999"})),
            ("recall", json!({"id": "--json"})),
            ("review", json!({"base": "--exec=id"})),
            ("review", json!({"base": "main --upload-pack=x"})),
            ("review", json!({"base": "   "})),
            ("affected", json!({"changes": true, "base": "-c"})),
            (
                "context",
                json!({"changes": true, "base": "main\n--upload-pack=x"}),
            ),
            ("filters", json!({"command": []})),
            ("filters", json!({"command": [""]})),
            ("filters", json!({"command": ["cargo"], "check": true})),
            ("filters", json!({"check": "yes"})),
            ("filters", json!({"eject": true})),
            ("filters", json!({"input": "/etc/passwd"})),
        ] {
            assert!(
                tool(name).argv(&map(bad.clone())).is_err(),
                "{name} should reject {bad}"
            );
        }

        // 4. Protocol-level malformed params return JSON-RPC -32602 (INVALID_PARAMS).
        let temp = tempfile::tempdir().unwrap();
        let ws = Workspace::discover_from(temp.path()).unwrap();
        let mut server = Server {
            root: ws.root.clone(),
            workspace: ws,
            exe: PathBuf::from("justless"),
            session: new_session(),
            initialized: true,
            version: Some(LEGACY_VERSIONS[0]),
        };
        for req in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":""}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":"bad"}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":""}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"edit","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"query","arguments":"not-obj"}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":"not-obj"}),
        ] {
            let reply = server
                .handle(req.to_string().as_bytes())
                .expect("JSON-RPC error reply");
            assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{req} -> {reply}");
        }
    }

    #[test]
    fn expand_targets_and_new_readonly_flags_validate_and_build_argv() {
        // 1. Cross-file batch `expand` (`targets`).
        let expand_def = tool("expand").definition();
        assert!(expand_def["inputSchema"].get("required").is_none());
        let eprops = expand_def["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(eprops["targets"]["type"], "array");
        assert_eq!(eprops["targets"]["items"]["type"], "string");

        assert_eq!(
            tool("expand")
                .argv(&map(json!({
                    "targets": ["./src/a.rs:foo", "src/b.rs:L10-30", "src/c.rs:Mod::bar"],
                    "fresh": true
                })))
                .unwrap(),
            [
                "expand",
                "--fresh",
                "--",
                "src/a.rs:foo",
                "src/b.rs:L10-30",
                "src/c.rs:Mod::bar"
            ]
        );
        // Single string or 1-element target list works too.
        assert_eq!(
            tool("expand")
                .argv(&map(json!({"targets": ["src/a.rs:REV#1,#2"]})))
                .unwrap(),
            ["expand", "--", "src/a.rs:REV#1,#2"]
        );
        // Mutual exclusion, missing args, revision with targets, and empty targets.
        for bad in [
            json!({}),
            json!({"file": "src/a.rs"}),
            json!({"selector": "foo"}),
            json!({"file": "src/a.rs", "selector": "foo", "targets": ["src/b.rs:bar"]}),
            json!({"file": "src/a.rs", "targets": ["src/b.rs:bar"]}),
            json!({"selector": "foo", "targets": ["src/b.rs:bar"]}),
            json!({"targets": ["src/a.rs:foo"], "revision": "abc123"}),
            json!({"targets": []}),
        ] {
            assert!(
                tool("expand").argv(&map(bad.clone())).is_err(),
                "expand should reject {bad}"
            );
        }
        // Path traversal, absolute paths, `.justless/` state, and malformed targets rejected.
        for bad_target in [
            "../outside.rs:foo",
            "src/../../outside.rs:L1-5",
            "/etc/passwd:L1-5",
            "C:\\Windows\\win.ini:L1-5",
            "C:/etc/passwd:L1-5",
            ".justless/runs/r1/stdout:L1-5",
            "./.justless/index.bin:L1-5",
            "sub/.justless/runs/r1/stdout:L1-5",
            ".:foo",
            "src/a.rs",
            "src/a.rs:",
            ":foo",
            "src/a.rs::foo",
        ] {
            assert!(
                tool("expand")
                    .argv(&map(json!({"targets": [bad_target]})))
                    .is_err(),
                "expand targets must reject {bad_target:?}"
            );
        }

        // 2. New read-only flags on `query`, `read`, `affected`, `review`, `stats`.
        assert_eq!(
            tool("query")
                .argv(&map(json!({
                    "symbol": "parse",
                    "exclude": ["tests/**", "*.spec.ts"],
                    "budget": 1200
                })))
                .unwrap(),
            [
                "query",
                "--exclude=tests/**",
                "--exclude=*.spec.ts",
                "--budget=1200",
                "--",
                "parse"
            ]
        );
        assert_eq!(
            tool("read")
                .argv(&map(json!({"file": "src", "depth": 2})))
                .unwrap(),
            ["read", "--depth=2", "--", "src"]
        );
        assert_eq!(
            tool("read")
                .argv(&map(
                    json!({"file": "openapi.yaml", "kind": "operation|schema"})
                ))
                .unwrap(),
            ["read", "--kind=operation|schema", "--", "openapi.yaml"]
        );
        assert_eq!(
            tool("read")
                .argv(&map(json!({
                    "files": ["openapi.yaml", "asyncapi.yaml"],
                    "kind": "operation, schema",
                    "json": true
                })))
                .unwrap(),
            [
                "read",
                "--kind=operation, schema",
                "--json",
                "--",
                "openapi.yaml",
                "asyncapi.yaml"
            ]
        );
        assert_eq!(
            tool("read")
                .argv(&map(json!({"file": "src/a.rs", "kind": "use_extension"})))
                .unwrap(),
            ["read", "--kind=use_extension", "--", "src/a.rs"]
        );
        for bad_kind in [
            "--unredacted",
            "-x",
            "  --unredacted",
            "operation|--unredacted",
            "operation,-x",
            "",
            "   ",
            "operation\n--json",
            "operation\tschema",
            "|",
            ",",
            "operation|",
            "|schema",
            "operation schema",
            "operation;rm",
        ] {
            assert!(
                tool("read")
                    .argv(&map(json!({"file": "openapi.yaml", "kind": bad_kind})))
                    .is_err(),
                "read must reject invalid kind {bad_kind:?}"
            );
        }
        assert!(
            tool("read")
                .argv(&map(json!({"file": "src", "depth": 0})))
                .is_err()
        );
        assert!(
            tool("read")
                .argv(&map(json!({"file": "src", "depth": 33})))
                .is_err()
        );

        assert_eq!(
            tool("affected")
                .argv(&map(json!({"changes": true, "staged": true, "depth": 2})))
                .unwrap(),
            ["affected", "--changes", "--staged", "--depth=2"]
        );
        assert!(
            tool("affected")
                .argv(&map(json!({"target": "foo", "staged": true})))
                .is_err()
        );
        assert!(
            tool("affected")
                .argv(&map(
                    json!({"changes": true, "staged": true, "base": "main"})
                ))
                .is_err()
        );

        assert_eq!(
            tool("review")
                .argv(&map(json!({"staged": true, "depth": 3, "budget": 2048})))
                .unwrap(),
            ["review", "--staged", "--depth=3", "--budget=2048"]
        );
        assert!(
            tool("review")
                .argv(&map(json!({"staged": true, "base": "main"})))
                .is_err()
        );

        assert_eq!(tool("stats").argv(&map(json!({}))).unwrap(), ["stats"]);
        assert_eq!(
            tool("stats")
                .argv(&map(json!({"days": 30, "sessions": true})))
                .unwrap(),
            ["stats", "--days=30", "--sessions"]
        );
        assert!(tool("stats").argv(&map(json!({"days": 0}))).is_err());
        assert!(tool("stats").argv(&map(json!({"days": 9999}))).is_err());
        assert!(tool("stats").argv(&map(json!({"all": true}))).is_err());
        assert_eq!(
            tool("stats")
                .argv(&map(json!({"days": 7, "json": true})))
                .unwrap(),
            ["stats", "--days=7", "--json"]
        );

        // 3. Structured `--json` parity across read-only tools and `filters`.
        assert_eq!(
            tool("map")
                .argv(&map(json!({"unused": true, "budget": 900, "json": true})))
                .unwrap(),
            ["map", "--unused", "--budget=900", "--json"]
        );
        assert_eq!(
            tool("map")
                .argv(&map(json!({"cycles": true, "json": true})))
                .unwrap(),
            ["map", "--cycles", "--json"]
        );
        assert_eq!(
            tool("map")
                .argv(&map(json!({"explain": "foo", "json": true})))
                .unwrap(),
            ["map", "--explain=foo", "--json"]
        );
        assert_eq!(
            tool("review")
                .argv(&map(json!({"base": "main", "depth": 2, "json": true})))
                .unwrap(),
            ["review", "--base=main", "--depth=2", "--json"]
        );
        assert_eq!(
            tool("lookup")
                .argv(&map(
                    json!({"question": "orders", "graph": true, "json": true})
                ))
                .unwrap(),
            ["lookup", "--graph", "--json", "--", "orders"]
        );
        assert_eq!(
            tool("affected")
                .argv(&map(json!({"target": "foo", "json": true})))
                .unwrap(),
            ["affected", "--json", "--", "foo"]
        );
        assert_eq!(
            tool("find")
                .argv(&map(json!({"text": "foo", "json": true})))
                .unwrap(),
            ["find", "--json", "--", "foo"]
        );
        assert_eq!(
            tool("read")
                .argv(&map(json!({"file": "src/a.rs", "json": true})))
                .unwrap(),
            ["read", "--json", "--", "src/a.rs"]
        );
        assert_eq!(
            tool("expand")
                .argv(&map(
                    json!({"file": "src/a.rs", "selector": "foo", "json": true})
                ))
                .unwrap(),
            ["expand", "--json", "--", "src/a.rs", "foo"]
        );
        assert_eq!(
            tool("filters").argv(&map(json!({}))).unwrap(),
            ["filters", "list"]
        );
        assert_eq!(
            tool("filters").argv(&map(json!({"json": true}))).unwrap(),
            ["filters", "list", "--json"]
        );
        assert_eq!(
            tool("filters").argv(&map(json!({"check": true}))).unwrap(),
            ["filters", "check"]
        );
        assert_eq!(
            tool("filters")
                .argv(&map(json!({"check": true, "json": true})))
                .unwrap(),
            ["filters", "check", "--json"]
        );
        assert_eq!(
            tool("filters")
                .argv(&map(json!({"command": ["cargo", "test", "--release"]})))
                .unwrap(),
            ["filters", "show", "--", "cargo", "test", "--release"]
        );
        assert_eq!(
            tool("filters")
                .argv(&map(json!({"command": "pytest", "json": true})))
                .unwrap(),
            ["filters", "show", "--json", "--", "pytest"]
        );
        assert_eq!(
            tool("filters")
                .argv(&map(json!({"check": false, "command": ["git", "diff"]})))
                .unwrap(),
            ["filters", "show", "--", "git", "diff"]
        );
        assert_eq!(
            exclusive(
                "filters",
                &map(json!({"command": ["cargo"], "check": true}))
            )
            .as_deref(),
            Some("filters: `command` cannot be combined with `check`")
        );
    }

    #[test]
    fn user_paths_support_claude_cursor_codex_and_gemini_global_install() {
        assert_eq!(
            claude_mcp_path(
                Some(PathBuf::from("/custom/claude")),
                Some(PathBuf::from("/home/u"))
            ),
            Some(PathBuf::from("/custom/claude/.claude.json"))
        );
        assert_eq!(
            claude_mcp_path(None, Some(PathBuf::from("/home/u"))),
            Some(PathBuf::from("/home/u/.claude.json"))
        );

        for client in [
            Client::Claude,
            Client::Cursor,
            Client::Codex,
            Client::Gemini,
            Client::Kiro,
            Client::Agy,
            Client::Windsurf,
        ] {
            let path = client
                .user_path()
                .unwrap_or_else(|| panic!("{client:?} should have a user_path"))
                .unwrap();
            let expected_suffix = match client {
                Client::Claude => ".claude.json",
                Client::Cursor | Client::Kiro => "mcp.json",
                Client::Codex => "config.toml",
                Client::Gemini => "settings.json",
                Client::Agy | Client::Windsurf => "mcp_config.json",
                _ => unreachable!(),
            };
            assert!(
                path.ends_with(expected_suffix),
                "{client:?}: expected suffix {expected_suffix}, got {}",
                path.display()
            );
        }
        for project_only in [Client::VsCode, Client::Cline, Client::Roo, Client::Kilo] {
            assert!(
                project_only.user_path().is_none(),
                "{project_only:?} should remain project-local"
            );
        }
        // None of Claude/Cursor/Codex/Gemini should flip `is_global()` — project
        // installs without `--global` must keep targeting project-local files.
        for client in [
            Client::Claude,
            Client::Cursor,
            Client::Codex,
            Client::Gemini,
        ] {
            assert!(!client.is_global(), "{client:?}");
        }
    }

    #[test]
    fn context_and_affected_imply_changes_for_base_and_staged_while_rejecting_conflicts() {
        // Positive cases: bare `base` and `staged`, plus explicit `changes: true` forms.
        for (name, args, expected) in [
            (
                "context",
                json!({"base": "HEAD~1"}),
                &["context", "--base=HEAD~1"][..],
            ),
            (
                "context",
                json!({"staged": true}),
                &["context", "--staged"][..],
            ),
            (
                "context",
                json!({"changes": true, "base": "HEAD~1"}),
                &["context", "--changes", "--base=HEAD~1"][..],
            ),
            (
                "context",
                json!({"changes": true, "staged": true}),
                &["context", "--changes", "--staged"][..],
            ),
            (
                "affected",
                json!({"base": "HEAD~1"}),
                &["affected", "--base=HEAD~1"][..],
            ),
            (
                "affected",
                json!({"staged": true, "depth": 2}),
                &["affected", "--staged", "--depth=2"][..],
            ),
            (
                "affected",
                json!({"changes": true, "base": "main"}),
                &["affected", "--changes", "--base=main"][..],
            ),
            (
                "affected",
                json!({"changes": true, "staged": true}),
                &["affected", "--changes", "--staged"][..],
            ),
        ] {
            assert_eq!(
                tool(name).argv(&map(args.clone())).unwrap(),
                expected,
                "{name} {args}"
            );
        }

        // Diff mode on `context` never uses session dedup.
        assert!(!uses_session("context", &map(json!({"base": "HEAD~1"}))));
        assert!(!uses_session("context", &map(json!({"staged": true}))));

        // Missing inputs and conflicting combinations are rejected cleanly.
        for (name, bad, needle) in [
            ("context", json!({}), "exactly one"),
            ("context", json!({"changes": false}), "exactly one"),
            ("context", json!({"staged": false}), "exactly one"),
            (
                "context",
                json!({"base": "HEAD~1", "staged": true}),
                "`staged` or `base`, not both",
            ),
            (
                "context",
                json!({"changes": true, "base": "HEAD~1", "staged": true}),
                "`staged` or `base`, not both",
            ),
            (
                "context",
                json!({"at": "src/a.rs:1", "base": "HEAD~1"}),
                "exactly one",
            ),
            (
                "context",
                json!({"at": "src/a.rs:1", "staged": true}),
                "exactly one",
            ),
            (
                "context",
                json!({"symbol": "foo", "base": "HEAD~1"}),
                "exactly one",
            ),
            (
                "context",
                json!({"symbol": "foo", "staged": true}),
                "exactly one",
            ),
            (
                "context",
                json!({"run_id": "run-1a2b3c", "base": "HEAD~1"}),
                "exactly one",
            ),
            (
                "context",
                json!({"run_id": "run-1a2b3c", "staged": true}),
                "exactly one",
            ),
            ("affected", json!({}), "exactly one of `target`"),
            (
                "affected",
                json!({"changes": false}),
                "exactly one of `target`",
            ),
            (
                "affected",
                json!({"base": "HEAD~1", "staged": true}),
                "`staged` or `base`, not both",
            ),
            (
                "affected",
                json!({"changes": true, "base": "HEAD~1", "staged": true}),
                "`staged` or `base`, not both",
            ),
            (
                "affected",
                json!({"target": "foo", "base": "HEAD~1"}),
                "exactly one of `target`",
            ),
            (
                "affected",
                json!({"target": "foo", "staged": true}),
                "exactly one of `target`",
            ),
            (
                "affected",
                json!({"target": "foo", "changes": true}),
                "exactly one of `target`",
            ),
        ] {
            let err = tool(name)
                .argv(&map(bad.clone()))
                .expect_err(&format!("{name} should reject {bad}"));
            assert!(
                err.contains(needle),
                "{name} {bad}: expected {needle:?} in {err:?}"
            );
        }
    }

    #[test]
    fn read_filter_and_kind_parity_flag_injection_and_schema_budget() {
        // 1. Schema includes `filter`, `match`, `kind`, stays compact (< 6,200 B < 6,500 B),
        //    exposes 19 read-only tools and zero mutating commands.
        let defs: Vec<Value> = TOOLS.iter().map(Tool::definition).collect();
        assert_eq!(defs.len(), 19);
        let schema_bytes = serde_json::to_string(&defs).unwrap().len();
        assert!(
            schema_bytes < 6_200,
            "tools/list schema must stay < 6,200 B (< 6,500 B budget), got {schema_bytes}"
        );
        for forbidden in [
            "edit", "rename", "move", "run", "exec", "init", "mask", "doctor", "test", "apply",
            "write",
        ] {
            assert!(
                !TOOLS.iter().any(|t| t.name == forbidden),
                "mutating/unscoped tool {forbidden} must never be exposed"
            );
        }
        let read_props = &tool("read").definition()["inputSchema"]["properties"];
        assert_eq!(read_props["filter"]["type"], "string");
        assert_eq!(read_props["match"]["type"], "string");
        assert_eq!(read_props["kind"]["type"], "string");

        // `lookup` exposes both `graph` and `logs`.
        let lookup_props = &tool("lookup").definition()["inputSchema"]["properties"];
        assert_eq!(lookup_props["graph"]["type"], "boolean");
        assert_eq!(lookup_props["logs"]["type"], "boolean");
        assert_eq!(
            tool("lookup")
                .argv(&map(
                    json!({"question": "orders", "logs": true, "graph": true, "json": true})
                ))
                .unwrap(),
            ["lookup", "--logs", "--graph", "--json", "--", "orders"]
        );

        // 2. Wave 28/31 config outlines: `kind` + `filter` forward cleanly.
        for (file, kind, filter) in [
            ("openapi.yaml", "operation|schema", "getOrder|Order"),
            ("events/orders.yaml", "channel|message", "orders.created"),
            (".github/workflows/ci.yml", "job|step", "build|test"),
            (".gitlab-ci.yml", "job", ".build-template"),
            ("docker-compose.yml", "service", "api-service|postgres"),
            ("infra/main.tf", "resource,variable", "aws_s3_bucket.assets"),
            ("db/schema.sql", "table|index", "purchase_orders"),
            ("nginx.conf", "location|upstream", "/api/v1"),
            ("Justfile", "recipe", "test|lint"),
            ("Dockerfile", "stage", "builder"),
        ] {
            assert_eq!(
                tool("read")
                    .argv(&map(json!({
                        "file": file,
                        "outline": true,
                        "kind": kind,
                        "filter": filter,
                        "json": true
                    })))
                    .unwrap(),
                [
                    "read",
                    "--outline",
                    &format!("--filter={filter}"),
                    &format!("--kind={kind}"),
                    "--json",
                    "--",
                    file
                ]
            );
        }
        assert_eq!(
            tool("read")
                .argv(&map(json!({
                    "files": ["openapi.yaml", "events/orders.yaml"],
                    "kind": "operation|channel",
                    "filter": "GET /orders"
                })))
                .unwrap(),
            [
                "read",
                "--filter=GET /orders",
                "--kind=operation|channel",
                "--",
                "openapi.yaml",
                "events/orders.yaml"
            ]
        );
        assert_eq!(
            tool("read")
                .argv(&map(json!({"file": "src/lib.rs", "match": "Foo::bar"})))
                .unwrap(),
            ["read", "--match=Foo::bar", "--", "src/lib.rs"]
        );

        // 3. `match` and `filter` are mutually exclusive aliases.
        let both_err = tool("read")
            .argv(&map(json!({
                "file": "openapi.yaml",
                "match": "orders",
                "filter": "invoice"
            })))
            .unwrap_err();
        assert!(
            both_err.contains("`match` or `filter`, not both"),
            "{both_err}"
        );

        // 4. Strict flag-injection and control-character rejection across `filter`, `match`, `kind`, and paths.
        for bad_filter in [
            "--unredacted",
            "-x",
            "  --json",
            "orders|--unredacted",
            "orders|-v",
            "orders|",
            "|orders",
            "|",
            "",
            "   ",
            "orders\n--json",
            "orders\r--json",
            "orders\tfoo",
            "orders\x1b[31m",
        ] {
            for field in ["filter", "match"] {
                let err = tool("read")
                    .argv(&map(json!({"file": "openapi.yaml", field: bad_filter})))
                    .expect_err(&format!("read must reject {field}={bad_filter:?}"));
                assert!(
                    err.contains(&format!("`{field}`")),
                    "{field}={bad_filter:?}: {err}"
                );
            }
        }
        for bad_path in [
            "../outside.yaml",
            "C:\\Windows\\win.ini",
            "C:/etc/passwd",
            "..\\outside.yaml",
            ".justless\\runs\\r1\\stdout",
            "src/a.rs\n--json",
            "src/a.rs\tfoo",
        ] {
            assert!(
                tool("read").argv(&map(json!({"file": bad_path}))).is_err(),
                "read must reject file={bad_path:?}"
            );
            assert!(
                tool("read")
                    .argv(&map(json!({"files": ["openapi.yaml", bad_path]})))
                    .is_err(),
                "read must reject files containing {bad_path:?}"
            );
        }
    }

    /// Drives `integrations/opencode.js` (the OpenCode counterpart of this
    /// server's read-only surface) with a fake `justless` binary: secret paths
    /// never reach the binary, and reasoning blocks survive masking untouched.
    #[cfg(unix)]
    #[test]
    fn mcp_opencode_plugin_keeps_secrets_and_reasoning_out_of_masking() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        if Command::new("node").arg("--version").output().is_err() {
            eprintln!("skipped: node is not on PATH");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let plugin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../integrations/opencode.js")
            .canonicalize()
            .unwrap();
        let call_log = root.join("calls.log");
        let fake = root.join("fake-justless");
        std::fs::write(
            &fake,
            r##"#!/usr/bin/env node
const fs = require("node:fs");
const mode = process.argv[3];
let body = "";
process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => { body += chunk; });
process.stdin.on("end", () => {
  fs.appendFileSync(process.env.CALL_LOG, JSON.stringify({ mode, body }) + "\n");
  if (mode === "after-tool") { process.stdout.write(JSON.stringify({ output: "shrunk" })); return; }
  if (mode !== "mask") return;
  const request = JSON.parse(body);
  for (const message of request.messages) {
    for (const part of message.parts || message.content || []) {
      if (part.state && part.state.output) part.state.output = "[justless recall MASKED]";
      if (part.result && typeof part.result.value === "string" && part.result.value) {
        part.result.value = "[justless recall MASKED]";
      }
    }
  }
  process.stdout.write(JSON.stringify(request));
});
"##,
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let harness = r#"
const fs = await import("node:fs");
const plugin = (await import(process.env.PLUGIN)).default;
const log = process.env.CALL_LOG;
const calls = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8") : "");
const reset = () => { if (fs.existsSync(log)) fs.unlinkSync(log); };
const v1 = await plugin.server({ directory: process.env.PROJECT });
let v2After;
let v2Context;
await plugin.setup({
  location: { directory: process.env.PROJECT },
  tool: { hook: async (name, cb) => { if (name === "execute.after") v2After = cb; } },
  session: { hook: async (name, cb) => { if (name === "context") v2Context = cb; } },
});
const big = "PRIVATE_VALUE=abcdefghijklmnop0123456789\n".repeat(40);

// 1. Secret paths stay raw for read, grep and glob in v1 and v2 without spawning the binary.
const secrets = [
  ".env", ".env.local", "config/.envrc", "deploy/prod.env",
  "terraform.tfvars", "infra/prod.tfvars.bak", "infra/prod.auto.tfvars.json",
  "terraform.tfstate", "terraform.tfstate.backup", "env/prod.tfstate", "terraform.tfstate.d/dev/x",
  "kubeconfig", ".kube/config", "kubeconfig-prod", "dev_kubeconfig", "clusters/admin.kubeconfig",
  "credentials", "config/credentials.json", "C:\\Users\\a\\.aws\\credentials",
  ".ssh/id_ed25519", "keys/server.key", "certs/tls.pem", "file:///home/a/.ssh/id_rsa",
];
for (const p of secrets) {
  for (const [tool, args] of [
    ["read", { filePath: p }],
    ["grep", { pattern: "KEY", path: p }],
    ["glob", { pattern: "*", path: p }],
  ]) {
    const out = { output: big, metadata: {} };
    await v1["tool.execute.after"]({ tool, args }, out);
    if (out.output !== big) throw new Error(`v1 ${tool} compacted secret ${p}`);
    const event = {
      status: "completed",
      tool,
      input: tool === "read" ? { path: p } : args,
      result: { content: big, metadata: {}, output: { type: "text", content: big } },
    };
    await v2After(event);
    if (event.result.content !== big) throw new Error(`v2 ${tool} compacted secret ${p}`);
  }
}
if (calls()) throw new Error(`secret access reached the binary: ${calls()}`);
// Control: an ordinary read does reach the binary.
const plain = { output: big, metadata: {} };
await v1["tool.execute.after"]({ tool: "read", args: { filePath: "src/lib.rs" } }, plain);
if (plain.output !== "shrunk") throw new Error("ordinary read was not compacted");
reset();

const keep = ["SIG-ANTHROPIC-KEEP", "REDACTED-KEEP", "ENC-OPENAI-KEEP", "GEMINI-SIG-KEEP", "PRIVATE_VALUE"];
const leaked = () => keep.filter((marker) => calls().includes(marker));
const logA = "running 12 tests\n".repeat(30);
const logB = "Compiling crate v0.1.0\n".repeat(30);
const masked = "[justless recall MASKED]";

// 2. v1: reasoning parts and secret tool parts survive; duplicate bash output is masked.
const tool = (id, name, input, output) => ({
  type: "tool", callID: id, tool: name, state: { status: "completed", input, output },
});
const v1Msgs = [
  { info: { role: "user", model: { providerID: "anthropic", id: "claude-sonnet-4-6" } }, parts: [] },
  { info: { role: "assistant" }, parts: [
    { type: "reasoning", text: "plan", metadata: { anthropic: { signature: "SIG-ANTHROPIC-KEEP" } } },
    { type: "reasoning", text: "", metadata: { anthropic: { redactedData: "REDACTED-KEEP" } } },
    tool("s1", "read", { filePath: "deploy/terraform.tfstate" }, big),
    tool("s2", "grep", { pattern: "token", path: "kubeconfig-prod" }, big),
    tool("s3", "glob", { pattern: "*", path: "config/credentials.json" }, big),
    tool("b1", "bash", { command: "cargo test" }, logA),
    tool("b2", "bash", { command: "cargo test" }, logA),
    tool("b3", "bash", { command: "cargo build" }, logB),
    tool("b4", "bash", { command: "cargo build" }, logB),
  ] },
];
const v1Kept = JSON.stringify(v1Msgs[1].parts.slice(0, 5));
await v1["experimental.chat.messages.transform"]({}, { messages: v1Msgs });
if (JSON.stringify(v1Msgs[1].parts.slice(0, 5)) !== v1Kept) throw new Error("v1 altered reasoning or secret parts");
if (!v1Msgs[1].parts.slice(5).every((part) => part.state.output === masked)) {
  throw new Error("v1 did not mask duplicate bash output");
}
if (!calls().includes("\"mode\":\"mask\"")) throw new Error("v1 mask was not requested");
if (leaked().length) throw new Error(`v1 mask request leaked ${leaked()}`);
reset();

// 3. v2: Anthropic thinking/redacted_thinking, OpenAI reasoning and Gemini thought parts stay
//    byte-identical; secret results and results carrying a thought signature stay raw.
const call = (id, name, input) => ({ type: "tool-call", id, name, input });
const result = (id, name, value, extra = {}) => ({ type: "tool-result", id, name, result: { type: "text", value }, ...extra });
const v2Msgs = [
  { role: "user", content: [{ type: "text", text: "fix it" }] },
  { role: "assistant", content: [
    { type: "thinking", thinking: "anthropic plan", signature: "SIG-ANTHROPIC-KEEP" },
    { type: "redacted_thinking", data: "REDACTED-KEEP" },
    { type: "reasoning", text: "summary", providerOptions: { openai: { itemId: "rs_1", reasoningEncryptedContent: "ENC-OPENAI-KEEP" } } },
    { type: "text", text: "gemini thought", thought: true, providerOptions: { google: { thoughtSignature: "GEMINI-SIG-KEEP" } } },
    call("c1", "read", { path: "infra/prod.tfvars.bak" }),
    call("c2", "grep", { pattern: "x", path: ".env.local" }),
    call("c3", "glob", { pattern: "*", path: "keys/server.key" }),
    call("c4", "bash", { command: "cargo test" }),
    call("c5", "bash", { command: "cargo test" }),
    call("c6", "bash", { command: "cargo build" }),
    call("c7", "bash", { command: "cargo build" }),
    call("c8", "bash", { command: "cargo build" }),
  ] },
  { role: "tool", content: [
    result("c1", "read", big),
    result("c2", "grep", big),
    result("c3", "glob", big),
    result("c4", "bash", logA),
    result("c5", "bash", logA),
    result("c6", "bash", logB),
    result("c7", "bash", logB),
    result("c8", "bash", logB, { providerOptions: { google: { thoughtSignature: "GEMINI-SIG-KEEP" } } }),
  ] },
];
const v2Assistant = JSON.stringify(v2Msgs[1]);
const v2Raw = JSON.stringify([...v2Msgs[2].content.slice(0, 3), v2Msgs[2].content[7]]);
await v2Context({ model: { providerID: "anthropic", id: "claude-sonnet-4-6" }, messages: v2Msgs });
if (JSON.stringify(v2Msgs[1]) !== v2Assistant) throw new Error("v2 altered reasoning or tool-call parts");
if (JSON.stringify([...v2Msgs[2].content.slice(0, 3), v2Msgs[2].content[7]]) !== v2Raw) {
  throw new Error("v2 retired a secret or signed result");
}
if (!v2Msgs[2].content.slice(3, 7).every((part) => part.result.value === masked)) {
  throw new Error("v2 did not mask duplicate bash output");
}
if (!calls().includes("\"mode\":\"mask\"")) throw new Error("v2 mask was not requested");
if (leaked().length) throw new Error(`v2 mask request leaked ${leaked()}`);
console.log("ok");
"#;
        let output = Command::new("node")
            .args(["--input-type=module", "-e", harness])
            .current_dir(&root)
            .env("PLUGIN", format!("file://{}", plugin.display()))
            .env("PROJECT", &root)
            .env("CALL_LOG", &call_log)
            .env("JUSTLESS_BIN", &fake)
            .env_remove("JUSTLESS_DISABLE")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "ok",
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(test)]
mod justless_state_tests {
    use super::{TOOLS, Tool, normalize_relative};
    use serde_json::{Map, Value, json};

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn tool(name: &str) -> &'static Tool {
        TOOLS.iter().find(|item| item.name == name).unwrap()
    }

    #[test]
    fn file_tools_cannot_reach_raw_run_archives() {
        for blocked in [
            ".justless/runs/r1/stdout",
            ".JUSTLESS/runs/r1/stdout",
            ".JustLess/observations/abc",
            "./.justless/index.bin",
            "./.JUSTLESS/index.bin",
            "sub/.justless/runs/r1/stdout",
            "sub/.JUSTLESS/runs/r1/stdout",
            r"sub\.JustLess\runs\r1\stdout",
            ".justless",
            ".JUSTLESS",
        ] {
            assert_eq!(
                normalize_relative(blocked, false),
                None,
                "normalize_relative(false) must reject `{blocked}`"
            );
            assert_eq!(
                normalize_relative(blocked, true),
                None,
                "normalize_relative(true) must reject `{blocked}`"
            );
            assert!(
                tool("read").argv(&map(json!({"file": blocked}))).is_err(),
                "mcp read must reject `{blocked}`"
            );
            assert!(
                tool("expand")
                    .argv(&map(json!({"targets": [format!("{blocked}:L1-50")]})))
                    .is_err(),
                "mcp expand must reject `{blocked}:L1-50`"
            );
        }
        assert_eq!(
            normalize_relative("src/.justless-notes.md", false).as_deref(),
            Some("src/.justless-notes.md")
        );
    }

    #[cfg(unix)]
    #[test]
    fn opencode_run_readonly_blocks_justless_state_and_secret_paths() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;
        if Command::new("node").arg("--version").output().is_err() {
            eprintln!("skipped: node is not on PATH");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let plugin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../integrations/opencode.js")
            .canonicalize()
            .unwrap();
        let fake = root.join("fake-justless");
        std::fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$*\"\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let harness = r#"
const plugin = (await import(process.env.PLUGIN)).default;
let v2Tool;
await plugin.setup({
  location: { directory: process.env.PROJECT },
  tool: {
    hook: async () => {},
    transform: async (cb) => cb({ add: (def) => { v2Tool = def; } }),
  },
  session: { hook: async () => {} },
});

const blocked = [
  // `.justless` segments (case-insensitive, `/` and `\`) across readonly commands
  ["read", [".justless/runs/run-1/stdout"]],
  ["read", [".JUSTLESS/observations/deadbeef"]],
  ["read", ["sub\\.JustLess\\runs\\run-1\\stdout"]],
  ["expand", [".justless/runs/run-1/stdout", "L1-500"]],
  ["expand", [".justless/runs/run-1/stdout:L1-500"]],
  ["code", [".justless/runs/run-1/stdout", "--from", "1", "--to", "50"]],
  ["context", ["--at=.justless/runs/run-1/stdout:10"]],
  ["find", ["token", "--path", ".JUSTLESS/runs"]],
  // Secret paths across read / expand / code
  ["read", [".env"]],
  ["read", [".env.local"]],
  ["read", ["--outline", "infra/prod.tfvars"]],
  ["read", ["--", "infra/prod.auto.tfvars.json"]],
  ["read", ["infra/prod.tfvars.bak"]],
  ["read", ["terraform.tfstate"]],
  ["read", ["terraform.tfstate.backup"]],
  ["read", ["keys/id_rsa"]],
  ["read", ["keys/id_rsa_deploy"]],
  ["read", ["kubeconfig"]],
  ["read", ["clusters/kubeconfig-prod"]],
  ["read", ["k8s/k8s-secret.yaml"]],
  ["read", ["k8s/k8s-secret.json"]],
  ["expand", [".env", "L1-50"]],
  ["expand", [".env:L1-50"]],
  ["expand", ["src/lib.rs:foo", "infra/prod.tfvars:L1-10"]],
  ["code", ["terraform.tfstate", "--from", "1", "--to", "50"]],
  ["code", ["keys/id_rsa_deploy", "--from", "1", "--to", "50"]],
  ["code", ["kubeconfig", "--from", "1", "--to", "50"]],
];
for (const [command, args] of blocked) {
  let threw = false;
  try {
    await v2Tool.execute({ command, args }, {});
  } catch {
    threw = true;
  }
  if (!threw) throw new Error(`expected block for ${command} ${JSON.stringify(args)}`);
}

// Control: legitimate non-secret reads/expands/code calls still pass through.
const allowed = [
  ["read", ["src/lib.rs", "--outline"]],
  ["read", ["src/.justless-notes.md"]],
  ["read", ["src/auth.rs", "--match", "credentials"]],
  ["expand", ["src/auth.rs", "credentials"]],
  ["code", ["src/lib.rs", "--from", "1", "--to", "20"]],
];
for (const [command, args] of allowed) {
  const res = await v2Tool.execute({ command, args }, {});
  if (!res?.content?.includes(command)) {
    throw new Error(`expected allow for ${command} ${JSON.stringify(args)}, got ${JSON.stringify(res)}`);
  }
}
console.log("ok");
"#;
        let output = Command::new("node")
            .args(["--input-type=module", "-e", harness])
            .current_dir(&root)
            .env("PLUGIN", format!("file://{}", plugin.display()))
            .env("PROJECT", &root)
            .env("JUSTLESS_BIN", &fake)
            .env_remove("JUSTLESS_DISABLE")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "ok",
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
