//! `justless wrap codex`, `justless wrap gemini` and `wrap claude`'s base URL,
//! against a loopback mock upstream that records every request line it receives.
//! Each run starts from an empty environment with stub clients alone on `PATH`,
//! so a real client never runs and no request leaves 127.0.0.1.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

use crate::common::{BIN, executable, has, lacks, text};

// ---------------------------------------------------------------------------
// HTTP on both sides of the proxy

fn read_line(reader: &mut impl BufRead) -> Option<String> {
    let mut line = Vec::new();
    if reader.read_until(b'\n', &mut line).ok()? == 0 {
        return None;
    }
    let line = String::from_utf8_lossy(&line);
    Some(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// A request or status line and its headers, with names in lowercase.
fn read_head(reader: &mut impl BufRead) -> Option<(String, Vec<(String, String)>)> {
    let first = read_line(reader)?;
    let mut headers = Vec::new();
    loop {
        let line = read_line(reader)?;
        if line.is_empty() {
            return Some((first, headers));
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, value)| value.as_str())
}

/// The next chunk of a chunked body, or `None` after the last one.
fn next_chunk(reader: &mut impl BufRead) -> Option<Vec<u8>> {
    let size = read_line(reader)?;
    let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
    if size == 0 {
        while !read_line(reader)?.is_empty() {}
        return None;
    }
    let mut chunk = vec![0; size];
    reader.read_exact(&mut chunk).ok()?;
    read_line(reader)?;
    Some(chunk)
}

/// A body framed by its headers. Without a length or chunking, `to_end` reads
/// to the end of the connection, as a response's body is.
fn read_body(
    reader: &mut impl BufRead,
    headers: &[(String, String)],
    to_end: bool,
) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    if header(headers, "transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        while let Some(chunk) = next_chunk(reader) {
            body.extend_from_slice(&chunk);
        }
    } else if let Some(length) = header(headers, "content-length") {
        body = vec![0; length.parse().ok()?];
        reader.read_exact(&mut body).ok()?;
    } else if to_end {
        reader.read_to_end(&mut body).ok()?;
    }
    Some(body)
}

// ---------------------------------------------------------------------------
// Mock upstream

#[derive(Clone, Debug)]
struct Seen {
    /// The request line as the upstream received it.
    line: String,
    body: Vec<u8>,
}

impl Seen {
    fn target(&self) -> &str {
        self.line.split(' ').nth(1).unwrap_or_default()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

enum Reply {
    Json(Value),
    /// Server-sent events on a connection that closes after them. With a gate,
    /// nothing after the first event is written until the gate opens.
    Events(Vec<String>, Option<Receiver<()>>),
}

type Script = dyn Fn(&Seen) -> Reply + Send + Sync;

struct Mock {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Mock {
    fn start(script: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let script: Arc<Script> = Arc::new(script);
        let recorded = seen.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (seen, script) = (recorded.clone(), script.clone());
                thread::spawn(move || serve(stream, &seen, &*script));
            }
        });
        Self { addr, seen }
    }

    fn json() -> Self {
        Self::start(|_| Reply::Json(json!({"id": "mock", "ok": true})))
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn lines(&self) -> Vec<String> {
        self.seen().into_iter().map(|seen| seen.line).collect()
    }
}

fn serve(stream: TcpStream, seen: &Mutex<Vec<Seen>>, script: &Script) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    while let Some((line, headers)) = read_head(&mut reader) {
        let Some(body) = read_body(&mut reader, &headers, false) else {
            return;
        };
        let request = Seen { line, body };
        seen.lock().unwrap().push(request.clone());
        let mut write = |bytes: &[u8]| writer.write_all(bytes).and_then(|()| writer.flush());
        match script(&request) {
            Reply::Json(value) => {
                let body = serde_json::to_vec(&value).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                    body.len()
                );
                if write(head.as_bytes()).and_then(|()| write(&body)).is_err() {
                    return;
                }
            }
            Reply::Events(events, gate) => {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n";
                if write(head.as_bytes()).is_err() {
                    return;
                }
                for (i, event) in events.iter().enumerate() {
                    if write(event.as_bytes()).is_err() {
                        return;
                    }
                    if i == 0
                        && let Some(gate) = &gate
                    {
                        // Opens on a signal, or when the test drops its end.
                        let _ = gate.recv();
                    }
                }
                return;
            }
        }
    }
}

const RESPONSES_EVENTS: [&str; 3] = [
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n",
    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Fixed the orders service.\"}\n\n",
    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1200,\"output_tokens\":5}}}\n\n",
];

const CHAT_EVENTS: [&str; 2] = [
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"degraded\"}}]}\n\n",
    "data: [DONE]\n\n",
];

const GEMINI_EVENTS: [&str; 2] = [
    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Found \"}]}}]}\r\n\r\n",
    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ECONNREFUSED.\"}]},\"finishReason\":\"STOP\"}]}\r\n\r\n",
];

fn events(list: &[&str]) -> Vec<String> {
    list.iter().map(|event| (*event).to_owned()).collect()
}

// ---------------------------------------------------------------------------
// The client side: what a stub client was told, and requests sent as it would

struct Answer {
    status: u16,
    body: Vec<u8>,
}

/// The base URL a stub client received: the proxy's address and the path the
/// client puts before each request.
struct Base {
    addr: String,
    path: String,
}

impl Base {
    fn parse(url: &str) -> Self {
        let rest = url
            .strip_prefix("http://")
            .unwrap_or_else(|| panic!("not a proxy URL: {url}"));
        let at = rest.find('/').unwrap_or(rest.len());
        Self {
            addr: rest[..at].to_owned(),
            path: rest[at..].to_owned(),
        }
    }

    fn port(&self) -> u16 {
        let port = self.addr.strip_prefix("127.0.0.1:").unwrap();
        port.parse().unwrap()
    }

    /// Writes a request for `{base}{suffix}` as a client would and returns the
    /// connection, at the start of the response.
    fn open(&self, method: &str, suffix: &str, body: &[u8]) -> BufReader<TcpStream> {
        let mut stream = TcpStream::connect(&self.addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let head = format!(
            "{method} {}{suffix} HTTP/1.1\r\nhost: {}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            self.path,
            self.addr,
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        BufReader::new(stream)
    }

    fn send(&self, method: &str, suffix: &str, body: &[u8]) -> Answer {
        let mut reader = self.open(method, suffix, body);
        let (status, headers) = read_head(&mut reader).unwrap();
        let body = read_body(&mut reader, &headers, true).unwrap();
        Answer {
            status: status.split(' ').nth(1).unwrap().parse().unwrap(),
            body,
        }
    }

    fn post(&self, suffix: &str, body: &Value) -> Answer {
        self.send("POST", suffix, &serde_json::to_vec(body).unwrap())
    }
}

/// The variables a stub client records: what `wrap` sets, and what it must not.
const RECORDED: &str = "OPENAI_BASE_URL|GOOGLE_GEMINI_BASE_URL|ANTHROPIC_BASE_URL|JUSTLESS_PROXY|NO_PROXY|no_proxy|CLAUDE_CODE_[A-Z_]+";

/// A test folder: the project root, stub clients in `bin/`, the files they write
/// in `stub/`, and every home and state folder the run may use.
struct Project {
    dir: TempDir,
}

impl Project {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        for folder in [
            "bin",
            "stub",
            "home",
            "codex-home",
            "gemini-home",
            "state",
            "tmp",
            "empty",
        ] {
            fs::create_dir(dir.path().join(folder)).unwrap();
        }
        let project = Self { dir };
        for name in ["claude", "codex", "gemini"] {
            project.stub(name, 0);
        }
        project
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The archive folder as `wrap` prints it.
    fn state(&self) -> String {
        format!(
            "{}/.justless",
            self.root().canonicalize().unwrap().display()
        )
    }

    /// A stub client that writes each argument as `arg=VALUE`, then the variables
    /// `RECORDED` matches, to `stub/record`, waits for `stub/done` and exits with
    /// `status`. It sets its own `PATH` to reach `env`, `grep`, `mv` and `sleep`.
    fn stub(&self, name: &str, status: u8) {
        let stub = self.root().join("stub");
        let script = format!(
            "#!/bin/sh\nPATH=/usr/bin:/bin\nexport PATH\n\
             {{ for a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done; env | grep -E '^({RECORDED})='; }} > '{stub}/record.tmp'\n\
             mv '{stub}/record.tmp' '{stub}/record'\n\
             i=0\nwhile [ ! -e '{stub}/done' ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done\n\
             exit {status}\n",
            stub = stub.display()
        );
        executable(&self.root().join("bin").join(name), &script);
    }

    /// `justless --root ROOT ARGS` in an environment that holds only what these
    /// tests set: stub clients alone on `PATH`, homes and state in the folder.
    fn justless(&self, args: &[&str]) -> Command {
        let root = self.root();
        let mut command = Command::new(BIN);
        command
            .current_dir(root)
            .args(["--root", root.to_str().unwrap()])
            .args(args)
            .env_clear()
            .env("PATH", root.join("bin"))
            .env("HOME", root.join("home"))
            .env("CODEX_HOME", root.join("codex-home"))
            .env("GEMINI_CLI_HOME", root.join("gemini-home"))
            .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("TMPDIR", root.join("tmp"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn wrap(&self, args: &[&str]) -> Command {
        let mut command = self.justless(&["wrap"]);
        command.args(args);
        command
    }

    /// Starts a wrapped session and waits for its stub client to record what it
    /// was given.
    fn start(&self, command: &mut Command) -> Session {
        let stub = self.root().join("stub");
        let _ = fs::remove_file(stub.join("record"));
        let _ = fs::remove_file(stub.join("done"));
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let record = loop {
            if let Ok(record) = fs::read_to_string(stub.join("record")) {
                break record;
            }
            if let Some(status) = child.try_wait().unwrap() {
                let output = child.wait_with_output().unwrap();
                panic!(
                    "wrap exited with {status} before its client started:\n{}",
                    text(&output.stderr)
                );
            }
            assert!(Instant::now() < deadline, "the stub client never started");
            thread::sleep(Duration::from_millis(20));
        };
        let mut args = Vec::new();
        let mut env = BTreeMap::new();
        for line in record.lines() {
            if let Some(arg) = line.strip_prefix("arg=") {
                args.push(arg.to_owned());
            } else if let Some((name, value)) = line.split_once('=') {
                env.insert(name.to_owned(), value.to_owned());
            }
        }
        Session {
            child: Some(child),
            stub,
            args,
            env,
        }
    }

    /// A run that ends before any client starts.
    fn refused(&self, command: &mut Command) -> String {
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{}", text(&output.stderr));
        assert!(
            !self.root().join("stub/record").exists(),
            "a client started"
        );
        text(&output.stderr)
    }

    fn recall(&self, id: &str) -> Vec<u8> {
        let output = self.justless(&["recall", id]).output().unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        output.stdout
    }

    /// Every ledger record, in order.
    fn ledger(&self) -> Vec<Value> {
        let dir = self.root().join(".justless/proxy");
        let Ok(listing) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = listing
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with("requests-") && name.ends_with(".jsonl")
            })
            .collect();
        files.sort();
        files
            .iter()
            .flat_map(|file| {
                let text = fs::read_to_string(file).unwrap();
                text.lines()
                    .map(|line| serde_json::from_str::<Value>(line).unwrap())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn observations(&self) -> bool {
        self.root().join(".justless/observations").exists()
    }
}

/// A running `wrap` whose stub client waits for `finish`.
struct Session {
    child: Option<Child>,
    stub: PathBuf,
    /// Every argument the stub client got, in order.
    args: Vec<String>,
    /// The variables it recorded.
    env: BTreeMap<String, String>,
}

impl Session {
    fn base(&self, name: &str) -> Base {
        let url = self
            .env
            .get(name)
            .unwrap_or_else(|| panic!("{name} not set: {:?}", self.env));
        Base::parse(url)
    }

    /// Lets the stub client exit and returns what `wrap` printed.
    fn finish(mut self) -> Output {
        fs::write(self.stub.join("done"), "").unwrap();
        self.child.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::write(self.stub.join("done"), "");
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `wrap`'s standard error after a session that exited with `status`.
fn finished(session: Session, status: i32) -> String {
    let output = session.finish();
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(status), "{stderr}");
    stderr
}

// ---------------------------------------------------------------------------
// Fixtures

fn rows_json() -> String {
    let rows: Vec<Value> = (0..180)
        .map(|i| {
            json!({
                "id": i,
                "service": "orders-api",
                "region": "us-east-1",
                "environment": "production",
                "status": if i == 90 { "degraded" } else { "healthy" },
                "latency_ms": 14 + (i % 45),
                "version": "3.2.1"
            })
        })
        .collect();
    serde_json::to_string_pretty(&rows).unwrap()
}

fn service_log() -> String {
    let mut out = String::new();
    for i in 0..220 {
        if i == 115 {
            out.push_str("api-1 | 2026-11-25T10:01:55Z ERROR database connection refused host=pg-primary:5432 err=ECONNREFUSED\n");
        } else {
            out.push_str(&format!(
                "api-1 | 2026-11-25T10:{:02}:{:02}Z INFO GET /v1/healthz status=200 request_id=req-{i:05} latency={}ms\n",
                (i / 60) % 60,
                i % 60,
                4 + (i % 6)
            ));
        }
    }
    out
}

/// A Codex Responses request whose newest items are these calls' outputs.
fn responses_request(outputs: &[(&str, &str)]) -> Value {
    let mut input = vec![
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Fix the failing orders service."}]}),
        json!({"type": "reasoning", "id": "rs_01", "summary": [], "encrypted_content": "opaque-reasoning-01"}),
    ];
    for (id, _) in outputs {
        let arguments = format!("{{\"command\":[\"bash\",\"-lc\",\"inspect {id}\"]}}");
        input.push(json!({"type": "function_call", "call_id": id, "name": "shell", "arguments": arguments}));
    }
    for (id, output) in outputs {
        input.push(json!({"type": "function_call_output", "call_id": id, "output": output}));
    }
    json!({"model": "gpt-5.4", "instructions": "You are Codex.", "stream": true, "store": false, "input": input})
}

/// A Chat Completions request whose newest message is this call's output.
fn chat_request(id: &str, output: &str) -> Value {
    json!({"model": "gpt-4.1", "stream": true, "messages": [
        {"role": "system", "content": "You are a coding agent."},
        {"role": "user", "content": "Why is orders-api degraded?"},
        {"role": "assistant", "content": null, "tool_calls": [
            {"id": id, "type": "function", "function": {"name": "shell", "arguments": "{\"cmd\":\"curl -s localhost:8080/orders\"}"}}
        ]},
        {"role": "tool", "tool_call_id": id, "content": output}
    ]})
}

/// A Gemini CLI request whose newest turn is this function response.
fn gemini_request(output: &str) -> Value {
    json!({
        "systemInstruction": {"parts": [{"text": "You are a coding agent."}]},
        "tools": [{"functionDeclarations": [{"name": "run_shell_command", "description": "Run a shell command"}]}],
        "contents": [
            {"role": "user", "parts": [{"text": "Investigate orders-api."}]},
            {"role": "model", "parts": [{"functionCall": {"name": "run_shell_command", "args": {"command": "tail -n 220 api.log"}}}]},
            {"role": "user", "parts": [{"functionResponse": {"id": "run_shell_command-1764720000000-9f1c2b", "name": "run_shell_command", "response": {"output": output}}}]}
        ]
    })
}

/// The recall ID in a compacted result's last line.
fn recall_id(compacted: &str) -> String {
    let footer = compacted.lines().last().unwrap();
    let rest = footer
        .strip_prefix("[justless recall ")
        .unwrap_or_else(|| panic!("no recall footer: {footer:?}"));
    let id = rest.split(' ').next().unwrap();
    assert_eq!(id.len(), 64, "{footer}");
    id.to_owned()
}

/// Checks that `compacted` stands in for `original`, much smaller, and that
/// `recall` brings back every original byte.
#[track_caller]
fn restores(project: &Project, compacted: &str, original: &str) {
    assert!(
        compacted.len() * 4 < original.len(),
        "{} of {} bytes",
        compacted.len(),
        original.len()
    );
    assert_eq!(
        project.recall(&recall_id(compacted)),
        original.as_bytes(),
        "recall"
    );
}

/// Bytes as `wrap` prints them.
fn human(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

/// The bytes live-zone compaction saved over these ledger records.
fn saved(records: &[Value]) -> u64 {
    records
        .iter()
        .filter_map(|record| record["live_compacted"]["saved_bytes"].as_u64())
        .sum()
}

#[track_caller]
fn no_claude_terms(stderr: &str) {
    for word in ["Claude", "clear", "0 requests", "tokens not sent"] {
        lacks(stderr, word);
    }
}

// ---------------------------------------------------------------------------
// Launch, environment and arguments

#[test]
fn codex_gets_the_proxy_address_plus_the_upstream_path_and_every_later_argument() {
    let project = Project::new();
    project.stub("codex", 7);
    let mock = Mock::json();
    let upstream = format!("{}/v1", mock.url());
    let args = [
        "codex",
        "--",
        "exec",
        "--root",
        "x",
        "two words",
        "-c",
        "model=\"o3\"",
    ];
    let session = project.start(project.wrap(&args).env("OPENAI_BASE_URL", &upstream));
    // `--` and options Justless also has reach Codex unparsed.
    assert_eq!(session.args, &args[1..]);
    let base = session.base("OPENAI_BASE_URL");
    assert_eq!(base.path, "/v1");
    let port = base.port();
    let expected: BTreeMap<String, String> = [
        ("JUSTLESS_PROXY", "1".to_owned()),
        ("OPENAI_BASE_URL", format!("http://127.0.0.1:{port}/v1")),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect();
    // No Anthropic or Gemini variable, no Claude Code switch, no NO_PROXY without a
    // proxy to bypass.
    assert_eq!(session.env, expected);
    let small = json!({"model": "gpt-5.4", "input": "hi", "stream": false});
    assert_eq!(base.post("/responses", &small).status, 200);
    let models = base.send("GET", "/models?client_version=0.99.0", b"");
    assert_eq!(models.status, 200);
    assert_eq!(
        mock.lines(),
        [
            "POST /v1/responses HTTP/1.1",
            "GET /v1/models?client_version=0.99.0 HTTP/1.1"
        ]
    );
    let stderr = finished(session, 7);
    let state = project.state();
    has(
        &stderr,
        &format!(
            "justless: Codex → 127.0.0.1:{port}/v1 → {upstream} · live-zone compaction on · archive {state} · justless stats shows what changed\n"
        ),
    );
    // The model request counts; the model list is relayed but is not one.
    assert!(
        stderr.ends_with(&format!(
            "justless: 1 request · 0 newest tool results compacted in the live zone (0 B saved) · 0 originals archived in {state}\n"
        )),
        "{stderr}"
    );
    no_claude_terms(&stderr);
    let paths: Vec<Value> = project.ledger().iter().map(|r| r["path"].clone()).collect();
    assert_eq!(paths, ["responses", "other"]);
}

#[test]
fn claude_keeps_its_root_base_url_and_relays_below_the_upstream_path() {
    let project = Project::new();
    let mock = Mock::json();
    let upstream = format!("{}/anthropic", mock.url());
    let mut command = project.wrap(&["claude", "-p", "hi"]);
    let session = project.start(command.env("ANTHROPIC_BASE_URL", &upstream));
    assert_eq!(session.args, ["-p", "hi"]);
    let base = session.base("ANTHROPIC_BASE_URL");
    assert_eq!(base.path, "");
    let port = base.port();
    for (name, value) in [
        ("JUSTLESS_PROXY", "1"),
        ("CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING", "1"),
        ("CLAUDE_CODE_GATEWAY_HINT_HEADERS", "1"),
    ] {
        assert_eq!(
            session.env.get(name).map(String::as_str),
            Some(value),
            "{name}"
        );
    }
    assert!(!session.env.contains_key("OPENAI_BASE_URL"));
    let request = json!({"model": "claude-haiku-4-5", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]});
    assert_eq!(base.post("/v1/messages", &request).status, 200);
    assert_eq!(mock.lines(), ["POST /anthropic/v1/messages HTTP/1.1"]);
    let stderr = finished(session, 0);
    let state = project.state();
    has(
        &stderr,
        &format!(
            "justless: Claude Code → 127.0.0.1:{port} → {upstream} · old tool results cleared from 100K tokens · archive {state} · justless stats shows what changed\n"
        ),
    );
    has(
        &stderr,
        "justless: 1 request · 0 clears (0 on an expired cache) · 0 old tool results marked for clearing",
    );
}

#[test]
fn defaults_reach_the_provider_apis_and_loopback_skips_an_outbound_proxy() {
    // No request is sent in this test: its upstreams are the real APIs.
    let project = Project::new();
    let proxied = |command: &mut Command| {
        command
            .env("HTTPS_PROXY", "http://proxy.corp.example:3128")
            .env("NO_PROXY", "corp.example, .internal")
            .env("no_proxy", "localhost");
    };
    let hosts = "corp.example,.internal,localhost,127.0.0.1";

    // A blank OPENAI_BASE_URL counts as unset.
    let mut codex = project.wrap(&["codex"]);
    proxied(codex.env("OPENAI_BASE_URL", "  "));
    let session = project.start(&mut codex);
    let base = session.base("OPENAI_BASE_URL");
    assert_eq!(base.path, "/v1");
    let port = base.port();
    assert_eq!(session.env["NO_PROXY"], hosts);
    assert_eq!(session.env["no_proxy"], hosts);
    let stderr = finished(session, 0);
    has(
        &stderr,
        &format!("justless: Codex → 127.0.0.1:{port}/v1 → https://api.openai.com/v1 · "),
    );
    assert!(
        stderr.ends_with("justless: the proxy received no requests. A model provider set in config.toml or on the command line may route Codex elsewhere.\n"),
        "{stderr}"
    );

    let mut gemini = project.wrap(&["gemini", "--model", "gemini-2.5-pro"]);
    proxied(&mut gemini);
    let session = project.start(&mut gemini);
    assert_eq!(session.args, ["--model", "gemini-2.5-pro"]);
    let base = session.base("GOOGLE_GEMINI_BASE_URL");
    let port = base.port();
    assert_eq!(
        session.env["GOOGLE_GEMINI_BASE_URL"],
        format!("http://127.0.0.1:{port}")
    );
    assert_eq!(session.env["JUSTLESS_PROXY"], "1");
    assert_eq!(session.env["NO_PROXY"], hosts);
    assert!(!session.env.contains_key("OPENAI_BASE_URL"));
    assert!(!session.env.contains_key("ANTHROPIC_BASE_URL"));
    let stderr = finished(session, 0);
    has(
        &stderr,
        &format!(
            "justless: Gemini CLI → 127.0.0.1:{port} → https://generativelanguage.googleapis.com · live-zone compaction on · archive {} · ",
            project.state()
        ),
    );
    assert!(
        stderr.ends_with("justless: the proxy received no requests. Gemini CLI uses the proxy only with a Gemini API key; a Google sign-in, Vertex AI or Cloud Shell routes it elsewhere.\n"),
        "{stderr}"
    );
    no_claude_terms(&stderr);
}

// ---------------------------------------------------------------------------
// Upstream paths

#[test]
fn codex_request_lines_reach_every_upstream_shape_unchanged() {
    let project = Project::new();
    let mock = Mock::json();
    let url = mock.url();
    // (OPENAI_BASE_URL, --upstream, the path Codex's base URL keeps)
    let cases = [
        (format!("{url}/v1"), None, "/v1"),
        (format!("{url}/v1/"), None, "/v1"),
        (url.clone(), None, ""),
        // `--upstream` wins over the variable, which names a port nothing serves.
        (
            "http://127.0.0.1:9/v1".to_owned(),
            Some(format!("{url}/openai/v1")),
            "/openai/v1",
        ),
        (
            "http://127.0.0.1:9/v1".to_owned(),
            Some(format!("{url}/gateway/")),
            "/gateway",
        ),
    ];
    let small = json!({"model": "gpt-5.4", "input": "hi"});
    for (variable, flag, path) in cases {
        let mut command = match &flag {
            Some(upstream) => project.wrap(&["--upstream", upstream, "codex"]),
            None => project.wrap(&["codex"]),
        };
        let session = project.start(command.env("OPENAI_BASE_URL", &variable));
        let base = session.base("OPENAI_BASE_URL");
        assert_eq!(base.path, path, "{variable} {flag:?}");
        let before = mock.lines().len();
        assert_eq!(base.post("/responses", &small).status, 200);
        assert_eq!(base.post("/chat/completions", &small).status, 200);
        assert_eq!(
            base.send("GET", "/models?client_version=1", b"").status,
            200
        );
        assert_eq!(
            mock.lines()[before..],
            [
                format!("POST {path}/responses HTTP/1.1"),
                format!("POST {path}/chat/completions HTTP/1.1"),
                format!("GET {path}/models?client_version=1 HTTP/1.1"),
            ],
            "{variable} {flag:?}"
        );
        let stderr = finished(session, 0);
        let shown = format!("{url}{path}");
        has(
            &stderr,
            &format!(
                "justless: Codex → 127.0.0.1:{}{path} → {shown} · ",
                base.port()
            ),
        );
    }
    assert!(mock.lines().iter().all(|line| !line.contains("/v1/v1")));
    let paths: Vec<String> = project
        .ledger()
        .iter()
        .map(|record| record["path"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(paths, ["responses", "chat_completions", "other"].repeat(5));
}

#[test]
fn gemini_requests_keep_their_version_model_and_query_below_the_upstream_path() {
    let project = Project::new();
    let mock = Mock::json();
    let url = mock.url();
    let targets = [
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
        "/v1beta/models/gemini-2.5-flash:generateContent",
        "/v1beta/models/gemini-2.5-flash:countTokens",
    ];
    // (GOOGLE_GEMINI_BASE_URL, --upstream, the prefix the upstream sees)
    let cases = [
        (url.clone(), None, ""),
        (format!("{url}/"), None, ""),
        (
            "http://127.0.0.1:9".to_owned(),
            Some(format!("{url}/gemini-gw")),
            "/gemini-gw",
        ),
    ];
    let small = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
    for (variable, flag, prefix) in cases {
        let mut command = match &flag {
            Some(upstream) => project.wrap(&["--upstream", upstream, "gemini"]),
            None => project.wrap(&["gemini"]),
        };
        let session = project.start(command.env("GOOGLE_GEMINI_BASE_URL", &variable));
        let base = session.base("GOOGLE_GEMINI_BASE_URL");
        // Gemini CLI adds the API version itself, so its base URL has no path.
        assert_eq!(base.path, "", "{variable} {flag:?}");
        let before = mock.lines().len();
        for target in targets {
            assert_eq!(base.post(target, &small).status, 200, "{target}");
        }
        let expected: Vec<String> = targets
            .iter()
            .map(|target| format!("POST {prefix}{target} HTTP/1.1"))
            .collect();
        assert_eq!(mock.lines()[before..], expected, "{variable} {flag:?}");
        let stderr = finished(session, 0);
        has(
            &stderr,
            &format!(
                "justless: Gemini CLI → 127.0.0.1:{} → {url}{prefix} · ",
                base.port()
            ),
        );
    }
    let paths: Vec<String> = project
        .ledger()
        .iter()
        .map(|record| record["path"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(paths, ["gemini", "gemini", "other"].repeat(3));
}

// ---------------------------------------------------------------------------
// Live-zone compaction, archive and recall

#[test]
fn codex_compacts_newest_outputs_streams_replies_and_recall_restores_them() {
    let project = Project::new();
    let mock = Mock::start(|seen| {
        if seen.target().ends_with("/responses") {
            Reply::Events(events(&RESPONSES_EVENTS), None)
        } else if seen.target().ends_with("/chat/completions") {
            Reply::Events(events(&CHAT_EVENTS), None)
        } else {
            Reply::Json(json!({"ok": true}))
        }
    });
    let upstream = format!("{}/v1", mock.url());
    let session = project.start(project.wrap(&["codex"]).env("OPENAI_BASE_URL", &upstream));
    let base = session.base("OPENAI_BASE_URL");
    let (rows, log) = (rows_json(), service_log());

    // Responses: the trailing function_call_output items are the live zone.
    let request = responses_request(&[("call_rows", &rows), ("call_log", &log)]);
    let answer = base.post("/responses", &request);
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, RESPONSES_EVENTS.concat().as_bytes());
    let sent = mock.seen().pop().unwrap();
    assert_eq!(sent.target(), "/v1/responses");
    let sent = sent.json();
    for i in 0..4 {
        assert_eq!(sent["input"][i], request["input"][i], "item {i}");
    }
    for key in ["model", "instructions", "stream", "store"] {
        assert_eq!(sent[key], request[key], "{key}");
    }
    let outputs = [&rows, &log];
    for (i, original) in outputs.into_iter().enumerate() {
        let compacted = sent["input"][4 + i]["output"].as_str().unwrap();
        restores(&project, compacted, original);
    }
    has(sent["input"][5]["output"].as_str().unwrap(), "ECONNREFUSED");

    // Chat Completions: the trailing `tool` message.
    let request = chat_request("call_orders", &rows);
    let answer = base.post("/chat/completions", &request);
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, CHAT_EVENTS.concat().as_bytes());
    let sent = mock.seen().pop().unwrap();
    assert_eq!(sent.target(), "/v1/chat/completions");
    let sent = sent.json();
    for i in 0..3 {
        assert_eq!(sent["messages"][i], request["messages"][i], "message {i}");
    }
    restores(
        &project,
        sent["messages"][3]["content"].as_str().unwrap(),
        &rows,
    );

    // A body that is not JSON passes byte for byte.
    let malformed = b"{\"model\":\"gpt-5.4\",\"input\":[";
    assert_eq!(base.send("POST", "/responses", malformed).status, 200);
    assert_eq!(mock.seen().pop().unwrap().body, malformed);

    let stderr = finished(session, 0);
    let records = project.ledger();
    let summary: Vec<Value> = records
        .iter()
        .map(|r| {
            json!([
                r["path"],
                r["mode"],
                r["reason"],
                r["live_compacted"]["results"]
            ])
        })
        .collect();
    assert_eq!(
        summary,
        [
            json!(["responses", "compact", null, 2]),
            json!(["chat_completions", "compact", null, 1]),
            json!(["responses", "pass", "unparsed", null]),
        ]
    );
    assert!(
        stderr.ends_with(&format!(
            "justless: 3 requests · 3 newest tool results compacted in the live zone ({} saved) · 3 originals archived in {}\n",
            human(saved(&records)),
            project.state()
        )),
        "{stderr}"
    );
    no_claude_terms(&stderr);
    let stats = project.justless(&["stats", "--json"]).output().unwrap();
    let stats: Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert_eq!(stats["proxy"]["live_compacted"]["results"], 3);
}

#[test]
fn gemini_streams_events_as_they_arrive_and_compacts_function_responses() {
    let project = Project::new();
    let (open, gate) = mpsc::channel();
    let gate = Mutex::new(Some(gate));
    let mock = Mock::start(move |seen| {
        if seen.target().contains(":streamGenerateContent") {
            Reply::Events(events(&GEMINI_EVENTS), gate.lock().unwrap().take())
        } else {
            Reply::Json(
                json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}}]}),
            )
        }
    });
    let mut command = project.wrap(&["gemini"]);
    let session = project.start(command.env("GOOGLE_GEMINI_BASE_URL", mock.url()));
    let base = session.base("GOOGLE_GEMINI_BASE_URL");
    let (rows, log) = (rows_json(), service_log());

    // The first event arrives while the upstream still holds the rest back.
    let stream = "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse";
    let request = gemini_request(&log);
    let mut reader = base.open("POST", stream, &serde_json::to_vec(&request).unwrap());
    let (status, headers) = read_head(&mut reader).unwrap();
    assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    assert_eq!(header(&headers, "transfer-encoding"), Some("chunked"));
    let mut body = Vec::new();
    while !body.ends_with(GEMINI_EVENTS[0].as_bytes()) {
        body.extend(next_chunk(&mut reader).expect("the first event, before the rest"));
    }
    assert_eq!(body, GEMINI_EVENTS[0].as_bytes());
    open.send(()).unwrap();
    while let Some(chunk) = next_chunk(&mut reader) {
        body.extend(chunk);
    }
    assert_eq!(body, GEMINI_EVENTS.concat().as_bytes());
    let sent = mock.seen().pop().unwrap();
    assert_eq!(sent.target(), stream);
    let sent = sent.json();
    for key in ["systemInstruction", "tools"] {
        assert_eq!(sent[key], request[key], "{key}");
    }
    for i in 0..2 {
        assert_eq!(sent["contents"][i], request["contents"][i], "turn {i}");
    }
    let response = &sent["contents"][2]["parts"][0]["functionResponse"];
    assert_eq!(response["id"], "run_shell_command-1764720000000-9f1c2b");
    let compacted = response["response"]["output"].as_str().unwrap();
    restores(&project, compacted, &log);
    has(compacted, "ECONNREFUSED");

    // A body that is not JSON passes byte for byte; a large one is compacted.
    let generate = "/v1beta/models/gemini-2.5-flash:generateContent";
    assert_eq!(base.send("POST", generate, b"not json {").status, 200);
    assert_eq!(mock.seen().pop().unwrap().body, b"not json {");
    assert_eq!(base.post(generate, &gemini_request(&rows)).status, 200);
    let sent = mock.seen().pop().unwrap();
    assert_eq!(sent.target(), generate);
    let sent = sent.json();
    let compacted = sent["contents"][2]["parts"][0]["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap();
    restores(&project, compacted, &rows);

    let stderr = finished(session, 0);
    let records = project.ledger();
    let models: Vec<Value> = records
        .iter()
        .map(|r| json!([r["path"], r["model"], r["mode"]]))
        .collect();
    assert_eq!(
        models,
        [
            json!(["gemini", "gemini-2.5-pro", "compact"]),
            json!(["gemini", "gemini-2.5-flash", "pass"]),
            json!(["gemini", "gemini-2.5-flash", "compact"]),
        ]
    );
    assert!(
        stderr.ends_with(&format!(
            "justless: 3 requests · 2 newest tool results compacted in the live zone ({} saved) · 2 originals archived in {}\n",
            human(saved(&records)),
            project.state()
        )),
        "{stderr}"
    );
    no_claude_terms(&stderr);
}

#[test]
fn turning_compaction_or_the_archive_off_relays_bodies_unchanged() {
    let mock = Mock::json();
    let upstream = format!("{}/v1", mock.url());
    let rows = rows_json();

    let project = Project::new();
    let mut command = project.wrap(&["--no-compact-live", "codex"]);
    let session = project.start(command.env("OPENAI_BASE_URL", &upstream));
    let body = serde_json::to_vec(&responses_request(&[("call_rows", &rows)])).unwrap();
    assert_eq!(
        session
            .base("OPENAI_BASE_URL")
            .send("POST", "/responses", &body)
            .status,
        200
    );
    assert_eq!(mock.seen().pop().unwrap().body, body);
    let stderr = finished(session, 0);
    has(&stderr, " · live-zone compaction off · justless stats");
    lacks(&stderr, "archive");
    assert!(
        stderr.ends_with("justless: 1 request relayed unchanged\n"),
        "{stderr}"
    );
    assert!(!project.observations());
    assert_eq!(project.ledger()[0]["reason"], "compact-live-off");

    let project = Project::new();
    let mut command = project.wrap(&["--no-archive", "gemini"]);
    let session = project.start(command.env("GOOGLE_GEMINI_BASE_URL", mock.url()));
    let body = serde_json::to_vec(&gemini_request(&rows)).unwrap();
    let generate = "/v1beta/models/gemini-2.5-flash:generateContent";
    let base = session.base("GOOGLE_GEMINI_BASE_URL");
    assert_eq!(base.send("POST", generate, &body).status, 200);
    assert_eq!(mock.seen().pop().unwrap().body, body);
    let stderr = finished(session, 0);
    has(&stderr, " · live-zone compaction off · justless stats");
    assert!(
        stderr.ends_with("justless: 1 request relayed unchanged\n"),
        "{stderr}"
    );
    assert!(!project.observations());
    assert_eq!(project.ledger()[0]["reason"], "compact-live-off");

    // Asking for compaction without the archive it needs says why it is off.
    let project = Project::new();
    let mut command = project.wrap(&["--compact-live", "--no-archive", "codex"]);
    let session = project.start(command.env("OPENAI_BASE_URL", &upstream));
    has(
        &finished(session, 0),
        " · live-zone compaction off, because --no-archive is set · ",
    );

    // The later flag wins, and a flag beats JUSTLESS_PROXY_COMPACT_LIVE.
    for (flags, variable, on) in [
        (&[][..], Some("0"), false),
        (&["--compact-live"][..], Some("off"), true),
        (&["--compact-live", "--no-compact-live"][..], None, false),
        (&["--no-compact-live", "--compact-live"][..], None, true),
    ] {
        let project = Project::new();
        let mut command = project.wrap(&[flags, &["codex"]].concat());
        command.env("OPENAI_BASE_URL", &upstream);
        if let Some(value) = variable {
            command.env("JUSTLESS_PROXY_COMPACT_LIVE", value);
        }
        let stderr = finished(project.start(&mut command), 0);
        let expected = if on {
            " · live-zone compaction on · archive "
        } else {
            " · live-zone compaction off · "
        };
        has(&stderr, expected);
    }
}

// ---------------------------------------------------------------------------
// Refusals and warnings

#[test]
fn refuses_nested_sessions_vertex_code_assist_and_missing_or_unknown_clients() {
    let project = Project::new();
    for client in ["codex", "gemini"] {
        let mut command = project.wrap(&[client]);
        let stderr = project.refused(command.env("JUSTLESS_PROXY", "1"));
        has(
            &stderr,
            "this session already runs through a Justless proxy (JUSTLESS_PROXY is set)",
        );
    }
    for name in ["GOOGLE_GENAI_USE_VERTEXAI", "GOOGLE_GENAI_USE_GCA"] {
        let mut command = project.wrap(&["gemini"]);
        let stderr = project.refused(command.env(name, "true"));
        has(
            &stderr,
            &format!("wrap gemini needs the Gemini API, but {name} is set. Run gemini directly."),
        );
    }
    // A falsy value does not refuse.
    let mut command = project.wrap(&["gemini"]);
    command
        .env("GOOGLE_GENAI_USE_VERTEXAI", "false")
        .env("GOOGLE_GENAI_USE_GCA", "0")
        .env("GOOGLE_GEMINI_BASE_URL", "http://127.0.0.1:9");
    finished(project.start(&mut command), 0);
    let _ = fs::remove_file(project.root().join("stub/record"));

    // Missing clients: a PATH with nothing on it.
    for (client, label) in [("codex", "Codex"), ("gemini", "Gemini CLI")] {
        let mut command = project.wrap(&[client]);
        let stderr = project.refused(command.env("PATH", project.root().join("empty")));
        has(
            &stderr,
            &format!(
                "{client} is not on PATH. Install {label}, or point another client at `justless proxy`."
            ),
        );
    }
    let stderr = project.refused(&mut project.wrap(&["aider", "--yes"]));
    has(
        &stderr,
        "wrap launches Claude Code, Codex or Gemini CLI: justless wrap [OPTIONS] <claude|codex|gemini> [CLIENT_ARGS]... (not aider)",
    );
}

#[test]
fn codex_config_and_gemini_settings_that_route_around_the_proxy_are_named() {
    let project = Project::new();
    let root = project.root();
    let value = "https://example-resource.openai.azure.com/openai";
    fs::write(
        root.join("codex-home/config.toml"),
        format!("model_provider = \"azure\"\n\n[model_providers.azure]\nname = \"Azure\"\nbase_url = \"{value}\"\n"),
    )
    .unwrap();
    fs::create_dir(root.join(".codex")).unwrap();
    fs::write(
        root.join(".codex/config.toml"),
        "[profiles.local]\nmodel_provider = \"ollama\"\n",
    )
    .unwrap();
    project.stub("codex", 3);
    let mut command = project.wrap(&["codex"]);
    let session = project.start(command.env("OPENAI_BASE_URL", "http://127.0.0.1:9/v1"));
    // Warnings never stop the session.
    let stderr = finished(session, 3);
    let user = root.join("codex-home/config.toml");
    has(
        &stderr,
        &format!(
            "justless: {} sets model_provider and model_providers.azure.base_url; Codex may bypass the proxy.\n",
            user.display()
        ),
    );
    has(
        &stderr,
        "justless: .codex/config.toml sets profiles.local.model_provider; Codex may bypass the proxy.\n",
    );
    lacks(&stderr, value);
    lacks(&stderr, "ollama");

    // Without CODEX_HOME the user's file is ~/.codex/config.toml. OpenAI as the
    // provider, or a file that does not parse, warns of nothing.
    fs::write(root.join(".codex/config.toml"), "model_provider = [oops").unwrap();
    fs::create_dir(root.join("home/.codex")).unwrap();
    fs::write(
        root.join("home/.codex/config.toml"),
        "model_provider = \"oss\"\n",
    )
    .unwrap();
    let mut command = project.wrap(&["codex"]);
    command
        .env_remove("CODEX_HOME")
        .env("OPENAI_BASE_URL", "http://127.0.0.1:9/v1");
    let stderr = finished(project.start(&mut command), 3);
    has(
        &stderr,
        "justless: ~/.codex/config.toml sets model_provider; Codex may bypass the proxy.\n",
    );
    assert_eq!(stderr.matches("may bypass").count(), 1, "{stderr}");
    fs::write(
        root.join("home/.codex/config.toml"),
        "model = \"o3\"\nmodel_provider = \"openai\"\n",
    )
    .unwrap();
    let mut command = project.wrap(&["codex"]);
    command
        .env_remove("CODEX_HOME")
        .env("OPENAI_BASE_URL", "http://127.0.0.1:9/v1");
    lacks(&finished(project.start(&mut command), 3), "may bypass");

    // Gemini CLI: a Google sign-in in the user's settings; an API key in the
    // project's.
    fs::create_dir_all(root.join("gemini-home/.gemini")).unwrap();
    fs::write(
        root.join("gemini-home/.gemini/settings.json"),
        r#"{"security":{"auth":{"selectedType":"oauth-personal"}}}"#,
    )
    .unwrap();
    fs::create_dir(root.join(".gemini")).unwrap();
    fs::write(
        root.join(".gemini/settings.json"),
        r#"{"security":{"auth":{"selectedType":"gemini-api-key"}}}"#,
    )
    .unwrap();
    let mut command = project.wrap(&["gemini"]);
    let session = project.start(command.env("GOOGLE_GEMINI_BASE_URL", "http://127.0.0.1:9"));
    let stderr = finished(session, 0);
    let user = root.join("gemini-home/.gemini/settings.json");
    has(
        &stderr,
        &format!(
            "justless: {} sets security.auth.selectedType to a sign-in other than a Gemini API key; Gemini CLI may bypass the proxy.\n",
            user.display()
        ),
    );
    assert_eq!(stderr.matches("may bypass").count(), 1, "{stderr}");
    fs::write(
        root.join(".gemini/settings.json"),
        r#"{"selectedAuthType":"vertex-ai"}"#,
    )
    .unwrap();
    let mut command = project.wrap(&["gemini"]);
    command
        .env_remove("GEMINI_CLI_HOME")
        .env("GOOGLE_GEMINI_BASE_URL", "http://127.0.0.1:9");
    has(
        &finished(project.start(&mut command), 0),
        "justless: .gemini/settings.json sets selectedAuthType to a sign-in other than a Gemini API key; Gemini CLI may bypass the proxy.\n",
    );
}
