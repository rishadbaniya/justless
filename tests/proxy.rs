//! `justless proxy` and `justless wrap claude` against a local mock upstream that
//! records every request and streams server-sent events. No live API calls.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tempfile::{TempDir, tempdir};

const BIN: &str = env!("CARGO_BIN_EXE_justless");
const BETA: &str = "context-management-2025-06-27";
const PROXY_VARS: &str =
    "HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy ANTHROPIC_BASE_URL";

// ---------------------------------------------------------------------------
// HTTP helpers shared by the mock upstream and the test client

#[derive(Clone, Debug)]
struct Message {
    /// Request line or status line.
    first: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Message {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn headers_named(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn target(&self) -> &str {
        self.first.split(' ').nth(1).unwrap_or_default()
    }

    fn status(&self) -> u16 {
        self.first.split(' ').nth(1).unwrap().parse().unwrap()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

fn read_line(reader: &mut impl BufRead) -> Option<String> {
    let mut line = Vec::new();
    if reader.read_until(b'\n', &mut line).ok()? == 0 {
        return None;
    }
    Some(
        String::from_utf8_lossy(&line)
            .trim_end_matches(['\r', '\n'])
            .to_owned(),
    )
}

fn read_chunked(reader: &mut impl BufRead) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let size = read_line(reader).unwrap();
        let size = usize::from_str_radix(size.split(';').next().unwrap().trim(), 16).unwrap();
        if size == 0 {
            while !read_line(reader).unwrap().is_empty() {}
            return body;
        }
        let mut chunk = vec![0; size];
        reader.read_exact(&mut chunk).unwrap();
        body.extend_from_slice(&chunk);
        assert_eq!(read_line(reader).unwrap(), "");
    }
}

/// Reads a request or response. `bodiless` is for responses to HEAD.
fn read_message(reader: &mut impl BufRead, bodiless: bool) -> Option<Message> {
    let first = read_line(reader)?;
    let mut headers = Vec::new();
    loop {
        let line = read_line(reader)?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    let mut message = Message {
        first,
        headers,
        body: Vec::new(),
    };
    if bodiless {
        return Some(message);
    }
    if message
        .header("transfer-encoding")
        .is_some_and(|v| v.contains("chunked"))
    {
        message.body = read_chunked(reader);
    } else if let Some(length) = message.header("content-length") {
        message.body = vec![0; length.parse().unwrap()];
        reader.read_exact(&mut message.body).ok()?;
    } else if message.first.starts_with("HTTP/") {
        reader.read_to_end(&mut message.body).ok()?;
    }
    Some(message)
}

// ---------------------------------------------------------------------------
// Mock upstream

enum Reply {
    Json(u16, Value),
    Raw {
        status: u16,
        headers: Vec<(&'static str, String)>,
        body: Vec<u8>,
    },
    /// Server-sent events, close-delimited, written `piece` bytes at a time. With a
    /// gate, nothing after the first event is written until the gate opens.
    Events {
        events: Vec<String>,
        gate: Option<Receiver<()>>,
        piece: usize,
    },
    /// Server-sent events framed with `Transfer-Encoding: chunked` over keep-alive.
    /// With a gate, nothing after the first event is written until the gate opens.
    ChunkedEvents {
        events: Vec<String>,
        gate: Option<Receiver<()>>,
    },
}

type Script = Box<dyn FnMut(&Message) -> Reply + Send>;

struct Mock {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Message>>>,
}

impl Mock {
    fn start(script: impl FnMut(&Message) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let script: Arc<Mutex<Script>> = Arc::new(Mutex::new(Box::new(script)));
        let recorded = seen.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (seen, script) = (recorded.clone(), script.clone());
                thread::spawn(move || serve_mock(stream, &seen, &script));
            }
        });
        Self { addr, seen }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn seen(&self) -> Vec<Message> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve_mock(stream: TcpStream, seen: &Mutex<Vec<Message>>, script: &Mutex<Script>) {
    stream.set_nodelay(true).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    while let Some(request) = read_message(&mut reader, false) {
        seen.lock().unwrap().push(request.clone());
        let reply = (script.lock().unwrap())(&request);
        let head_request = request.first.starts_with("HEAD ");
        match reply {
            Reply::Json(status, value) => {
                let body = serde_json::to_vec(&value).unwrap();
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\nrequest-id: req_mock\r\ncontent-length: {}\r\n\r\n",
                    body.len()
                );
                writer.write_all(head.as_bytes()).unwrap();
                writer.write_all(&body).unwrap();
            }
            Reply::Raw {
                status,
                headers,
                body,
            } => {
                let mut head = format!("HTTP/1.1 {status} X\r\n");
                for (name, value) in headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str(&format!("content-length: {}\r\n\r\n", body.len()));
                writer.write_all(head.as_bytes()).unwrap();
                if !head_request {
                    writer.write_all(&body).unwrap();
                }
            }
            Reply::Events {
                events,
                gate,
                piece,
            } => {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n";
                writer.write_all(head.as_bytes()).unwrap();
                for (i, event) in events.iter().enumerate() {
                    for part in event.as_bytes().chunks(piece) {
                        if writer
                            .write_all(part)
                            .and_then(|()| writer.flush())
                            .is_err()
                        {
                            return;
                        }
                    }
                    if i == 0
                        && let Some(gate) = &gate
                    {
                        let _ = gate.recv_timeout(Duration::from_secs(10));
                    }
                }
                return;
            }
            Reply::ChunkedEvents { events, gate } => {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncache-control: no-cache\r\ntransfer-encoding: chunked\r\n\r\n";
                writer.write_all(head.as_bytes()).unwrap();
                writer.flush().unwrap();
                for (i, event) in events.iter().enumerate() {
                    let chunk = format!("{:x}\r\n{}\r\n", event.len(), event);
                    if writer
                        .write_all(chunk.as_bytes())
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        return;
                    }
                    if i == 0
                        && let Some(gate) = &gate
                    {
                        let _ = gate.recv_timeout(Duration::from_secs(10));
                    }
                }
                let _ = writer.write_all(b"0\r\n\r\n");
            }
        }
        writer.flush().unwrap();
    }
}

fn ok_json() -> Reply {
    Reply::Json(
        200,
        json!({"id":"msg_01","type":"message","role":"assistant","model":"claude-haiku-4-5","content":[{"type":"text","text":"ok"}],
            "usage":{"input_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":2}}),
    )
}

/// A realistic streamed reply, optionally reporting a tool-result clearing edit.
fn events(model: &str, cleared: Option<(u64, u64)>, cache_write: u64) -> Vec<String> {
    let mut delta = json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":20}});
    if let Some((uses, tokens)) = cleared {
        delta["context_management"] = json!({"applied_edits":[
            {"type":"clear_thinking_20251015","cleared_thinking_turns":1,"cleared_input_tokens":50},
            {"type":"clear_tool_uses_20250919","cleared_tool_uses":uses,"cleared_input_tokens":tokens}
        ]});
    }
    let start = json!({"type":"message_start","message":{"id":"msg_01","type":"message","role":"assistant","model":model,"content":[],"stop_reason":null,
        "usage":{"input_tokens":100,"cache_read_input_tokens":2000,"cache_creation_input_tokens":cache_write,"output_tokens":1}}});
    vec![
        format!("event: message_start\ndata: {start}\n\n"),
        "event: ping\ndata: {\"type\": \"ping\"}\n\n".into(),
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n".into(),
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Done.\"}}\n\n".into(),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".into(),
        format!("event: message_delta\ndata: {delta}\n\n"),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".into(),
    ]
}

fn stream(events: Vec<String>) -> Reply {
    Reply::Events {
        events,
        gate: None,
        piece: usize::MAX,
    }
}

// ---------------------------------------------------------------------------
// The proxy under test and a client for it

struct Proxy {
    child: Option<Child>,
    port: u16,
}

impl Proxy {
    /// Starts `justless proxy` with these space-separated flags.
    fn start(root: &Path, upstream: &str, flags: &str) -> Self {
        let mut command = Command::new(BIN);
        command
            .current_dir(root)
            .args(["--root", root.to_str().unwrap(), "proxy", "--port", "0"])
            .args(["--upstream", upstream])
            .args(words(flags))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for name in words(PROXY_VARS) {
            command.env_remove(name);
        }
        let mut child = command.spawn().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let Some(first) = read_line(&mut stdout) else {
            let output = child.wait_with_output().unwrap();
            panic!("proxy failed: {}", String::from_utf8_lossy(&output.stderr));
        };
        let port = first
            .strip_prefix("justless proxy on 127.0.0.1:")
            .and_then(|rest| rest.split(' ').next())
            .unwrap()
            .parse()
            .unwrap();
        // Keep reading so the banner never blocks on a full pipe.
        thread::spawn(move || {
            let mut rest = String::new();
            let _ = stdout.read_to_string(&mut rest);
        });
        Self {
            child: Some(child),
            port,
        }
    }

    /// Stops the proxy with SIGTERM, which drains and flushes before exiting.
    fn stop(mut self) -> Output {
        let child = self.child.take().unwrap();
        // SAFETY: signalling a child process this test started.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        output
    }

    fn send(&self, method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]) -> Message {
        send(self.port, method, target, headers, body)
    }

    fn post(&self, headers: &[(&str, &str)], body: &Value) -> Message {
        let mut all = vec![
            ("content-type", "application/json"),
            ("x-api-key", "sk-ant-test"),
        ];
        all.extend_from_slice(headers);
        let body = serde_json::to_vec(body).unwrap();
        self.send("POST", "/v1/messages", &all, &body)
    }

    fn count_tokens(&self, body: &Value) {
        let mut count = body.clone();
        count.as_object_mut().unwrap().remove("stream");
        let json = [("content-type", "application/json")];
        let count = serde_json::to_vec(&count).unwrap();
        self.send("POST", "/v1/messages/count_tokens", &json, &count);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn request_bytes(method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut head =
        format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn connect(port: u16, timeout: u64) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let timeout = Duration::from_secs(timeout);
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream
}

fn send(port: u16, method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]) -> Message {
    let mut stream = connect(port, 20);
    let request = request_bytes(method, target, headers, body);
    stream.write_all(&request).unwrap();
    read_message(&mut BufReader::new(stream), method == "HEAD").unwrap()
}

// ---------------------------------------------------------------------------
// Fixtures

const TOOLS: [(&str, &str); 3] = [
    ("Read", "file_path"),
    ("Bash", "command"),
    ("Grep", "pattern"),
];

fn tool_input(i: usize) -> Value {
    let (_, field) = TOOLS[i % 3];
    let mut input = Map::new();
    input.insert(field.into(), json!(format!("src/module_{i}.rs")));
    Value::Object(input)
}

fn tool_output(size: usize) -> String {
    let line = "test result line from the tool\n";
    line.repeat(size / line.len() + 1)[..size].to_owned()
}

/// The serialized size of a result's content, as the proxy counts it.
fn result_bytes(size: usize) -> u64 {
    serde_json::to_vec(&json!(tool_output(size))).unwrap().len() as u64
}

/// A Claude Code style conversation with one tool call per result size.
fn conversation(model: &str, results: &[usize]) -> Value {
    let mut messages = vec![json!({"role":"user","content":"Fix the failing test in src/lib.rs"})];
    for (i, &size) in results.iter().enumerate() {
        let id = format!("toolu_{i:02}");
        messages.push(json!({"role":"assistant","content":[
            {"type":"text","text":format!("Step {i}.")},
            {"type":"tool_use","id":id,"name":TOOLS[i % 3].0,"input":tool_input(i)}
        ]}));
        messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":tool_output(size)}]}));
    }
    json!({"model":model,"max_tokens":4096,"stream":true,
        "system":[{"type":"text","text":"You are a coding agent.","cache_control":{"type":"ephemeral"}}],
        "tools":[{"name":"Read","description":"Read a file","input_schema":{"type":"object"}}],
        "messages":messages})
}

/// Four large results the proxy can clear, then two small recent ones.
const SIZES: [usize; 6] = [2000, 2000, 2000, 2000, 40, 40];

/// `SIZES` followed by `more`.
fn grown(more: &[usize]) -> Vec<usize> {
    [&SIZES[..], more].concat()
}

/// The clearing edit the proxy appended, if any.
fn our_edit(body: &Value) -> Option<Value> {
    body["context_management"]["edits"]
        .as_array()?
        .iter()
        .find(|e| e["type"] == "clear_tool_uses_20250919")
        .cloned()
}

fn trigger_keep(edit: &Value) -> (u64, u64) {
    (
        edit["trigger"]["value"].as_u64().unwrap(),
        edit["keep"]["value"].as_u64().unwrap(),
    )
}

fn ledger(root: &Path) -> Vec<Value> {
    let Ok(listing) = fs::read_dir(root.join(".justless/proxy")) else {
        return Vec::new();
    };
    let requests = |p: &PathBuf| {
        p.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("requests-")
    };
    let mut files: Vec<PathBuf> = listing
        .map(|e| e.unwrap().path())
        .filter(requests)
        .collect();
    files.sort();
    let lines: Vec<String> = files
        .iter()
        .map(|f| fs::read_to_string(f).unwrap())
        .collect();
    let records = lines.iter().flat_map(|text| text.lines());
    records
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// One field of every ledger record, in order.
fn column(root: &Path, key: &str) -> Vec<Value> {
    ledger(root).iter().map(|r| r[key].clone()).collect()
}

/// These space-separated fields of `value`.
fn fields(value: &Value, keys: &str) -> Vec<Value> {
    words(keys).iter().map(|key| value[key].clone()).collect()
}

fn words(text: &str) -> Vec<&str> {
    text.split_whitespace().collect()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[track_caller]
fn contains(text: &str, needle: &str) {
    assert!(text.contains(needle), "{needle:?} not in:\n{text}");
}

fn justless(root: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(root)
        .args(["--root", root.to_str().unwrap()])
        .args(args)
        .output()
        .unwrap()
}

fn stats(root: &Path) -> Value {
    serde_json::from_slice(&justless(root, &["stats", "--json"]).stdout).unwrap()
}

const CLEARING: &str = "--floor 1000 --clear-at-least 100 --keep 2 --cold-after 0 --payback 1000";

fn session(
    script: impl FnMut(&Message) -> Reply + Send + 'static,
    flags: &str,
) -> (TempDir, Mock, Proxy) {
    let dir = tempdir().unwrap();
    let mock = Mock::start(script);
    let proxy = Proxy::start(dir.path(), &mock.url(), flags);
    (dir, mock, proxy)
}

// ---------------------------------------------------------------------------
// Relaying

#[test]
fn relays_unplanned_request_byte_for_byte() {
    let reply_body =
        br#"{"id":"msg_01","type":"message","usage":{"input_tokens":5,"output_tokens":2}}"#;
    let reply = move |_: &Message| Reply::Raw {
        status: 201,
        headers: vec![
            ("content-type", "application/json".into()),
            ("request-id", "req_011CVabc".into()),
            ("anthropic-ratelimit-tokens-remaining", "123".into()),
        ],
        body: reply_body.to_vec(),
    };
    let (dir, mock, proxy) = session(reply, "");
    // Below the default 100K floor, so nothing is added. Pretty-printed with odd
    // spacing: the upstream must see these exact bytes.
    let body = serde_json::to_string_pretty(&conversation("claude-opus-5-5", &[300; 3]))
        .unwrap()
        .replace("\"role\": ", "\"role\" :   ");
    let headers = [
        ("Content-Type", "application/json"),
        ("X-Api-Key", "sk-ant-test"),
        ("anthropic-version", "2023-06-01"),
        (
            "anthropic-beta",
            "oauth-2025-04-20, interleaved-thinking-2025-05-14",
        ),
        ("Accept-Encoding", "identity"),
        ("X-Custom", "Value  with  spaces"),
        ("x-claude-code-session-id", "4f0c-session"),
    ];
    let response = proxy.send("POST", "/v1/messages?beta=true", &headers, body.as_bytes());
    assert_eq!(response.status(), 201);
    assert_eq!(response.header("request-id"), Some("req_011CVabc"));
    let remaining = response.header("anthropic-ratelimit-tokens-remaining");
    assert_eq!(remaining, Some("123"));
    assert_eq!(response.body, reply_body);
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    let forwarded = &seen[0];
    assert_eq!(forwarded.first, "POST /v1/messages?beta=true HTTP/1.1");
    assert_eq!(forwarded.body, body.as_bytes());
    for (name, value) in headers {
        assert_eq!(forwarded.headers_named(name), [value], "{name}");
    }
    for added in ["user-agent", "accept", "connection"] {
        let headers = &forwarded.headers;
        assert!(forwarded.header(added).is_none(), "{added}: {headers:?}");
    }
    let length = body.len().to_string();
    assert_eq!(forwarded.header("content-length"), Some(length.as_str()));
    proxy.stop();
    let records = ledger(dir.path());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["reason"], "below-floor");
    assert_eq!(records[0]["session"], "4f0c-session");
}

#[test]
fn streams_sse_without_buffering() {
    let (gate_tx, gate_rx) = mpsc::channel();
    let gate = Arc::new(Mutex::new(Some(gate_rx)));
    let (_dir, _mock, proxy) = session(
        move |_| Reply::Events {
            events: events("claude-opus-5-5", None, 0),
            gate: gate.lock().unwrap().take(),
            piece: usize::MAX,
        },
        "",
    );
    let mut stream = connect(proxy.port, 5);
    let body = serde_json::to_vec(&conversation("claude-opus-5-5", &[100])).unwrap();
    let json = [("content-type", "application/json")];
    let request = request_bytes("POST", "/v1/messages", &json, &body);
    stream.write_all(&request).unwrap();
    let started = Instant::now();
    let mut received = Vec::new();
    let mut buffer = [0; 4096];
    while !text(&received).contains("message_start") {
        let read = stream.read(&mut buffer).expect("first event within 5 s");
        assert!(read > 0, "closed before the first event");
        received.extend_from_slice(&buffer[..read]);
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    let head = text(&received);
    contains(&head, "transfer-encoding: chunked");
    assert!(!head.contains("message_stop"));
    gate_tx.send(()).unwrap();
    stream.read_to_end(&mut received).unwrap();
    let all = text(&received);
    contains(&all, "event: ping");
    contains(&all, "message_stop");
    assert!(all.ends_with("0\r\n\r\n"));
}

#[test]
fn observer_handles_split_events() {
    let (dir, _mock, proxy) = session(
        |_| Reply::Events {
            events: events("claude-opus-5-5", Some((7, 4321)), 555),
            gate: None,
            piece: 1,
        },
        "",
    );
    let response = proxy.post(&[], &conversation("claude-opus-5-5", &[100]));
    let expected = events("claude-opus-5-5", Some((7, 4321)), 555).concat();
    assert_eq!(text(&response.body), expected);
    proxy.stop();
    let record = &ledger(dir.path())[0];
    assert_eq!(record["observed"], true);
    let keys = "input cache_read cache_write output api_cleared_uses api_cleared_tokens";
    assert_eq!(fields(record, keys), [100, 2000, 555, 20, 7, 4321]);
}

#[test]
fn accepts_chunked_bodies_and_expect_continue() {
    let (_dir, mock, proxy) = session(|_| ok_json(), "");
    let body = serde_json::to_vec(&conversation("claude-opus-5-5", &[200; 2])).unwrap();
    let mut stream = connect(proxy.port, 10);
    stream
        .write_all(b"POST /v1/messages HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    assert_eq!(read_line(&mut reader).unwrap(), "HTTP/1.1 100 Continue");
    assert_eq!(read_line(&mut reader).unwrap(), "");
    for part in body.chunks(333) {
        let size = format!("{:x}\r\n", part.len());
        stream.write_all(size.as_bytes()).unwrap();
        stream.write_all(part).unwrap();
        stream.write_all(b"\r\n").unwrap();
    }
    stream.write_all(b"0\r\n\r\n").unwrap();
    let response = read_message(&mut reader, false).unwrap();
    assert_eq!(response.status(), 200);
    let forwarded = &mock.seen()[0];
    assert_eq!(forwarded.body, body);
    assert!(forwarded.header("expect").is_none());
    assert!(forwarded.header("transfer-encoding").is_none());
}

#[test]
fn a_body_cut_short_is_never_forwarded() {
    let (_dir, mock, proxy) = session(|_| ok_json(), CLEARING);
    let body = serde_json::to_vec(&conversation("claude-opus-5-5", &[40])).unwrap();
    let mut stream = connect(proxy.port, 20);
    let head = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&body[..60]).unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let response = read_message(&mut BufReader::new(stream), false).unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(response.header("connection"), Some("close"));
    let error = response.json();
    contains(
        error["error"]["message"].as_str().unwrap(),
        "incomplete request body",
    );
    // A later complete request still goes through.
    proxy.send("GET", "/v1/models", &[], b"");
    let targets: Vec<String> = mock.seen().iter().map(|m| m.target().to_owned()).collect();
    assert_eq!(targets, ["/v1/models"]);
}

#[test]
fn bodies_over_64_mib_keep_their_content_length() {
    let (_dir, mock, proxy) = session(|_| ok_json(), CLEARING);
    let size = 64 * 1024 * 1024 + 1234;
    let body: Vec<u8> = (0..size).map(|i| b"abcdefghij"[i % 10]).collect();
    let octets = [("content-type", "application/octet-stream")];
    let response = proxy.send("POST", "/v1/files", &octets, &body);
    assert_eq!(response.status(), 200);
    let seen = mock.seen();
    let forwarded = seen.last().unwrap();
    let length = size.to_string();
    assert_eq!(forwarded.header("content-length"), Some(length.as_str()));
    assert!(forwarded.header("transfer-encoding").is_none());
    let digest = Sha256::digest(&forwarded.body);
    assert_eq!(digest, Sha256::digest(&body), "body changed");
}

#[test]
fn passthrough_paths_and_invalid_bodies() {
    let (dir, mock, proxy) = session(
        |request| match request.first.split(' ').next().unwrap() {
            "HEAD" => Reply::Raw {
                status: 200,
                headers: vec![("x-hello", "1".into())],
                body: b"hello, client".to_vec(),
            },
            _ => ok_json(),
        },
        CLEARING,
    );
    let head = proxy.send("HEAD", "/api/hello", &[("x-api-key", "k")], b"");
    assert_eq!(head.status(), 200);
    assert_eq!(head.header("content-length"), Some("13"));
    assert_eq!(head.header("x-hello"), Some("1"));
    let models = proxy.send("GET", "/v1/models?x=1", &[("x-api-key", "k")], b"");
    assert_eq!(models.status(), 200);
    let params = conversation("claude-haiku-4-5", &[2000; 6]);
    let batch = json!({"requests":[{"custom_id":"a","params":params}]});
    let batch = serde_json::to_vec(&batch).unwrap();
    proxy.send("POST", "/v1/messages/batches", &[], &batch);
    proxy.send("POST", "/v1/messages", &[], b"not json {");
    let duplicate = br#"{"model":"claude-haiku-4-5","messages":[],"model":"claude-opus-5-5"}"#;
    proxy.send("POST", "/v1/messages", &[], duplicate);
    let large = serde_json::to_vec(&conversation("claude-haiku-4-5", &[2000; 6])).unwrap();
    let browser = [
        ("origin", "https://example.com"),
        ("content-type", "application/json"),
    ];
    proxy.send("POST", "/v1/messages", &browser, &large);
    let seen = mock.seen();
    let targets: Vec<&str> = seen.iter().map(Message::target).collect();
    let messages = "/v1/messages";
    let expected = ["/api/hello", "/v1/models?x=1", "/v1/messages/batches"];
    assert_eq!(targets, [&expected[..], &[messages; 3]].concat());
    assert_eq!(seen[2].body, batch);
    assert_eq!(seen[3].body, b"not json {");
    assert_eq!(seen[4].body, duplicate);
    assert_eq!(seen[5].body, large);
    assert!(seen.iter().all(|m| m.header("anthropic-beta").is_none()));
    proxy.stop();
    assert!(!dir.path().join(".justless/tool-uses").exists());
    let reasons = "other-path other-path other-path unparsed unparsed browser-origin";
    assert_eq!(column(dir.path(), "reason"), words(reasons));
}

#[test]
fn upstream_prefix_and_unreachable() {
    let dir = tempdir().unwrap();
    let mock = Mock::start(|_| ok_json());
    let proxy = Proxy::start(dir.path(), &format!("{}/gw/", mock.url()), "");
    let response = proxy.send("POST", "/v1/messages?beta=true", &[], b"{}");
    assert_eq!(response.status(), 200);
    assert_eq!(mock.seen()[0].target(), "/gw/v1/messages?beta=true");
    drop(proxy);
    // An upstream that closes every connection unanswered. It stays bound, so no
    // other test can take its port.
    let closing = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = closing.local_addr().unwrap();
    thread::spawn(move || {
        for stream in closing.incoming() {
            drop(stream);
        }
    });
    let proxy = Proxy::start(dir.path(), &format!("http://{dead}"), "");
    let response = proxy.send("POST", "/v1/messages", &[], b"{}");
    assert_eq!(response.status(), 502);
    let error = response.json();
    assert_eq!(error["type"], "error");
    assert_eq!(error["error"]["type"], "api_error");
    let message = error["error"]["message"].as_str().unwrap();
    let unreachable = format!("justless proxy could not reach http://{dead}");
    assert!(message.starts_with(&unreachable), "{message}");
    proxy.stop();
    // A proxy never forwards to itself, whether or not the port is free.
    let port = dead.port();
    let itself = format!("proxy --port {port} --upstream http://localhost:{port}");
    let refused = justless(dir.path(), &words(&itself));
    assert_eq!(refused.status.code(), Some(2));
    contains(&text(&refused.stderr), "is this proxy");
    // The upstream URL is printed and logged, so credentials in it are refused.
    let upstream = "https://user:SECRET3@gateway.example/v1";
    let secret = justless(dir.path(), &["proxy", "--upstream", upstream]);
    assert_eq!(secret.status.code(), Some(2));
    let stderr = text(&secret.stderr);
    assert!(stderr.contains("cannot contain credentials") && !stderr.contains("SECRET3"));
}

// ---------------------------------------------------------------------------
// Clearing

#[test]
fn adds_clear_tool_uses_with_stable_boundary() {
    let reply = |_: &Message| stream(events("claude-haiku-4-5", None, 0));
    let (dir, mock, proxy) = session(reply, CLEARING);
    let headers = [("anthropic-beta", "oauth-2025-04-20")];
    let mut sizes = SIZES.to_vec();
    let mut expected = vec![];
    for (step, added) in [vec![], vec![40], vec![40], vec![40, 2000, 2000, 2000]]
        .into_iter()
        .enumerate()
    {
        sizes.extend(added);
        let body = conversation("claude-haiku-4-5", &sizes);
        let bytes = serde_json::to_vec(&body).unwrap();
        let response = proxy.post(&headers, &body);
        assert_eq!(response.status(), 200);
        let forwarded = mock.seen().pop().unwrap();
        // Every byte the client sent is kept; the edit is inserted before the end.
        let end = bytes.len() - 1;
        assert_eq!(forwarded.body[..end], bytes[..end], "step {step}");
        let sent = forwarded.json();
        for key in ["system", "tools", "messages", "model"] {
            assert_eq!(sent[key], body[key]);
        }
        assert_eq!(
            sent["context_management"]["edits"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let edit = our_edit(&sent).unwrap();
        let clear_at_least = json!({"type":"input_tokens","value":100});
        assert_eq!(edit["clear_at_least"], clear_at_least);
        assert!(edit.get("exclude_tools").is_none() && edit.get("clear_tool_inputs").is_none());
        let beta = forwarded.headers_named("anthropic-beta");
        assert_eq!(beta, [format!("oauth-2025-04-20,{BETA}")]);
        let uses = sizes.len() as u64;
        let (trigger, keep) = trigger_keep(&edit);
        assert_eq!(trigger, uses - 3);
        expected.push(uses - keep);
    }
    // The boundary stays at 4 while small results arrive, then moves once.
    assert_eq!(expected, [4, 4, 4, 10]);
    proxy.stop();
    let records = ledger(dir.path());
    let moves = column(dir.path(), "move");
    assert_eq!(
        moves,
        [json!("payback"), Value::Null, Value::Null, json!("payback")]
    );
    assert!(records.iter().all(|r| r["mode"] == "cleared"));
    // Between moves, the edit is still sent and the ledger says why the
    // boundary held.
    let held = json!("below-clear-at-least");
    let reasons = [Value::Null, held.clone(), held, Value::Null];
    assert_eq!(column(dir.path(), "reason"), reasons);
    assert_eq!(records[0]["newly_cleared"]["results"], 4);
    assert_eq!(records[0]["newly_cleared"]["bytes"], 4 * result_bytes(2000));
}

#[test]
fn appends_after_client_clear_thinking() {
    let (_dir, mock, proxy) = session(|_| ok_json(), CLEARING);
    let mut body = conversation("claude-haiku-4-5", &SIZES);
    let thinking = json!({"type":"clear_thinking_20251015","keep":"all"});
    body["context_management"] = json!({"edits":[thinking]});
    let beta = format!("interleaved-thinking-2025-05-14, {BETA}");
    proxy.post(&[("anthropic-beta", &beta)], &body);
    let forwarded = &mock.seen()[0];
    let edits = forwarded.json()["context_management"]["edits"].clone();
    assert_eq!(edits[0], thinking);
    assert_eq!(edits[1]["type"], "clear_tool_uses_20250919");
    assert_eq!(forwarded.headers_named("anthropic-beta"), [beta]);
}

#[test]
fn leaves_client_managed_conversations_alone() {
    let (dir, mock, proxy) = session(|_| ok_json(), CLEARING);
    let mut body = conversation("claude-haiku-4-5", &SIZES);
    body["context_management"] = json!({"edits":[{"type":"clear_tool_uses_20250919","keep":{"type":"tool_uses","value":12}}]});
    proxy.post(&[], &body);
    let later = conversation("claude-haiku-4-5", &grown(&[2000, 2000]));
    proxy.post(&[], &later);
    let seen = mock.seen();
    assert_eq!(seen[0].body, serde_json::to_vec(&body).unwrap());
    assert_eq!(seen[1].body, serde_json::to_vec(&later).unwrap());
    assert!(seen.iter().all(|m| m.header("anthropic-beta").is_none()));
    proxy.stop();
    let records = ledger(dir.path());
    let client = |r: &Value| r["mode"] == "client" && r["reason"] == "client-managed";
    assert!(records.iter().all(client));
    assert_eq!(column(dir.path(), "client_managed_new"), [true, false]);
    assert_eq!(
        stats(dir.path())["proxy"]["client_managed_conversations"],
        1
    );
}

#[test]
fn no_clear_and_no_archive_only_relay_and_record() {
    let flags = format!("{CLEARING} --no-clear --no-archive");
    let (dir, mock, proxy) = session(|_| ok_json(), &flags);
    let body = conversation("claude-haiku-4-5", &SIZES);
    assert_eq!(proxy.post(&[], &body).status(), 200);
    assert_eq!(mock.seen()[0].body, serde_json::to_vec(&body).unwrap());
    proxy.stop();
    assert!(!dir.path().join(".justless/tool-uses").exists());
    let records = ledger(dir.path());
    assert_eq!(
        fields(&records[0], "mode reason archived"),
        [json!("pass"), json!("no-clear"), json!(0)]
    );
}

#[test]
fn passes_threads_compaction_and_other_models_unchanged() {
    let (dir, mock, proxy) = session(|_| ok_json(), CLEARING);
    let mut thread = conversation("claude-haiku-4-5", &SIZES);
    thread["thread"] = json!({"id":"thr_01"});
    let mut compaction = conversation("claude-haiku-4-5", &SIZES);
    compaction["compaction"] = json!({"trigger":{"type":"input_tokens","value":150000}});
    let bodies = [
        thread,
        compaction,
        conversation("claude-3-7-sonnet-20250219", &SIZES),
        conversation("gpt-5.5", &SIZES),
        conversation("claude-haiku-4-5", &[]),
    ];
    for body in &bodies {
        assert_eq!(proxy.post(&[], body).status(), 200);
    }
    for (forwarded, body) in mock.seen().iter().zip(&bodies) {
        assert_eq!(forwarded.body, serde_json::to_vec(body).unwrap());
        assert!(forwarded.header("anthropic-beta").is_none());
    }
    proxy.stop();
    let reasons = "thread compaction-param not-claude not-claude no-tool-uses";
    assert_eq!(column(dir.path(), "reason"), words(reasons));
}

#[test]
fn cold_cache_move() {
    let flags = "--floor 1000 --clear-at-least 100 --keep 2 --cold-after 1 --payback 0";
    let (dir, mock, proxy) = session(|_| ok_json(), flags);
    let sizes = [2000; 6];
    proxy.post(&[], &conversation("claude-haiku-4-5", &sizes));
    assert!(our_edit(&mock.seen()[0].json()).is_none());
    thread::sleep(Duration::from_millis(1200));
    let grown = [&sizes[..], &[40]].concat();
    proxy.post(&[], &conversation("claude-haiku-4-5", &grown));
    let edit = our_edit(&mock.seen()[1].json()).unwrap();
    assert_eq!(trigger_keep(&edit), (4, 2));
    proxy.stop();
    let records = ledger(dir.path());
    // A first sighting counts as warm, and warm moves are off.
    assert_eq!(records[0]["reason"], "below-payback");
    assert_eq!(records[1]["move"], "cold");
    assert_eq!(records[1]["boundary"], 5);
}

#[test]
fn a_model_switch_never_rewrites_another_models_warm_cache() {
    let flags = "--floor 1000 --clear-at-least 100 --keep 2 --payback 0";
    let (dir, mock, proxy) = session(|_| ok_json(), flags);
    let mut sizes = vec![2000; 6];
    for model in ["claude-opus-5-5", "claude-haiku-4-5", "claude-opus-5-5"] {
        proxy.post(&[], &conversation(model, &sizes));
        sizes.push(2000);
    }
    assert!(mock.seen().iter().all(|m| our_edit(&m.json()).is_none()));
    proxy.stop();
    assert_eq!(column(dir.path(), "reason"), ["below-payback"; 3]);
}

#[test]
fn a_token_count_first_does_not_change_the_decision() {
    let flags = "--floor 1000 --clear-at-least 100 --keep 2 --cold-after 1 --payback 0";
    let body = conversation("claude-opus-5-5", &[2000; 8]);
    let mut decisions = Vec::new();
    for count_first in [false, true] {
        let (dir, mock, proxy) = session(|_| ok_json(), flags);
        if count_first {
            proxy.count_tokens(&body);
            thread::sleep(Duration::from_millis(1200));
        }
        proxy.post(&[], &body);
        let forwarded = mock.seen().pop().unwrap();
        assert!(our_edit(&forwarded.json()).is_none(), "{count_first}");
        proxy.stop();
        let last = ledger(dir.path()).pop().unwrap();
        decisions.push(fields(&last, "reason move"));
    }
    assert_eq!(decisions[0], decisions[1]);
    assert_eq!(decisions[0], [json!("below-payback"), Value::Null]);
}

#[test]
fn compaction_and_forks_keep_the_boundary() {
    let (dir, mock, proxy) = session(|_| ok_json(), CLEARING);
    let class = |name| ("x-claude-code-request-class", name);
    proxy.post(&[class("main")], &conversation("claude-haiku-4-5", &SIZES));
    let body = conversation("claude-haiku-4-5", &grown(&[2000; 5]));
    proxy.post(&[class("compaction")], &body);
    let fork = ("x-claude-code-agent-type", "fork");
    proxy.post(&[class("main"), fork], &body);
    proxy.count_tokens(&body);
    proxy.post(&[class("main")], &body);
    let keeps: Vec<(u64, u64)> = mock
        .seen()
        .iter()
        .map(|m| trigger_keep(&our_edit(&m.json()).unwrap()))
        .collect();
    // Boundary 4 until the main conversation moves it to 11 - 2 = 9.
    assert_eq!(keeps, [(3, 2), (8, 7), (8, 7), (8, 7), (8, 2)]);
    proxy.stop();
    let roles = "mover read-only read-only read-only mover";
    assert_eq!(column(dir.path(), "role"), words(roles));
}

#[test]
fn state_survives_restart() {
    let dir = tempdir().unwrap();
    let mock = Mock::start(|_| ok_json());
    let proxy = Proxy::start(dir.path(), &mock.url(), CLEARING);
    proxy.post(&[], &conversation("claude-haiku-4-5", &SIZES));
    proxy.stop();
    let state = fs::read(dir.path().join(".justless/proxy/conversations.json")).unwrap();
    let state: Value = serde_json::from_slice(&state).unwrap();
    let boundaries = &state["conversations"]["toolu_00"]["boundaries"];
    assert_eq!(boundaries, &json!(["toolu_03"]));
    let proxy = Proxy::start(dir.path(), &mock.url(), CLEARING);
    proxy.post(&[], &conversation("claude-haiku-4-5", &grown(&[40])));
    let edit = our_edit(&mock.seen()[1].json()).unwrap();
    assert_eq!(trigger_keep(&edit), (4, 3));
    proxy.stop();
    let records = ledger(dir.path());
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["move"], Value::Null);
    assert_eq!(records[1]["boundary"], 4);
}

/// The proxy retries without its edit only when the API refuses that edit; any
/// other 400 reaches the client as it was, with no retry.
#[test]
fn falls_back_only_when_the_edit_is_rejected() {
    let (dir, mock, proxy) = session(
        |request| {
            if text(&request.body).contains("clear_tool_uses_20250919") {
                Reply::Json(
                    400,
                    json!({"type":"error","error":{"type":"invalid_request_error",
                    "message":"claude-x-1 does not support the 'clear_tool_uses_20250919' context management strategy"}}),
                )
            } else {
                ok_json()
            }
        },
        CLEARING,
    );
    let body = conversation("claude-x-1", &SIZES);
    let response = proxy.post(&[], &body);
    assert_eq!(response.status(), 200);
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    assert!(our_edit(&seen[0].json()).is_some());
    assert_eq!(seen[1].body, serde_json::to_vec(&body).unwrap());
    assert!(seen[1].header("anthropic-beta").is_none());
    proxy.post(&[], &conversation("claude-x-1", &grown(&[2000])));
    let seen = mock.seen();
    assert_eq!(seen.len(), 3);
    assert!(our_edit(&seen[2].json()).is_none());
    proxy.stop();
    assert_eq!(column(dir.path(), "mode"), ["fallback", "refused"]);
    let log = fs::read_to_string(dir.path().join(".justless/proxy/proxy.log")).unwrap();
    contains(&log, "fallback: claude-x-1 answered 400");

    let error = json!({"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 1000001 tokens > 1000000 maximum"}});
    let reply = error.clone();
    let (_dir, mock, proxy) = session(move |_| Reply::Json(400, reply.clone()), CLEARING);
    let response = proxy.post(&[], &conversation("claude-haiku-4-5", &SIZES));
    assert_eq!(response.status(), 400);
    assert_eq!(response.body, serde_json::to_vec(&error).unwrap());
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert!(our_edit(&seen[0].json()).is_some());
}

// ---------------------------------------------------------------------------
// Archive, recall and stats

fn results_request(results: Vec<(String, Value, bool)>) -> Value {
    let mut messages = vec![json!({"role":"user","content":"go"})];
    for (i, (id, content, is_error)) in results.into_iter().enumerate() {
        let (name, input) = match i % 3 {
            0 => (
                "Bash",
                json!({"command":format!("cargo test --locked -p crate{i}"),"description":"Run tests"}),
            ),
            1 => ("Read", json!({"file_path":format!("src/capture_{i}.rs")})),
            _ => ("Screenshot", json!({})),
        };
        messages.push(json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":name,"input":input}]}));
        let mut result = json!({"type":"tool_result","tool_use_id":id,"content":content});
        if is_error {
            result["is_error"] = json!(true);
        }
        messages.push(json!({"role":"user","content":[result]}));
    }
    json!({"model":"claude-opus-5-5","max_tokens":1024,"messages":messages})
}

/// `justless recall` with these space-separated arguments.
fn recall(root: &Path, args: &str) -> Output {
    justless(root, &words(&format!("recall {args}")))
}

#[test]
fn archives_only_accepted_requests_and_recalls_exactly() {
    let mut calls = 0;
    let (dir, _mock, proxy) = session(
        move |_| {
            calls += 1;
            if calls == 1 {
                Reply::Json(
                    401,
                    json!({"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}),
                )
            } else {
                ok_json()
            }
        },
        "",
    );
    let output = "exact \u{1f980} output\r\n  with spacing\n".repeat(50);
    let blocks =
        json!([{"type":"text","text":"first block"},{"type":"text","text":"second block"}]);
    let image = json!([{"type":"text","text":"screen:"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo".repeat(100)}}]);
    let failed = json!("error: test failed");
    let first = vec![
        ("toolu_01Bash".to_string(), json!(output), false),
        ("toolu_02Read".to_string(), blocks.clone(), false),
        ("toolu_03Shot".to_string(), image.clone(), false),
        ("toolu_04Bash".to_string(), failed, true),
    ];
    let status = |results| proxy.post(&[], &results_request(results)).status();
    assert_eq!(status(first.clone()), 401);
    assert_eq!(status(first.clone()), 200);
    thread::sleep(Duration::from_millis(20));
    let mut second = first.clone();
    second[0].1 = json!("changed later by the client");
    second.push(("toolu_05Read".to_string(), json!("newest result"), false));
    status(second);
    proxy.stop();
    let root = dir.path();
    assert_eq!(column(root, "archived"), [0, 4, 1]);
    let index = root.join(".justless/tool-uses");
    let digest = format!("{:x}", Sha256::digest(b"toolu_01Bash"));
    assert!(index.join(format!("{digest}.json")).is_file());
    // The first copy wins, byte for byte.
    let recalled = recall(root, "--tool-use toolu_01Bash");
    assert!(recalled.status.success());
    assert_eq!(recalled.stdout, output.as_bytes());
    let json = |output: Output| serde_json::from_slice::<Value>(&output.stdout).unwrap();
    assert_eq!(json(recall(root, "--tool-use toolu_02Read --json")), blocks);
    let read = recall(root, "--tool-use toolu_02Read").stdout;
    assert_eq!(read, b"first block\nsecond block");
    let shot = text(&recall(root, "--tool-use toolu_03Shot").stdout);
    assert_eq!(shot, "screen:\n[image/png · 1.1 KB base64 · use --json]");
    assert_eq!(json(recall(root, "--tool-use toolu_03Shot --json")), image);
    // Listing: newest first, full IDs, filter and limit.
    let list = text(&recall(root, "--list").stdout);
    let lines: Vec<&str> = list.lines().collect();
    let newest = "toolu_05Read  Read  src/capture_4.rs  15 B  ";
    assert!(lines[0].starts_with(newest), "{list}");
    contains(&list, "toolu_04Bash  Bash  cargo test --locked -p crate3  ");
    let error = |l: &&str| l.starts_with("toolu_04Bash") && l.ends_with("  error");
    assert!(lines.iter().any(error), "{list}");
    let footer = "5 archived tool results. Print one with `justless recall --tool-use ID`.";
    assert_eq!(lines.last().unwrap(), &footer);
    let cargo = text(&recall(root, "--list CARGO --limit 1").stdout);
    let rows: Vec<&str> = cargo.lines().collect();
    assert_eq!(rows.len(), 2, "{cargo}");
    contains(rows[0], "Bash  cargo test --locked -p crate");
    assert_eq!(
        rows[1],
        "2 of 5 archived tool results match \"CARGO\", newest 1 shown. Print one with `justless recall --tool-use ID`."
    );
    // Invalid and unknown IDs.
    for args in [
        "--tool-use ../x",
        "--tool-use toolu_missing",
        "--list x --json",
        "",
        "toolu_missing",
        "../x",
        "toolu_01Bash --json --grep x",
    ] {
        assert_eq!(recall(root, args).status.code(), Some(2), "{args}");
    }
    let unknown = text(&recall(root, "--tool-use toolu_missing").stderr);
    let hint =
        "justless: no archived tool result for toolu_missing; try `justless recall --list TEXT`\n";
    assert_eq!(unknown, hint);
    contains(
        &text(&recall(root, "toolu_missing").stderr),
        "recall --list TEXT",
    );
    // The positional form reaches the proxy's archive too, with the same text.
    let positional = recall(root, "toolu_01Bash");
    assert!(positional.status.success());
    assert_eq!(positional.stdout, output.as_bytes());
    // A line range is exact bytes; --grep prints numbered matching lines.
    let range = recall(root, "toolu_01Bash --from 2 --to 3").stdout;
    assert_eq!(range, b"  with spacing\nexact \xf0\x9f\xa6\x80 output\r\n");
    let grep = text(&recall(root, "--tool-use toolu_01Bash --grep spacing --limit 2").stdout);
    assert_eq!(
        grep,
        "2:   with spacing\n4:   with spacing\n[2 of 50 matching lines shown; --limit 50 shows all]\n"
    );
    let none = recall(root, "toolu_01Bash --grep absent").stdout;
    assert_eq!(none, b"No line matches \"absent\".\n");
    // MCP clients reach the same archive through the recall tool.
    let mut mcp = Command::new(BIN)
        .args(["mcp", "--root", root.to_str().unwrap()])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        let mut stdin = mcp.stdin.take().unwrap();
        for line in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"recall","arguments":{"id":"toolu_02Read"}}}),
        ] {
            writeln!(stdin, "{line}").unwrap();
        }
    }
    let output = text(&mcp.wait_with_output().unwrap().stdout);
    let reply: Value = output
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|message| message["id"] == 2)
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let content = &reply["result"]["content"][0]["text"];
    assert_eq!(content, "first block\nsecond block");
}

#[test]
fn list_matches_patterns_and_read_ranges() {
    let (dir, _mock, proxy) = session(|_| ok_json(), "");
    let calls = json!([
        ["toolu_g1", "Grep", {"pattern":"parse_trade","path":"/repo/src","glob":"*.rs"}],
        ["toolu_g2", "Glob", {"pattern":"**/*_test.rs","path":"/repo"}],
        ["toolu_r1", "Read", {"file_path":"/repo/src/lib.rs","offset":1,"limit":50}],
        ["toolu_r2", "Read", {"file_path":"/repo/src/lib.rs","offset":900}],
        ["toolu_w1", "WebSearch", {"query":"rust floor_char_boundary"}]
    ]);
    let mut messages = vec![json!({"role":"user","content":"go"})];
    for call in calls.as_array().unwrap() {
        let (id, name, input) = (&call[0], &call[1], &call[2]);
        messages.push(json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":name,"input":input}]}));
        messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"result"}]}));
    }
    let body = json!({"model":"claude-opus-5-5","max_tokens":1024,"messages":messages});
    assert_eq!(proxy.post(&[], &body).status(), 200);
    proxy.stop();
    let list = |pattern: &str| text(&recall(dir.path(), &format!("--list {pattern}")).stdout);
    for (pattern, row) in [
        ("parse_trade", "toolu_g1  Grep  parse_trade in /repo/src  "),
        ("_test", "toolu_g2  Glob  **/*_test.rs in /repo  "),
        ("lib.rs", "toolu_r1  Read  /repo/src/lib.rs:1+50  "),
        ("lib.rs", "toolu_r2  Read  /repo/src/lib.rs:900  "),
        (
            "floor_char",
            "toolu_w1  WebSearch  rust floor_char_boundary  ",
        ),
    ] {
        contains(&list(pattern), row);
    }
    // TEXT also matches the rest of the input, such as a Grep glob.
    let by_glob = list("*.rs\"");
    assert!(by_glob.starts_with("toolu_g1  "), "{by_glob}");
}

#[test]
fn records_stats_from_api_usage() {
    let mut replies = vec![
        // The move: the API clears all four calls the proxy planned.
        stream(events("claude-haiku-4-5", Some((4, 2010)), 1500)),
        // The API clears a different number of calls: a mismatch.
        stream(events("claude-haiku-4-5", Some((3, 1500)), 0)),
        Reply::Raw {
            status: 200,
            headers: vec![
                ("content-type", "application/json".into()),
                ("content-encoding", "gzip".into()),
            ],
            body: vec![0x1f, 0x8b, 0, 0],
        },
    ]
    .into_iter();
    let (dir, _mock, proxy) = session(move |_| replies.next().unwrap_or_else(ok_json), CLEARING);
    proxy.post(&[], &conversation("claude-haiku-4-5", &SIZES));
    // The next call repeats cleared call 0 (same tool and input, new ID).
    let mut repeat = conversation("claude-haiku-4-5", &SIZES);
    let messages = repeat["messages"].as_array_mut().unwrap();
    messages.push(json!({"role":"assistant","content":[{"type":"tool_use","id":"toolu_again","name":"Read","input":tool_input(0)}]}));
    messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_again","content":"x"}]}));
    proxy.post(&[], &repeat);
    proxy.post(&[], &repeat);
    proxy.stop();
    let root = dir.path();
    let records = ledger(root);
    let first = fields(&records[0], "move rewrite_api mismatch");
    assert_eq!(first, [json!("payback"), json!(1500), json!(false)]);
    assert_eq!(
        fields(&records[1], "mismatch repeats"),
        [json!(true), json!(1)]
    );
    assert_eq!(records[2]["observed"], false);
    let full = recall(root, "--tool-use toolu_00");
    let part = recall(root, "toolu_01 --from 1 --to 1");
    assert!(full.status.success() && part.status.success());
    let recalled = (full.stdout.len() + part.stdout.len()) as u64;
    assert!(recalled > 0);
    let report = stats(root);
    let proxy_stats = &report["proxy"];
    let cleared = 4 * result_bytes(2000);
    for (key, expected) in [
        ("requests", json!(3)),
        ("cleared_requests", json!(3)),
        ("moves", json!({"cold":0,"payback":1})),
        ("recalled_bytes", json!(recalled)),
        ("net_cleared_bytes", json!(cleared as i64 - recalled as i64)),
        ("warm_rewrite_tokens", json!(1500)),
        ("tokens_not_sent", json!(2010 + 1500)),
        ("mismatches", json!(1)),
        ("repeats", json!(1)),
        ("unobserved", json!(1)),
        ("archived_results", json!(7)),
        ("token_estimate", json!("UTF-8 bytes / 4")),
    ] {
        assert_eq!(proxy_stats[key], expected, "{key}");
    }
    let newly = &proxy_stats["newly_cleared"];
    let expected = [
        json!(4),
        json!(cleared),
        json!(4 * result_bytes(2000).div_ceil(4)),
    ];
    assert_eq!(fields(newly, "results bytes est_tokens"), expected);
    assert_eq!(proxy_stats["usage"]["cache_write"], 1500);
    let summary = text(&justless(root, &["stats"]).stdout);
    for line in [
        "No captured runs yet",
        "Request boundary (justless proxy), last 7 day(s)",
        "3 requests · clearing requested on 3 · 0 conversations left to Claude Code's own clearing · 0 refusals",
        "4 old tool results marked for clearing (8.1 KB, about 2.07K tokens estimated) in 1 clear: 1 on a warm cache (1.5K tokens written to cache on that request, reported by the API)",
        "3.51K input tokens not sent to the model",
        "1 read repeated a cleared call with no file change in between",
        "7 tool results archived",
    ] {
        contains(&summary, line);
    }
    let empty = tempdir().unwrap();
    assert_eq!(stats(empty.path())["proxy"], Value::Null);
}

#[test]
fn never_persists_credentials() {
    let (dir, _mock, proxy) = session(
        |_| stream(events("claude-haiku-4-5", Some((4, 2000)), 10)),
        CLEARING,
    );
    let headers = [
        ("x-api-key", "sk-ant-test-SECRET1"),
        ("authorization", "Bearer SECRET2"),
        ("x-claude-code-session-id", "s1"),
    ];
    let body = conversation("claude-haiku-4-5", &SIZES);
    assert_eq!(proxy.post(&headers, &body).status(), 200);
    proxy.stop();
    fn walk(path: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, files);
            } else {
                files.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(&dir.path().join(".justless"), &mut files);
    assert!(files.iter().any(|f| f.ends_with("proxy/proxy.log")));
    assert!(files.len() > 5, "{files:?}");
    for file in files {
        let text = text(&fs::read(&file).unwrap());
        let leaked = text.contains("SECRET1") || text.contains("SECRET2");
        assert!(!leaked, "{}", file.display());
    }
}

#[test]
fn concurrent_streams() {
    let gates: Arc<Mutex<Vec<Receiver<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let mut senders = Vec::new();
    for _ in 0..2 {
        let (tx, rx) = mpsc::channel();
        senders.push(tx);
        gates.lock().unwrap().push(rx);
    }
    let shared = gates.clone();
    let (_dir, _mock, proxy) = session(
        move |_| Reply::Events {
            events: events("claude-opus-5-5", None, 0),
            gate: shared.lock().unwrap().pop(),
            piece: 64,
        },
        "",
    );
    let port = proxy.port;
    let clients: Vec<_> = (0..2)
        .map(|_| {
            thread::spawn(move || {
                let body = serde_json::to_vec(&conversation("claude-opus-5-5", &[50])).unwrap();
                let json = [("content-type", "application/json")];
                send(port, "POST", "/v1/messages", &json, &body)
            })
        })
        .collect();
    thread::sleep(Duration::from_millis(300));
    for tx in senders {
        tx.send(()).unwrap();
    }
    for client in clients {
        let response = client.join().unwrap();
        let expected = events("claude-opus-5-5", None, 0).concat();
        assert_eq!(text(&response.body), expected);
    }
}

#[test]
fn verbose_lines_name_the_decision_without_values() {
    let (_dir, _mock, proxy) = session(
        |_| stream(events("claude-haiku-4-5", Some((4, 2010)), 1500)),
        &format!("{CLEARING} --verbose"),
    );
    let headers = [
        ("x-api-key", "sk-ant-test-SECRET1"),
        ("x-claude-code-request-class", "main"),
    ];
    proxy.post(&headers, &conversation("claude-haiku-4-5", &SIZES));
    let stderr = text(&proxy.stop().stderr);
    let decision = "200 messages claude-haiku-4-5 main · 6 uses · cleared 4 (moved, warm, C/M ";
    assert!(stderr.starts_with(decision), "{stderr}");
    contains(&stderr, "API cleared 4 calls, 2,010 tokens");
    assert!(!stderr.contains("SECRET1"));
}

// ---------------------------------------------------------------------------
// wrap claude

fn fake_claude(dir: &Path, script: &str) -> PathBuf {
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let path = bin.join("claude");
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn wrap_command(root: &Path, bin: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .current_dir(root)
        .args(["--root", root.to_str().unwrap(), "wrap"])
        .args(args)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", root.join("home"));
    for name in [
        "CLAUDE_CONFIG_DIR",
        "JUSTLESS_PROXY",
        "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
        "CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING",
        "CLAUDE_CODE_GATEWAY_HINT_HEADERS",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_USE_MANTLE",
        "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    ] {
        command.env_remove(name);
    }
    for name in words(PROXY_VARS) {
        command.env_remove(name);
    }
    command
}

/// A fake `claude` that writes each argument as `arg=VALUE`, then the environment
/// variables `pattern` matches, to `root/record`, and exits with `status`.
fn recording_claude(root: &Path, pattern: &str, status: u8) -> (PathBuf, PathBuf) {
    let record = root.join("record");
    let script = format!(
        "{{ for a in \"$@\"; do printf 'arg=%s\\n' \"$a\"; done; env | grep -E '{pattern}'; }} > '{}'\nexit {status}",
        record.display()
    );
    (fake_claude(root, &script), record)
}

fn recorded_args(record: &str) -> Vec<&str> {
    record
        .lines()
        .filter_map(|l| l.strip_prefix("arg="))
        .collect()
}

#[test]
fn wrap_launches_claude_with_proxy_env() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let pattern = "^(ANTHROPIC_BASE_URL|JUSTLESS_PROXY|CLAUDE_CODE_)";
    let (bin, record) = recording_claude(root, pattern, 7);
    let mock = Mock::start(|_| ok_json());
    fs::create_dir(root.join(".claude")).unwrap();
    let settings = r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example"}}"#;
    fs::write(root.join(".claude/settings.json"), settings).unwrap();
    let args = [
        "--keep", "5", "claude", "--resume", "abc", "-p", "x y", "--help",
    ];
    let output = wrap_command(root, &bin, &args)
        .env("ANTHROPIC_BASE_URL", mock.url())
        .env("CLAUDE_CODE_GATEWAY_HINT_HEADERS", "0")
        .output()
        .unwrap();
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(7), "{stderr}");
    let recorded = fs::read_to_string(&record).unwrap();
    let expected = ["--resume", "abc", "-p", "x y", "--help"];
    assert_eq!(recorded_args(&recorded), expected);
    let env: Vec<&str> = recorded
        .lines()
        .filter(|l| !l.starts_with("arg="))
        .collect();
    let base = env
        .iter()
        .find_map(|l| l.strip_prefix("ANTHROPIC_BASE_URL="))
        .unwrap();
    let port = base.strip_prefix("http://127.0.0.1:").unwrap();
    let numeric = !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    assert!(numeric, "{base}");
    assert!(env.contains(&"JUSTLESS_PROXY=1"));
    assert!(env.contains(&"CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING=1"));
    // An inherited value is kept.
    assert!(env.contains(&"CLAUDE_CODE_GATEWAY_HINT_HEADERS=0"));
    let canonical = root.canonicalize().unwrap();
    contains(
        &stderr,
        ".claude/settings.json sets ANTHROPIC_BASE_URL; Claude Code may bypass the proxy.",
    );
    let banner = format!(
        " → {} · old tool results cleared from 100K tokens · archive {}/.justless · justless stats shows what changed",
        mock.url(),
        canonical.display()
    );
    contains(&stderr, "justless: Claude Code → 127.0.0.1:");
    contains(&stderr, &banner);
    contains(&stderr, "justless: the proxy received no requests.");
}

#[test]
fn wrap_passes_every_later_argument_and_exempts_loopback_from_proxies() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let (bin, record) = recording_claude(root, "^(NO_PROXY|no_proxy)=", 0);
    let mock = Mock::start(|_| ok_json());
    let recorded = |args: &str, proxied: bool| {
        let args = words(args);
        let mut command = wrap_command(root, &bin, &args);
        command
            .env("ANTHROPIC_BASE_URL", mock.url())
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        if proxied {
            command
                .env("HTTPS_PROXY", "http://proxy.corp.example:3128")
                .env("NO_PROXY", "corp.example, .internal")
                .env("no_proxy", "localhost");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        fs::read_to_string(&record).unwrap()
    };
    // `--` and options Justless also has reach Claude Code unparsed.
    let plain = recorded("claude -- -p hi --root x", false);
    assert_eq!(recorded_args(&plain), ["--", "-p", "hi", "--root", "x"]);
    assert!(!plain.contains("NO_PROXY"), "{plain}");
    let proxied = recorded("--keep 4 claude --root x", true);
    assert_eq!(recorded_args(&proxied), ["--root", "x"]);
    let hosts = "corp.example,.internal,localhost,127.0.0.1";
    contains(&proxied, &format!("NO_PROXY={hosts}\n"));
    contains(&proxied, &format!("no_proxy={hosts}\n"));
    let other = wrap_command(root, &bin, &["aider"]).output().unwrap();
    assert_eq!(other.status.code(), Some(2));
    contains(&text(&other.stderr), "wrap launches Claude Code");
}

#[test]
fn wrap_relays_requests_and_summarizes_them() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let body = root.join("body.json");
    let request = conversation("claude-haiku-4-5", &SIZES);
    fs::write(&body, serde_json::to_vec(&request).unwrap()).unwrap();
    // The fake Claude Code sends one request through the proxy with curl, which
    // also exercises `Expect: 100-continue` for a large body.
    if Command::new("curl").arg("--version").output().is_err() {
        eprintln!("skipped: curl is not on PATH");
        return;
    }
    let curl = Command::new("sh")
        .args(["-c", "command -v curl"])
        .output()
        .unwrap();
    let bin = fake_claude(
        root,
        &format!(
            "'{}' -s -o /dev/null -H 'content-type: application/json' --data-binary @'{}' \"$ANTHROPIC_BASE_URL/v1/messages\"",
            text(&curl.stdout).trim(),
            body.display()
        ),
    );
    let mock = Mock::start(|_| stream(events("claude-haiku-4-5", Some((4, 2010)), 1500)));
    let flags = format!("{CLEARING} claude");
    let output = wrap_command(root, &bin, &words(&flags))
        .env("ANTHROPIC_BASE_URL", mock.url())
        .output()
        .unwrap();
    let stderr = text(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let canonical = root.canonicalize().unwrap();
    let summary = format!(
        "justless: 1 request · 1 clear (0 on an expired cache) · 4 old tool results marked for clearing · 2.01K input tokens not sent to the model · 6 tool results archived in {}/.justless\n",
        canonical.display()
    );
    assert!(stderr.ends_with(&summary), "{stderr}");
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert!(our_edit(&seen[0].json()).is_some());
}

#[test]
fn wrap_survives_sigint_until_child_exits() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let ready = root.join("ready");
    let interrupted = root.join("interrupted");
    let bin = fake_claude(
        root,
        &format!(
            "trap 'echo yes > \"{}\"' INT\n: > '{}'\ni=0\nwhile [ $i -lt 30 ] && [ ! -e '{}' ]; do sleep 0.1; i=$((i+1)); done\nsleep 0.3\nexit 0",
            interrupted.display(),
            ready.display(),
            interrupted.display()
        ),
    );
    let mut command = wrap_command(root, &bin, &["claude"]);
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "fake claude never started");
        thread::sleep(Duration::from_millis(20));
    }
    // Let the wrapper ignore terminal signals, then interrupt the whole group the
    // way a terminal does.
    thread::sleep(Duration::from_millis(200));
    // SAFETY: signalling the process group this test created.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    let output = child.wait_with_output().unwrap();
    assert!(interrupted.exists(), "the child did not see SIGINT");
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    contains(&stderr, "the proxy received no requests");
}

#[test]
fn wrap_refuses_unsupported_setups() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let marker = root.join("ran");
    let bin = fake_claude(root, &format!(": > '{}'", marker.display()));
    let wrap = |name: &str, value: &str| {
        let command = &mut wrap_command(root, &bin, &["claude"]);
        command.env(name, value).output().unwrap()
    };
    for (name, message) in [
        (
            "CLAUDE_CODE_USE_BEDROCK",
            "wrap needs the Claude API, but CLAUDE_CODE_USE_BEDROCK is set. Run claude directly.",
        ),
        ("JUSTLESS_PROXY", "already runs through a Justless proxy"),
    ] {
        let output = wrap(name, "1");
        assert_eq!(output.status.code(), Some(2), "{name}");
        contains(&text(&output.stderr), message);
        assert!(!marker.exists(), "{name}");
    }
    // A falsy provider variable does not refuse.
    assert!(wrap("CLAUDE_CODE_USE_VERTEX", "0").status.success());
    assert!(marker.exists());
    fs::remove_file(&marker).unwrap();
    let empty = root.join("empty");
    fs::create_dir(&empty).unwrap();
    let missing = wrap_command(root, &empty, &["claude"]).output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    contains(&text(&missing.stderr), "claude is not on PATH");
    let betas = wrap("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS", "1");
    assert!(betas.status.success());
    contains(
        &text(&betas.stderr),
        "archive only, because CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS is set",
    );
}

// ---------------------------------------------------------------------------
// Live-zone prefix-cache-safe newest-result compaction

fn extract_recall_id(compacted: &str) -> String {
    let footer = compacted.lines().last().expect("footer line");
    let rest = footer
        .strip_prefix("[justless recall ")
        .unwrap_or_else(|| panic!("missing recall prefix in {footer:?}"));
    let (id, _) = rest
        .split_once(" · compacted ")
        .unwrap_or_else(|| panic!("missing compacted metadata in {footer:?}"));
    let id = id.strip_suffix(" --from A --to B").unwrap_or(id);
    assert_eq!(id.len(), 64, "expected 64-hex observation id, got {id:?}");
    id.to_owned()
}

fn live_json_payload() -> String {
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

fn live_structured_log_payload() -> String {
    let mut out = String::new();
    for i in 0..220 {
        if i == 115 {
            out.push_str(
                "api-1 | 2026-11-25T10:01:55Z ERROR database connection refused host=pg-primary:5432 err=ECONNREFUSED\n",
            );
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

fn live_ascii_table_payload() -> String {
    let mut out = String::from(
        "+----+----------------+-------------+-----------+----------+----------+\n\
         | id | service        | region      | env       | status   | replicas |\n\
         +----+----------------+-------------+-----------+----------+----------+\n",
    );
    for i in 0..160 {
        out.push_str(&format!(
            "| {:<2} | worker-{:<7} | us-east-1   | prod      | running  | 3        |\n",
            i, i
        ));
    }
    out.push_str("+----+----------------+-------------+-----------+----------+----------+\n");
    out
}

fn live_traceback_payload(root: &Path) -> String {
    let mut out = String::from("Traceback (most recent call last):\n");
    out.push_str(&format!(
        "  File \"{}/src/app.py\", line 42, in handle_request\n    return dispatch(payload)\n",
        root.display()
    ));
    for i in 0..95 {
        out.push_str(&format!(
            "  File \"/usr/lib/python3.12/site-packages/starlette/middleware/layer_{i:02}.py\", line {}, in __call__\n    await self.app(scope, receive, send)\n",
            100 + i
        ));
    }
    out.push_str(&format!(
        "  File \"{}/src/billing.py\", line 118, in charge_invoice\n    raise ValueError('negative invoice total')\n",
        root.display()
    ));
    out.push_str("ValueError: negative invoice total\n");
    out
}

fn multi_turn_live_request(older_big: &str, newest_id: &str, newest_payload: &str) -> Value {
    json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "system": [{"type": "text", "text": "You are a coding agent.", "cache_control": {"type": "ephemeral"}}],
        "tools": [{"name": "Bash", "description": "Run command", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Diagnose the failing service.", "cache_control": {"type": "ephemeral"}}]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "First inspect the older run output.", "signature": "sig_thinking_preserved_01"},
                {"type": "redacted_thinking", "data": "opaque_redacted_sig_blob"},
                {"type": "tool_use", "id": "toolu_older_01", "name": "Bash", "input": {"command": "cat older.log"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_older_01", "content": older_big, "cache_control": {"type": "ephemeral"}}
            ]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "Now fetch the newest diagnostic payload.", "signature": "sig_thinking_preserved_02"},
                {"type": "tool_use", "id": newest_id, "name": "Bash", "input": {"command": format!("fetch {newest_id}")}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": newest_id, "content": newest_payload}
            ]}
        ]
    })
}

#[test]
fn live_zone_compacts_json_log_table_and_traceback_with_exact_recall_and_untouched_prefix() {
    let (dir, mock, proxy) = session(|_| ok_json(), "--compact-live");
    let root = dir.path();
    let older_big = live_structured_log_payload();
    let cases = [
        ("json", "toolu_live_json", live_json_payload()),
        ("log", "toolu_live_log", live_structured_log_payload()),
        ("table", "toolu_live_table", live_ascii_table_payload()),
        ("traceback", "toolu_live_tb", live_traceback_payload(root)),
    ];

    for (kind, tool_id, payload) in &cases {
        assert!(payload.len() > 8192, "{kind} must exceed 8 KB");
        let body = multi_turn_live_request(&older_big, tool_id, payload);
        // Pretty-print with odd spacing so any unintended re-serialization fails loudly.
        let raw_text = serde_json::to_string_pretty(&body)
            .unwrap()
            .replace("\"role\": ", "\"role\" :   ");
        let headers = [
            ("content-type", "application/json"),
            ("x-api-key", "sk-ant-test"),
        ];
        let response = proxy.send("POST", "/v1/messages", &headers, raw_text.as_bytes());
        assert_eq!(response.status(), 200, "{kind}");

        let forwarded = mock.seen().pop().unwrap();
        // Live-zone compaction alone must NOT inject Anthropic's context-management beta.
        assert!(
            forwarded.header("anthropic-beta").is_none(),
            "{kind} unexpectedly added anthropic-beta"
        );

        // Every byte before the final tool_result's content value (system, tools,
        // cache_control breakpoints, thinking & redacted_thinking blocks, older 22 KB
        // tool_result) MUST be 100% byte-for-byte identical.
        let marker = format!("\"tool_use_id\": \"{tool_id}\"");
        let prefix_end = raw_text.find(&marker).expect("final tool_use_id marker") + marker.len();
        assert_eq!(
            &forwarded.body[..prefix_end],
            &raw_text.as_bytes()[..prefix_end],
            "{kind}: cached prefix or thinking blocks were modified!"
        );

        let sent = forwarded.json();
        // Older messages and thinking blocks are untouched.
        for idx in 0..4 {
            assert_eq!(
                sent["messages"][idx], body["messages"][idx],
                "{kind} msg {idx}"
            );
        }
        let compacted = sent["messages"][4]["content"][0]["content"]
            .as_str()
            .unwrap();
        let reduction_pct = (payload.len() - compacted.len()) * 100 / payload.len();
        assert!(
            reduction_pct >= 70,
            "{kind}: expected >=70% reduction, got {reduction_pct}% ({} -> {})",
            payload.len(),
            compacted.len()
        );
        assert!(
            compacted.len() <= 4096,
            "{kind}: compacted {} B exceeded 4096 B budget",
            compacted.len()
        );

        // Semantic checks for structured compactors.
        if *kind == "log" {
            contains(compacted, "ECONNREFUSED");
        }
        if *kind == "traceback" {
            contains(compacted, "charge_invoice");
            contains(compacted, "ValueError: negative invoice total");
        }

        // Exact byte-for-byte recovery via `justless recall <id>`.
        let recall_id = extract_recall_id(compacted);
        let recalled = recall(root, &recall_id);
        assert!(
            recalled.status.success(),
            "{kind}: {}",
            text(&recalled.stderr)
        );
        assert_eq!(
            recalled.stdout,
            payload.as_bytes(),
            "{kind}: recalled bytes did not match original!"
        );
    }

    proxy.stop();

    // Exact recovery via `justless recall --tool-use <tool_use_id>` also keeps uncompacted original.
    let via_tool_use = recall(root, "--tool-use toolu_live_json");
    assert!(via_tool_use.status.success());
    assert_eq!(via_tool_use.stdout, cases[0].2.as_bytes());

    // Ledger and stats record live-zone savings cleanly without breaking existing schema.
    let records = ledger(root);
    assert_eq!(records.len(), 4);
    let mut total_saved = 0u64;
    for (r, (kind, _, payload)) in records.iter().zip(&cases) {
        assert_eq!(r["mode"], "compact", "{kind}");
        assert_eq!(r["live_compacted"]["results"], 1, "{kind}");
        let before = r["live_compacted"]["bytes_before"].as_u64().unwrap();
        let after = r["live_compacted"]["bytes_after"].as_u64().unwrap();
        let saved = r["live_compacted"]["saved_bytes"].as_u64().unwrap();
        assert_eq!(before, payload.len() as u64, "{kind}");
        assert_eq!(saved, before - after, "{kind}");
        assert!(
            saved * 100 / before >= 70,
            "{kind}: expected >=70% saved in ledger, got {saved}/{before}"
        );
        total_saved += saved;
    }
    let report = stats(root);
    assert_eq!(report["proxy"]["live_compacted"]["results"], 4);
    assert_eq!(
        report["proxy"]["live_compacted"]["saved_bytes"],
        total_saved
    );
    assert!(total_saved > 50_000, "total_saved={total_saved}");
    let summary = text(&justless(root, &["stats"]).stdout);
    contains(
        &summary,
        "4 newest tool results compacted in the uncached live zone",
    );
}

#[test]
fn live_zone_leaves_small_already_compacted_cache_control_and_non_text_untouched() {
    let (dir, mock, proxy) = session(|_| ok_json(), "--compact-live");
    let big = live_json_payload();
    let already_compacted = format!("[justless recall {} · prior]\n{}", "a".repeat(64), big);
    let image_data = "iVBORw0KGgo".repeat(1200);

    let untouched_bodies = [
        // 1. Small result (< 8192 B)
        multi_turn_live_request("small older", "toolu_small", &"line\n".repeat(800)),
        // 2. Already starting with `[justless `
        multi_turn_live_request("small older", "toolu_already", &already_compacted),
        // 3. `cache_control` set directly on the final tool_result
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 1024,
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_cc", "name": "Bash", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_cc", "content": big, "cache_control": {"type": "ephemeral"}}
                ]}
            ]
        }),
        // 4. `cache_control` on a trailing sibling block in the same final user turn
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 1024,
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_trail_cc", "name": "Bash", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_trail_cc", "content": big},
                    {"type": "text", "text": "checkpoint", "cache_control": {"type": "ephemeral"}}
                ]}
            ]
        }),
        // 5. Image & document blocks only (non-text)
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 1024,
            "messages": [
                {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_img", "name": "Screenshot", "input": {}}]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_img", "content": [
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": image_data}},
                        {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQ=".repeat(1200)}}
                    ]}
                ]}
            ]
        }),
        // 6. Final message is assistant (never touch!)
        json!({
            "model": "claude-opus-5-5",
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_old", "content": big}]},
                {"role": "assistant", "content": [{"type": "text", "text": "prefill"}]}
            ]
        }),
    ];

    for (idx, body) in untouched_bodies.iter().enumerate() {
        let bytes = serde_json::to_vec(body).unwrap();
        let headers = [("content-type", "application/json")];
        let resp = proxy.send("POST", "/v1/messages", &headers, &bytes);
        assert_eq!(resp.status(), 200, "case {idx}");
        let forwarded = mock.seen().pop().unwrap();
        assert_eq!(
            forwarded.body, bytes,
            "case {idx} must stay byte-for-byte untouched"
        );
    }

    // Also verify `/v1/messages/count_tokens` stays untouched.
    let large_req = multi_turn_live_request("ok", "toolu_cnt", &big);
    proxy.count_tokens(&large_req);
    let forwarded_count = mock.seen().pop().unwrap();
    let mut expected_count = large_req.clone();
    expected_count.as_object_mut().unwrap().remove("stream");
    assert_eq!(forwarded_count.json(), expected_count);

    proxy.stop();
    let records = ledger(dir.path());
    assert!(records.iter().all(|r| r.get("live_compacted").is_none()));

    // Verify `--no-archive` refuses to mutate even with `--compact-live`.
    let (dir_no_arch, mock_no_arch, proxy_no_arch) =
        session(|_| ok_json(), "--compact-live --no-archive");
    let raw = serde_json::to_vec(&large_req).unwrap();
    let headers = [("content-type", "application/json")];
    assert_eq!(
        proxy_no_arch
            .send("POST", "/v1/messages", &headers, &raw)
            .status(),
        200
    );
    assert_eq!(mock_no_arch.seen()[0].body, raw);
    proxy_no_arch.stop();
    assert!(!dir_no_arch.path().join(".justless/observations").exists());
    assert!(!dir_no_arch.path().join(".justless/tool-uses").exists());
}

#[test]
fn live_zone_env_var_min_bytes_and_clearing_coexist_cleanly() {
    // 1. JUSTLESS_PROXY_COMPACT_LIVE=1 + --compact-live-min-bytes 2048
    let dir = tempdir().unwrap();
    let mock = Mock::start(|_| ok_json());
    let mut cmd = Command::new(BIN);
    cmd.current_dir(dir.path())
        .args([
            "--root",
            dir.path().to_str().unwrap(),
            "proxy",
            "--port",
            "0",
            "--upstream",
            &mock.url(),
            "--compact-live-min-bytes",
            "2048",
        ])
        .env("JUSTLESS_PROXY_COMPACT_LIVE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in words(PROXY_VARS) {
        cmd.env_remove(name);
    }
    let mut child = cmd.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let first = read_line(&mut stdout).unwrap();
    let port: u16 = first
        .strip_prefix("justless proxy on 127.0.0.1:")
        .and_then(|rest| rest.split(' ').next())
        .unwrap()
        .parse()
        .unwrap();
    thread::spawn(move || {
        let mut rest = String::new();
        let _ = stdout.read_to_string(&mut rest);
    });
    let proxy = Proxy {
        child: Some(child),
        port,
    };

    // 4 KB structured log (below default 8 KB, above custom 2048 B threshold)
    let mut mid_log = String::new();
    for i in 0..50 {
        mid_log.push_str(&format!(
            "api-1 | 2026-11-25T10:00:{:02}Z INFO GET /v1/items status=200 request_id=req-{i:04} latency=5ms\n",
            i % 60
        ));
    }
    assert!(mid_log.len() > 2048 && mid_log.len() < 8192);
    let req = multi_turn_live_request("ok", "toolu_env", &mid_log);
    assert_eq!(proxy.post(&[], &req).status(), 200);
    let forwarded = mock.seen().pop().unwrap().json();
    let compacted = forwarded["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap();
    let recall_id = extract_recall_id(compacted);
    assert!(compacted.len() * 10 <= mid_log.len() * 7);
    assert_eq!(recall(dir.path(), &recall_id).stdout, mid_log.as_bytes());
    proxy.stop();

    // 2. Coexistence of --compact-live and clear_tool_uses_20250919 on one request.
    let flags = format!("{CLEARING} --compact-live");
    let (dir, mock, proxy) = session(
        |_| stream(events("claude-haiku-4-5", Some((4, 2010)), 1500)),
        &flags,
    );
    let mut body = conversation("claude-haiku-4-5", &SIZES);
    let big_json = live_json_payload();
    body["messages"].as_array_mut().unwrap().last_mut().unwrap()["content"][0]["content"] =
        json!(big_json);
    let raw_bytes = serde_json::to_vec(&body).unwrap();
    let response = proxy.send(
        "POST",
        "/v1/messages",
        &[("content-type", "application/json")],
        &raw_bytes,
    );
    assert_eq!(response.status(), 200);
    let forwarded = mock.seen().pop().unwrap();
    assert_eq!(forwarded.headers_named("anthropic-beta"), [BETA]);
    let sent = forwarded.json();
    assert!(our_edit(&sent).is_some());
    // Every older message before the final user message is untouched.
    let orig_msgs = body["messages"].as_array().unwrap();
    let sent_msgs = sent["messages"].as_array().unwrap();
    assert_eq!(orig_msgs.len(), sent_msgs.len());
    for i in 0..orig_msgs.len() - 1 {
        assert_eq!(sent_msgs[i], orig_msgs[i], "msg {i}");
    }
    let compacted = sent_msgs.last().unwrap()["content"][0]["content"]
        .as_str()
        .unwrap();
    let recall_id = extract_recall_id(compacted);
    assert_eq!(recall(dir.path(), &recall_id).stdout, big_json.as_bytes());
    proxy.stop();
    let rec = &ledger(dir.path())[0];
    assert_eq!(rec["mode"], "cleared");
    assert_eq!(rec["live_compacted"]["results"], 1);
}

#[test]
fn live_zone_openai_chat_and_responses_compact_preserve_prefix_and_recall() {
    let openai_ok = |_: &Message| {
        Reply::Json(
            200,
            json!({"id": "resp_01", "model": "gpt-5.4", "choices": [{"message": {"role": "assistant", "content": "ok"}}]}),
        )
    };
    let (dir, mock, proxy) = session(openai_ok, "--compact-live");
    let root = dir.path();
    let big_json = live_json_payload();
    let big_log = live_structured_log_payload();
    let big_table = {
        let mut out = String::from(
            "+-----+----------------+-------------+-----------+----------+----------+\n\
             | id  | service        | region      | env       | status   | replicas |\n\
             +-----+----------------+-------------+-----------+----------+----------+\n",
        );
        for i in 0..320 {
            out.push_str(&format!(
                "| {:<3} | worker-{:<7} | us-east-1   | prod      | running  | 3        |\n",
                i, i
            ));
        }
        out.push_str("+-----+----------------+-------------+-----------+----------+----------+\n");
        out
    };
    let big_tb = live_traceback_payload(root);
    let headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-openai-test"),
    ];

    // 1. OpenAI Chat Completions (`/v1/chat/completions`, trailing `role: "tool"`).
    let chat_body = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "system", "content": "You are a coding agent."},
            {"role": "user", "content": "Diagnose orders-api."},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_prev", "type": "function", "function": {"name": "bash", "arguments": "{\"cmd\":\"cat old.log\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_prev", "content": big_log},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_json", "type": "function", "function": {"name": "bash", "arguments": "{\"cmd\":\"curl /orders\"}"}},
                {"id": "call_log", "type": "function", "function": {"name": "bash", "arguments": "{\"cmd\":\"tail api.log\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_json", "content": big_json},
            {"role": "tool", "tool_call_id": "call_log", "content": big_log}
        ]
    });
    let chat_raw = serde_json::to_string_pretty(&chat_body)
        .unwrap()
        .replace("\"role\": ", "\"role\" :   ");
    let resp = proxy.send(
        "POST",
        "/v1/chat/completions",
        &headers,
        chat_raw.as_bytes(),
    );
    assert_eq!(resp.status(), 200);
    let forwarded_chat = mock.seen().pop().unwrap();
    assert!(forwarded_chat.header("anthropic-beta").is_none());
    let chat_prefix_end = chat_raw.rfind("\"tool_call_id\": \"call_json\"").unwrap();
    assert_eq!(
        &forwarded_chat.body[..chat_prefix_end],
        &chat_raw.as_bytes()[..chat_prefix_end],
        "earlier assistant and tool prefix must stay byte-for-byte identical"
    );
    let sent_chat = forwarded_chat.json();
    assert!(sent_chat.get("context_management").is_none());
    for i in 0..5 {
        assert_eq!(sent_chat["messages"][i], chat_body["messages"][i]);
    }
    for (idx, orig) in [(5usize, &big_json), (6usize, &big_log)] {
        let compacted = sent_chat["messages"][idx]["content"].as_str().unwrap();
        let pct = (orig.len() - compacted.len()) * 100 / orig.len();
        assert!(
            pct > 85,
            "chat tool {idx}: {pct}% ({} -> {})",
            orig.len(),
            compacted.len()
        );
        assert!(compacted.len() <= 4096);
        let id = extract_recall_id(compacted);
        let recalled = recall(root, &id);
        assert!(recalled.status.success(), "{}", text(&recalled.stderr));
        assert_eq!(recalled.stdout, orig.as_bytes());
    }
    contains(
        sent_chat["messages"][6]["content"].as_str().unwrap(),
        "ECONNREFUSED",
    );

    // 2. OpenAI Responses API (`/v1/responses`, trailing `type: "function_call_output"`).
    let resp_body = json!({
        "model": "gpt-5.4",
        "instructions": "You are Codex.",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Fix billing crash."}]},
            {"type": "reasoning", "id": "rs_01", "encrypted_content": "opaque_sig_blob_01"},
            {"type": "function_call", "call_id": "call_prev", "name": "shell", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_prev", "output": big_table},
            {"type": "function_call", "call_id": "call_tbl", "name": "shell", "arguments": "{}"},
            {"type": "function_call", "call_id": "call_tb", "name": "shell", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_tbl", "output": big_table},
            {"type": "function_call_output", "call_id": "call_tb", "output": big_tb}
        ]
    });
    let resp_raw = serde_json::to_string_pretty(&resp_body)
        .unwrap()
        .replace("\"type\": ", "\"type\" :   ");
    let resp = proxy.send("POST", "/v1/responses", &headers, resp_raw.as_bytes());
    assert_eq!(resp.status(), 200);
    let forwarded_resp = mock.seen().pop().unwrap();
    assert!(forwarded_resp.header("anthropic-beta").is_none());
    let resp_prefix_end = resp_raw.rfind("\"call_id\": \"call_tbl\"").unwrap();
    assert_eq!(
        &forwarded_resp.body[..resp_prefix_end],
        &resp_raw.as_bytes()[..resp_prefix_end],
        "earlier responses prefix must stay byte-for-byte identical"
    );
    let sent_resp = forwarded_resp.json();
    assert!(sent_resp.get("context_management").is_none());
    for i in 0..6 {
        assert_eq!(sent_resp["input"][i], resp_body["input"][i]);
    }
    for (idx, orig) in [(6usize, &big_table), (7usize, &big_tb)] {
        let compacted = sent_resp["input"][idx]["output"].as_str().unwrap();
        let pct = (orig.len() - compacted.len()) * 100 / orig.len();
        assert!(
            pct > 80,
            "responses output {idx}: {pct}% ({} -> {})",
            orig.len(),
            compacted.len()
        );
        assert!(compacted.len() <= 4096);
        let id = extract_recall_id(compacted);
        let recalled = recall(root, &id);
        assert!(recalled.status.success(), "{}", text(&recalled.stderr));
        assert_eq!(recalled.stdout, orig.as_bytes());
    }
    contains(
        sent_resp["input"][7]["output"].as_str().unwrap(),
        "ValueError: negative invoice total",
    );

    proxy.stop();
    let records = ledger(root);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["path"], "chat_completions");
    assert_eq!(records[0]["mode"], "compact");
    assert_eq!(records[0]["model"], "gpt-4o");
    assert_eq!(records[0]["live_compacted"]["results"], 2);
    assert_eq!(records[1]["path"], "responses");
    assert_eq!(records[1]["mode"], "compact");
    assert_eq!(records[1]["model"], "gpt-5.4");
    assert_eq!(records[1]["live_compacted"]["results"], 2);
    let report = stats(root);
    assert_eq!(report["proxy"]["live_compacted"]["results"], 4);
    assert!(
        report["proxy"]["live_compacted"]["saved_bytes"]
            .as_u64()
            .unwrap()
            > 70_000
    );
}

#[test]
fn openai_chat_and_responses_pass_through_verbatim_without_compact_live() {
    let (dir, mock, proxy) = session(|_| ok_json(), "");
    let big_json = live_json_payload();
    let chat_raw = serde_json::to_string_pretty(&json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": big_json}
        ]
    }))
    .unwrap()
    .replace("\"role\": ", "\"role\" :   ");
    let resp_raw = serde_json::to_string_pretty(&json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": big_json}
        ]
    }))
    .unwrap()
    .replace("\"type\": ", "\"type\" :   ");
    let headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-openai-test"),
    ];

    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &headers,
                chat_raw.as_bytes()
            )
            .status(),
        200
    );
    assert_eq!(
        proxy
            .send("POST", "/v1/responses", &headers, resp_raw.as_bytes())
            .status(),
        200
    );
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body, chat_raw.as_bytes());
    assert_eq!(seen[1].body, resp_raw.as_bytes());
    assert!(seen.iter().all(|m| m.header("anthropic-beta").is_none()));
    proxy.stop();
    let records = ledger(dir.path());
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|r| r["mode"] == "pass" && r.get("live_compacted").is_none())
    );
    assert!(!dir.path().join(".justless/observations").exists());
}

#[test]
fn live_zone_gemini_stream_generate_content_compact_recall_and_passthrough() {
    let gemini_sse = |_: &Message| {
        stream(vec![
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Found \"}]}}]}\n\n"
                .into(),
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ECONNREFUSED.\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                .into(),
        ])
    };
    let big_json = live_json_payload();
    let big_log = live_structured_log_payload();
    let req_body = json!({
        "systemInstruction": {"parts": [{"text": "You are a coding agent."}]},
        "cachedContent": "cachedContents/gemini-ctx-01",
        "tools": [{"functionDeclarations": [{"name": "run_shell", "description": "Run shell"}]}],
        "contents": [
            {"role": "user", "parts": [{"text": "Investigate orders-api."}]},
            {"role": "model", "parts": [
                {"thoughtSignature": "sig_prev", "functionCall": {"name": "run_shell", "args": {"command": "cat prev.log"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "run_shell", "response": {"output": big_log}}}
            ]},
            {"role": "model", "parts": [
                {"thoughtSignature": "sig_curr", "functionCall": {"name": "get_orders", "args": {}}},
                {"functionCall": {"name": "run_shell", "args": {"command": "tail -n 220 api.log"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "get_orders", "response": {"output": big_json, "exitCode": 0}}},
                {"functionResponse": {"name": "run_shell", "response": {"output": big_log}}}
            ]}
        ]
    });
    let req_raw = serde_json::to_string_pretty(&req_body)
        .unwrap()
        .replace("\"role\": ", "\"role\" :   ");
    let headers = [
        ("content-type", "application/json"),
        ("x-goog-api-key", "AIza-test-key"),
    ];
    let target = "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse";

    // 1. With `--compact-live`: compacts final functionResponse outputs, preserves prefix, recalls verbatim.
    let (dir, mock, proxy) = session(gemini_sse, "--compact-live");
    let root = dir.path();
    let resp = proxy.send("POST", target, &headers, req_raw.as_bytes());
    assert_eq!(resp.status(), 200);
    contains(&text(&resp.body), "ECONNREFUSED.");
    let forwarded = mock.seen().pop().unwrap();
    assert_eq!(forwarded.target(), target);
    assert!(forwarded.header("anthropic-beta").is_none());
    let prefix_end = req_raw.rfind("\"get_orders\"").unwrap();
    assert_eq!(
        &forwarded.body[..prefix_end],
        &req_raw.as_bytes()[..prefix_end],
        "Gemini prefix (systemInstruction, cachedContent, earlier turns) must stay byte-for-byte identical"
    );
    let sent = forwarded.json();
    assert!(sent.get("context_management").is_none());
    assert_eq!(sent["systemInstruction"], req_body["systemInstruction"]);
    assert_eq!(sent["cachedContent"], req_body["cachedContent"]);
    for i in 0..4 {
        assert_eq!(sent["contents"][i], req_body["contents"][i], "turn {i}");
    }
    for (part_idx, orig) in [(0usize, &big_json), (1usize, &big_log)] {
        let compacted =
            sent["contents"][4]["parts"][part_idx]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap();
        let pct = (orig.len() - compacted.len()) * 100 / orig.len();
        assert!(
            pct > 85,
            "gemini part {part_idx}: {pct}% ({} -> {})",
            orig.len(),
            compacted.len()
        );
        assert!(compacted.len() <= 4096);
        let id = extract_recall_id(compacted);
        let recalled = recall(root, &id);
        assert!(recalled.status.success(), "{}", text(&recalled.stderr));
        assert_eq!(recalled.stdout, orig.as_bytes());
    }
    contains(
        sent["contents"][4]["parts"][1]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap(),
        "ECONNREFUSED",
    );
    // Also exercise `/v1/models/<model>:generateContent` (non-streaming).
    let non_stream_target = "/v1/models/gemini-2.5-flash:generateContent";
    let resp_v1 = proxy.send("POST", non_stream_target, &headers, req_raw.as_bytes());
    assert_eq!(resp_v1.status(), 200);
    assert!(mock.seen().pop().unwrap().body.len() < req_raw.len());
    proxy.stop();
    let records = ledger(root);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["path"], "gemini");
    assert_eq!(records[0]["model"], "gemini-2.5-pro");
    assert_eq!(records[0]["mode"], "compact");
    assert_eq!(records[0]["live_compacted"]["results"], 2);
    assert_eq!(records[1]["path"], "gemini");
    assert_eq!(records[1]["model"], "gemini-2.5-flash");
    assert_eq!(records[1]["mode"], "compact");
    assert_eq!(records[1]["live_compacted"]["results"], 2);
    let report = stats(root);
    assert_eq!(report["proxy"]["live_compacted"]["results"], 4);
    assert!(
        report["proxy"]["live_compacted"]["saved_bytes"]
            .as_u64()
            .unwrap()
            > 80_000
    );

    // 2. Without `--compact-live`: 100% byte-for-byte verbatim passthrough, no observations archived.
    let (dir_off, mock_off, proxy_off) = session(gemini_sse, "");
    let resp_off = proxy_off.send("POST", target, &headers, req_raw.as_bytes());
    assert_eq!(resp_off.status(), 200);
    let forwarded_off = mock_off.seen().pop().unwrap();
    assert_eq!(forwarded_off.target(), target);
    assert_eq!(forwarded_off.body, req_raw.as_bytes());
    assert!(forwarded_off.header("anthropic-beta").is_none());
    proxy_off.stop();
    let records_off = ledger(dir_off.path());
    assert_eq!(records_off.len(), 1);
    assert_eq!(records_off[0]["path"], "gemini");
    assert_eq!(records_off[0]["model"], "gemini-2.5-pro");
    assert_eq!(records_off[0]["mode"], "pass");
    assert_eq!(records_off[0]["reason"], "compact-live-off");
    assert!(records_off[0].get("live_compacted").is_none());
    assert!(!dir_off.path().join(".justless/observations").exists());
}

#[test]
fn prefix_drift_detection_leaves_wire_bytes_untouched_and_reports_in_ledger_and_stats() {
    let (dir, mock, proxy) = session(|_| ok_json(), "");
    let root = dir.path();
    let anth_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
    ];
    let openai_headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-openai-test"),
    ];
    let read_tool =
        json!({"name": "Read", "description": "Read a file", "input_schema": {"type": "object"}});
    let bash_tool = json!({"name": "Bash", "description": "Run a shell command", "input_schema": {"type": "object"}});
    let secret_sys = "SECRET_SYSTEM_PROMPT_DO_NOT_LOG";
    let secret_msg = "SECRET_USER_MESSAGE_DO_NOT_LOG";

    let raw_odd = |val: &Value| {
        serde_json::to_string_pretty(val)
            .unwrap()
            .replace("\"role\": ", "\"role\" :   ")
    };

    // 1. Anthropic baseline + stable growing turn -> 0 prefix drift.
    let anth_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": format!("Now: 2026-11-26T12:00:00Z {secret_sys}"),
        "tools": [read_tool, bash_tool],
        "messages": [
            {"role": "user", "content": "Inspect parser.rs"},
            {"role": "assistant", "content": "Looking at parser.rs"},
            {"role": "user", "content": "Check line 42"}
        ]
    });
    let anth_t2_stable = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": format!("Now: 2026-11-26T12:00:00Z {secret_sys}"),
        "tools": [read_tool, bash_tool],
        "messages": [
            {"role": "user", "content": "Inspect parser.rs"},
            {"role": "assistant", "content": "Looking at parser.rs"},
            {"role": "user", "content": "Check line 42"},
            {"role": "assistant", "content": "Found off-by-one"},
            {"role": "user", "content": "Patch it"}
        ]
    });
    // 2. Anthropic system timestamp mutation -> drift: system changed.
    let mut anth_t3_sys_drift = anth_t2_stable.clone();
    anth_t3_sys_drift["system"] = json!(format!("Now: 2026-11-26T12:00:05Z {secret_sys}"));
    // 3. Anthropic reordered tools -> drift: tools reordered.
    let mut anth_t4_tools_drift = anth_t3_sys_drift.clone();
    anth_t4_tools_drift["tools"] = json!([bash_tool, read_tool]);

    // 4. OpenAI Chat baseline + mutated messages[1] -> drift: message[1] changed.
    let openai_t1 = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "system", "content": "You are a coding assistant."},
            {"role": "user", "content": format!("Original question {secret_msg}")},
            {"role": "assistant", "content": "Working on it."},
            {"role": "user", "content": "Any update?"}
        ]
    });
    let mut openai_t2_msg_drift = openai_t1.clone();
    openai_t2_msg_drift["messages"][1]["content"] =
        json!(format!("Edited earlier question {secret_msg}"));

    let sent_cases = [
        ("/v1/messages", &anth_headers[..], raw_odd(&anth_t1)),
        ("/v1/messages", &anth_headers[..], raw_odd(&anth_t2_stable)),
        (
            "/v1/messages",
            &anth_headers[..],
            raw_odd(&anth_t3_sys_drift),
        ),
        (
            "/v1/messages",
            &anth_headers[..],
            raw_odd(&anth_t4_tools_drift),
        ),
        (
            "/v1/chat/completions",
            &openai_headers[..],
            raw_odd(&openai_t1),
        ),
        (
            "/v1/chat/completions",
            &openai_headers[..],
            raw_odd(&openai_t2_msg_drift),
        ),
    ];

    for (idx, (path, headers, raw)) in sent_cases.iter().enumerate() {
        let resp = proxy.send("POST", path, headers, raw.as_bytes());
        assert_eq!(resp.status(), 200, "case {idx}");
        let forwarded = mock.seen().pop().unwrap();
        assert_eq!(
            forwarded.body,
            raw.as_bytes(),
            "case {idx}: prefix-drift detection must never mutate wire bytes"
        );
    }

    proxy.stop();

    // Ledger captures exact drifts and omits prefix_drift on cache-aligned requests.
    let records = ledger(root);
    assert_eq!(records.len(), 6);
    assert!(records[0].get("prefix_drift").is_none());
    assert!(records[1].get("prefix_drift").is_none());
    assert_eq!(
        records[2]["prefix_drift"],
        json!({"section": "system", "reason": "changed"})
    );
    assert_eq!(
        records[3]["prefix_drift"],
        json!({"section": "tools", "reason": "reordered"})
    );
    assert!(records[4].get("prefix_drift").is_none());
    assert_eq!(
        records[5]["prefix_drift"],
        json!({"section": "message[1]", "reason": "changed"})
    );

    // Zero raw prompt text or secrets leaked into ledger/logs.
    for entry in fs::read_dir(root.join(".justless/proxy")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let content = fs::read_to_string(&path).unwrap();
            assert!(!content.contains(secret_sys), "{}", path.display());
            assert!(!content.contains(secret_msg), "{}", path.display());
        }
    }

    // `justless stats --json` and `justless stats` surface drift count & top causes.
    let report = stats(root);
    assert_eq!(report["proxy"]["prefix_drifts"], 3);
    assert_eq!(
        report["proxy"]["prefix_drift_causes"],
        json!([
            {"section": "message[1]", "reason": "changed", "count": 1},
            {"section": "system", "reason": "changed", "count": 1},
            {"section": "tools", "reason": "reordered", "count": 1},
        ])
    );
    let summary = text(&justless(root, &["stats"]).stdout);
    contains(
        &summary,
        "3 prefix drifts detected (prompt cache prefix diverged: message[1] changed (1), system changed (1), tools reordered (1))",
    );
}

#[test]
fn prefix_tracker_ignores_sliding_cache_control_interleaved_subagents_and_failed_retries() {
    let mut call_num = 0usize;
    let (dir, _mock, proxy) = session(
        move |_| {
            call_num += 1;
            // Call 3 simulates an upstream 429/500 failure with a corrupted/mutated body:
            // it must NEVER overwrite the tracked prefix slot.
            if call_num == 3 {
                Reply::Json(
                    429,
                    json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}),
                )
            } else {
                ok_json()
            }
        },
        "",
    );
    let root = dir.path();
    let main_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
        ("x-claude-code-session-id", "sess-main"),
    ];
    let subagent_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
        ("x-claude-code-session-id", "sess-main"),
        ("x-claude-code-agent-id", "explore-01"),
    ];
    let openai_headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-openai-test"),
    ];
    let tools =
        json!([{"name": "Read", "description": "Read a file", "input_schema": {"type": "object"}}]);

    // 1. Main Turn 1 (200) with cache_control on messages[0].
    let main_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": "Main agent instructions.",
        "tools": tools,
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Fix parser", "cache_control": {"type": "ephemeral"}}]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &main_headers,
                &serde_json::to_vec(&main_t1).unwrap()
            )
            .status(),
        200
    );

    // 2. Explore subagent Turn 1 (200) on the SAME model/session with distinct agent header.
    let sub_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": "Explore subagent instructions.",
        "messages": [{"role": "user", "content": "Search for lockfiles"}]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &subagent_headers,
                &serde_json::to_vec(&sub_t1).unwrap()
            )
            .status(),
        200
    );

    // 3. Failed 429 retry on main slot with mutated system prompt: must NOT corrupt main's slot!
    let main_failed_429 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": "CORRUPTED_FAILED_REQUEST_SYSTEM",
        "tools": tools,
        "messages": [{"role": "user", "content": "Transient bad request"}]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &main_headers,
                &serde_json::to_vec(&main_failed_429).unwrap(),
            )
            .status(),
        429
    );

    // 4. Main Turn 2 (200) sliding `cache_control` from messages[0] -> messages[2]: 0 drift!
    let main_t2_slid = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "system": "Main agent instructions.",
        "tools": tools,
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "Fix parser"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "Checking."}]},
            {"role": "user", "content": [{"type": "text", "text": "Apply patch", "cache_control": {"type": "ephemeral"}}]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &main_headers,
                &serde_json::to_vec(&main_t2_slid).unwrap(),
            )
            .status(),
        200
    );

    // 5. OpenAI `/v1/responses` stateful `previous_response_id` delta chain: 0 drift!
    let resp_t1 = json!({
        "model": "gpt-5.4",
        "instructions": "You are Codex.",
        "tools": tools,
        "input": [{"type": "message", "role": "user", "content": "Run tests"}]
    });
    let resp_t2 = json!({
        "model": "gpt-5.4",
        "previous_response_id": "resp_1",
        "instructions": "You are Codex.",
        "tools": tools,
        "input": [{"type": "function_call_output", "call_id": "c1", "output": "ok"}]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &openai_headers,
                &serde_json::to_vec(&resp_t1).unwrap()
            )
            .status(),
        200
    );
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &openai_headers,
                &serde_json::to_vec(&resp_t2).unwrap()
            )
            .status(),
        200
    );

    proxy.stop();

    let records = ledger(root);
    assert_eq!(records.len(), 6);
    for (idx, rec) in records.iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} had unexpected prefix_drift: {rec}"
        );
    }
    let report = stats(root);
    assert!(
        report["proxy"].get("prefix_drifts").is_none() || report["proxy"]["prefix_drifts"] == 0,
        "{report}"
    );
}

#[test]
fn sticky_compaction_preserves_byte_identical_prefix_and_zero_drift_across_all_providers() {
    let reply = |req: &Message| {
        if req.target().contains("generateContent") {
            Reply::Json(
                200,
                json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}}]}),
            )
        } else if req.target().contains("/chat/completions") || req.target().contains("/responses")
        {
            Reply::Json(
                200,
                json!({"id": "resp_sticky", "model": "gpt-5.4", "choices": [{"message": {"role": "assistant", "content": "ok"}}]}),
            )
        } else {
            ok_json()
        }
    };
    let (dir, mock, proxy) = session(reply, "--compact-live");
    let root = dir.path();
    let big_log = live_structured_log_payload();
    let big_json = live_json_payload();
    let big_table = live_ascii_table_payload();

    let anth_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
        ("x-claude-code-session-id", "sess-sticky"),
    ];
    let openai_headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-openai-test"),
    ];
    let gemini_headers = [
        ("content-type", "application/json"),
        ("x-goog-api-key", "AIza-sticky-test"),
    ];

    // 1. Anthropic multi-turn: Turn 1 compacts toolu_1; Turn 2 slides cache_control onto
    //    toolu_1 and appends toolu_2; Turn 3 appends plain user text. Prefix stays identical!
    let anth_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "system": [{"type": "text", "text": "You are a coding agent.", "cache_control": {"type": "ephemeral"}}],
        "tools": [{"name": "Bash", "description": "Run shell", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": "Investigate billing-api."},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "Inspect api.log first.", "signature": "sig_anth_01"},
                {"type": "tool_use", "id": "toolu_sticky_1", "name": "Bash", "input": {"command": "tail api.log"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_sticky_1", "content": big_log}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_anth_t1 = mock.seen().pop().unwrap().json();
    let anth_t1_compacted = sent_anth_t1["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&anth_t1_compacted, "ECONNREFUSED");
    let anth_id_1 = extract_recall_id(&anth_t1_compacted);

    let anth_t2 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 4096,
        "system": [{"type": "text", "text": "You are a coding agent.", "cache_control": {"type": "ephemeral"}}],
        "tools": [{"name": "Bash", "description": "Run shell", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": "Investigate billing-api."},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "Inspect api.log first.", "signature": "sig_anth_01"},
                {"type": "tool_use", "id": "toolu_sticky_1", "name": "Bash", "input": {"command": "tail api.log"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_sticky_1", "content": big_log, "cache_control": {"type": "ephemeral"}}
            ]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "Now inspect orders.", "signature": "sig_anth_02"},
                {"type": "tool_use", "id": "toolu_sticky_2", "name": "Bash", "input": {"command": "curl /orders"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_sticky_2", "content": big_json}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_anth_t2 = mock.seen().pop().unwrap().json();
    assert_eq!(
        sent_anth_t2["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap(),
        anth_t1_compacted,
        "Anthropic Turn 2 must replay Turn 1's exact compacted result"
    );
    assert_eq!(sent_anth_t2["messages"][1], anth_t2["messages"][1]);
    assert_eq!(sent_anth_t2["messages"][3], anth_t2["messages"][3]);
    let anth_t2_compacted = sent_anth_t2["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let anth_id_2 = extract_recall_id(&anth_t2_compacted);

    let mut anth_t3 = anth_t2.clone();
    anth_t3["messages"].as_array_mut().unwrap().push(json!({
        "role": "assistant",
        "content": [{"type": "text", "text": "Root cause identified."}]
    }));
    anth_t3["messages"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "content": "Write the patch."
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t3).unwrap()
            )
            .status(),
        200
    );
    let sent_anth_t3 = mock.seen().pop().unwrap().json();
    assert_eq!(
        sent_anth_t3["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap(),
        anth_t1_compacted
    );
    assert_eq!(
        sent_anth_t3["messages"][4]["content"][0]["content"]
            .as_str()
            .unwrap(),
        anth_t2_compacted
    );

    // 2. OpenAI Chat Completions multi-turn (Turn 1 -> Turn 2 -> plain user Turn 3).
    let chat_t1 = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "system", "content": "You are a coding agent."},
            {"role": "user", "content": "Check logs."},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_chat_1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_chat_1", "content": big_log}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &openai_headers,
                &serde_json::to_vec(&chat_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_chat_t1 = mock.seen().pop().unwrap().json();
    let chat_t1_compacted = sent_chat_t1["messages"][3]["content"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut chat_t2 = chat_t1.clone();
    chat_t2["messages"].as_array_mut().unwrap().push(json!({
        "role": "assistant",
        "content": null,
        "tool_calls": [{"id": "call_chat_2", "type": "function", "function": {"name": "bash", "arguments": "{}"}}]
    }));
    chat_t2["messages"].as_array_mut().unwrap().push(json!({
        "role": "tool",
        "tool_call_id": "call_chat_2",
        "content": big_json
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &openai_headers,
                &serde_json::to_vec(&chat_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_chat_t2 = mock.seen().pop().unwrap().json();
    for i in 0..=3 {
        assert_eq!(
            sent_chat_t2["messages"][i], sent_chat_t1["messages"][i],
            "OpenAI Chat Turn 2 msg {i} must match Turn 1 outbound prefix byte-for-byte"
        );
    }
    let chat_t2_compacted = sent_chat_t2["messages"][5]["content"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut chat_t3 = chat_t2.clone();
    chat_t3["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "assistant", "content": "Found it."}));
    chat_t3["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "Explain briefly."}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &openai_headers,
                &serde_json::to_vec(&chat_t3).unwrap()
            )
            .status(),
        200
    );
    let sent_chat_t3 = mock.seen().pop().unwrap().json();
    assert_eq!(sent_chat_t3["messages"][3]["content"], chat_t1_compacted);
    assert_eq!(sent_chat_t3["messages"][5]["content"], chat_t2_compacted);

    // 3. OpenAI Responses stateless multi-turn + stateful `previous_response_id` delta.
    let resp_t1 = json!({
        "model": "gpt-5.4",
        "instructions": "You are Codex.",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Inspect workers."}]},
            {"type": "function_call", "call_id": "call_resp_1", "name": "shell", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_resp_1", "output": big_table}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &openai_headers,
                &serde_json::to_vec(&resp_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_resp_t1 = mock.seen().pop().unwrap().json();

    let mut resp_t2 = resp_t1.clone();
    resp_t2["input"].as_array_mut().unwrap().push(json!({
        "type": "function_call",
        "call_id": "call_resp_2",
        "name": "shell",
        "arguments": "{}"
    }));
    resp_t2["input"].as_array_mut().unwrap().push(json!({
        "type": "function_call_output",
        "call_id": "call_resp_2",
        "output": big_log
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &openai_headers,
                &serde_json::to_vec(&resp_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_resp_t2 = mock.seen().pop().unwrap().json();
    for i in 0..=2 {
        assert_eq!(
            sent_resp_t2["input"][i], sent_resp_t1["input"][i],
            "OpenAI Responses Turn 2 item {i} must match Turn 1 outbound prefix"
        );
    }

    // Stateful `previous_response_id` single-item `function_call_output` delta!
    let resp_delta = json!({
        "model": "gpt-5.4",
        "instructions": "You are Codex.",
        "previous_response_id": "resp_chain_01",
        "input": [
            {"type": "function_call_output", "call_id": "call_resp_delta", "output": big_log}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &openai_headers,
                &serde_json::to_vec(&resp_delta).unwrap()
            )
            .status(),
        200
    );
    let sent_delta = mock.seen().pop().unwrap().json();
    let delta_compacted = sent_delta["input"][0]["output"].as_str().unwrap();
    contains(delta_compacted, "ECONNREFUSED");
    let delta_recall_id = extract_recall_id(delta_compacted);

    // 4. Google Gemini multi-turn (unkeyed Turn 1 + keyed Turn 2 + plain user Turn 3).
    let gem_target = "/v1beta/models/gemini-2.5-pro:generateContent";
    let gem_t1 = json!({
        "systemInstruction": {"parts": [{"text": "You are Gemini."}]},
        "contents": [
            {"role": "user", "parts": [{"text": "Check service health."}]},
            {"role": "model", "parts": [
                {"thoughtSignature": "sig_gem_01", "functionCall": {"name": "run_shell", "args": {"command": "tail api.log"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "run_shell", "response": {"output": big_log}}}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                gem_target,
                &gemini_headers,
                &serde_json::to_vec(&gem_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_gem_t1 = mock.seen().pop().unwrap().json();
    let gem_t1_compacted =
        sent_gem_t1["contents"][2]["parts"][0]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap()
            .to_owned();

    let mut gem_t2 = gem_t1.clone();
    gem_t2["contents"].as_array_mut().unwrap().push(json!({
        "role": "model",
        "parts": [
            {"thoughtSignature": "sig_gem_02", "functionCall": {"id": "gem_call_2", "name": "get_orders", "args": {}}}
        ]
    }));
    gem_t2["contents"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "parts": [
            {"functionResponse": {"id": "gem_call_2", "name": "get_orders", "response": {"output": big_json}}}
        ]
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                gem_target,
                &gemini_headers,
                &serde_json::to_vec(&gem_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_gem_t2 = mock.seen().pop().unwrap().json();
    for i in 0..=2 {
        assert_eq!(
            sent_gem_t2["contents"][i], sent_gem_t1["contents"][i],
            "Gemini Turn 2 contents[{i}] must match Turn 1 outbound prefix byte-for-byte"
        );
    }
    let gem_t2_compacted =
        sent_gem_t2["contents"][4]["parts"][0]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap()
            .to_owned();

    let mut gem_t3 = gem_t2.clone();
    gem_t3["contents"].as_array_mut().unwrap().push(json!({
        "role": "model",
        "parts": [{"text": "Found ECONNREFUSED."}]
    }));
    gem_t3["contents"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "parts": [{"text": "Summarize root cause."}]
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                gem_target,
                &gemini_headers,
                &serde_json::to_vec(&gem_t3).unwrap()
            )
            .status(),
        200
    );
    let sent_gem_t3 = mock.seen().pop().unwrap().json();
    assert_eq!(
        sent_gem_t3["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
        gem_t1_compacted
    );
    assert_eq!(
        sent_gem_t3["contents"][4]["parts"][0]["functionResponse"]["response"]["output"],
        gem_t2_compacted
    );

    proxy.stop();

    // Exact recall round-trip: both observation IDs and Anthropic `--tool-use` archive raw bytes!
    assert_eq!(recall(root, &anth_id_1).stdout, big_log.as_bytes());
    assert_eq!(recall(root, &anth_id_2).stdout, big_json.as_bytes());
    assert_eq!(recall(root, &delta_recall_id).stdout, big_log.as_bytes());
    assert_eq!(
        recall(root, "--tool-use toolu_sticky_1").stdout,
        big_log.as_bytes()
    );
    assert_eq!(
        recall(root, "--tool-use toolu_sticky_2").stdout,
        big_json.as_bytes()
    );

    // Outbound PrefixTracker must report ZERO prefix drift across all 12 requests!
    let records = ledger(root);
    assert_eq!(records.len(), 12);
    for (idx, rec) in records.iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }
    // Sticky-only replay turns (Anthropic T3, Chat T3, Gemini T3) do NOT inflate `live_compacted`.
    assert_eq!(
        records
            .iter()
            .filter(|r| r.get("live_compacted").is_none())
            .count(),
        3
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.get("live_compacted").is_some())
            .count(),
        9
    );
    let report = stats(root);
    assert!(
        report["proxy"].get("prefix_drifts").is_none() || report["proxy"]["prefix_drifts"] == 0,
        "{report}"
    );
    // Exactly 9 newly compacted live-zone tool results (2 Anth + 2 Chat + 3 Resp + 2 Gem).
    assert_eq!(report["proxy"]["live_compacted"]["results"], 9);
}

#[test]
fn sticky_compaction_skips_commit_on_non_2xx_and_detects_real_prefix_mutation() {
    let mut call_num = 0usize;
    let (dir, mock, proxy) = session(
        move |_| {
            call_num += 1;
            if call_num == 1 {
                Reply::Json(
                    500,
                    json!({"type": "error", "error": {"type": "api_error", "message": "upstream 500"}}),
                )
            } else {
                ok_json()
            }
        },
        "--compact-live",
    );
    let root = dir.path();
    let big_log = live_structured_log_payload();
    let big_json = live_json_payload();
    let headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
        ("x-claude-code-session-id", "sess-err"),
    ];

    // Call 1 (500): compacts toolu_fail on the wire, but upstream fails -> must NOT commit sticky!
    let t1_fail = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": "Check logs."},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_fail", "name": "Bash", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_fail", "content": big_log}]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&t1_fail).unwrap()
            )
            .status(),
        500
    );
    assert!(
        mock.seen().pop().unwrap().json()["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap()
            .contains("[justless recall ")
    );

    // Call 2 (200): toolu_fail is now a prior turn -> must NOT replay because Call 1 failed!
    // Meanwhile toolu_ok in the live tail compacts and commits on 200.
    let mut t2 = t1_fail.clone();
    t2["messages"].as_array_mut().unwrap().push(json!({
        "role": "assistant",
        "content": [{"type": "tool_use", "id": "toolu_ok", "name": "Bash", "input": {}}]
    }));
    t2["messages"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "content": [{"type": "tool_result", "tool_use_id": "toolu_ok", "content": big_json}]
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&t2).unwrap()
            )
            .status(),
        200
    );
    let sent_t2 = mock.seen().pop().unwrap().json();
    assert_eq!(
        sent_t2["messages"][2]["content"][0]["content"], big_log,
        "failed 500 Turn 1 must never pollute sticky state"
    );
    contains(
        sent_t2["messages"][4]["content"][0]["content"]
            .as_str()
            .unwrap(),
        "[justless recall ",
    );

    // Call 3 (200): client mutates toolu_ok's raw text (same tool_use_id, different sha256) ->
    // sticky check MUST reject stale compaction and PrefixTracker MUST flag message[4] changed!
    let mut t3_mutated = t2.clone();
    t3_mutated["messages"][4]["content"][0]["content"] =
        json!(format!("{big_json}\nCLIENT_MUTATED_PREFIX"));
    t3_mutated["messages"].as_array_mut().unwrap().push(json!({
        "role": "assistant",
        "content": [{"type": "text", "text": "Next"}]
    }));
    t3_mutated["messages"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "content": "Continue"
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&t3_mutated).unwrap()
            )
            .status(),
        200
    );
    let sent_t3 = mock.seen().pop().unwrap().json();
    assert!(
        sent_t3["messages"][4]["content"][0]["content"]
            .as_str()
            .unwrap()
            .ends_with("CLIENT_MUTATED_PREFIX"),
        "sha256 mismatch must not replay stale sticky replacement"
    );

    proxy.stop();
    let records = ledger(root);
    assert_eq!(records.len(), 3);
    assert_eq!(records.iter().filter(|r| r["status"] == 500).count(), 1);
    let drifts: Vec<&Value> = records
        .iter()
        .filter_map(|r| r.get("prefix_drift"))
        .collect();
    assert_eq!(
        drifts,
        vec![&json!({"section": "message[4]", "reason": "changed"})]
    );
}

#[test]
fn anthropic_clearing_accounts_for_sticky_compacted_prior_results() {
    // Raw inbound prompt across 6 turns is ~140 KB (~35K tokens, far above floor 6000
    // and clear-at-least 5000), while actual outbound wire prompt after sticky + live
    // compaction is ~1.8K tokens (below floor 6000) -> clearing must NOT fire prematurely!
    let flags =
        "--compact-live --floor 6000 --clear-at-least 5000 --keep 2 --cold-after 0 --payback 1000";
    let (dir, mock, proxy) = session(|_| ok_json(), flags);
    let root = dir.path();
    let big_log = live_structured_log_payload();
    assert!(big_log.len() > 20_000);
    let headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
        ("x-claude-code-session-id", "sess-clearing-sticky"),
    ];

    let mut messages = vec![json!({"role": "user", "content": "Diagnose all six shards."})];
    for turn in 0..6 {
        let id = format!("toolu_clear_{turn:02}");
        messages.push(json!({
            "role": "assistant",
            "content": [
                {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": format!("tail shard_{turn}.log")}}
            ]
        }));
        messages.push(json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": id, "content": big_log}
            ]
        }));
        let body = json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 1024,
            "system": "You are a coding agent.",
            "messages": messages,
        });
        assert_eq!(
            proxy
                .send(
                    "POST",
                    "/v1/messages",
                    &headers,
                    &serde_json::to_vec(&body).unwrap()
                )
                .status(),
            200,
            "turn {turn}"
        );
        let forwarded = mock.seen().pop().unwrap();
        assert!(
            forwarded.header("anthropic-beta").is_none(),
            "turn {turn} should not trigger clearing on sticky-compacted ~1.8K-token wire prompt"
        );
        assert!(our_edit(&forwarded.json()).is_none(), "turn {turn}");
    }

    proxy.stop();
    let records = ledger(root);
    assert_eq!(records.len(), 6);
    for (idx, rec) in records.iter().enumerate() {
        assert_eq!(rec["mode"], "compact", "turn {idx}");
        assert_eq!(rec["reason"], "below-floor", "turn {idx}");
        assert!(
            rec.get("prefix_drift").is_none(),
            "turn {idx} drifted: {rec}"
        );
    }
    // Original raw logs remain recoverable via `--tool-use` archive!
    for turn in 0..6 {
        let out = recall(root, &format!("--tool-use toolu_clear_{turn:02}"));
        assert!(out.status.success());
        assert_eq!(out.stdout, big_log.as_bytes());
    }
}

#[test]
fn live_zone_compacts_json_envelope_unified_diff_csv_buildkit_and_middle_failures_with_exact_recall()
 {
    let (dir, mock, proxy) = session(|_| ok_json(), "--compact-live");
    let root = dir.path();
    let headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
    ];

    // 1. JSON tool-output envelope: valid JSON with compacted inner log + intact exit_code.
    let inner_log = live_structured_log_payload();
    let envelope = serde_json::to_string(&json!({
        "exit_code": 0,
        "status": "ok",
        "output": inner_log,
    }))
    .unwrap();
    let env_req = multi_turn_live_request("ok", "toolu_json_env", &envelope);
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&env_req).unwrap()
            )
            .status(),
        200
    );
    let sent_env = mock.seen().pop().unwrap().json();
    let env_compacted = sent_env["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap();
    let parsed_env: Value = serde_json::from_str(env_compacted)
        .unwrap_or_else(|e| panic!("envelope output must be valid JSON: {e}\n{env_compacted}"));
    assert_eq!(parsed_env["exit_code"], 0);
    assert_eq!(parsed_env["status"], "ok");
    let env_inner = parsed_env["output"].as_str().unwrap();
    contains(env_inner, "ECONNREFUSED");
    let env_id = extract_recall_id(env_inner);
    assert_eq!(recall(root, &env_id).stdout, envelope.as_bytes());

    // 2. Unified diff: per-file +A/-D + @@ hunk headers + exact [LA-LB] spans verified via `recall --from --to`.
    let mut diff_payload = String::new();
    for f in 0..6 {
        diff_payload.push_str(&format!("diff --git a/src/mod_{f}.rs b/src/mod_{f}.rs\n"));
        diff_payload.push_str("index 1111111..2222222 100644\n");
        diff_payload.push_str(&format!("--- a/src/mod_{f}.rs\n+++ b/src/mod_{f}.rs\n"));
        for h in 0..3 {
            let line = 20 + h * 50;
            diff_payload.push_str(&format!(
                "@@ -{line},8 +{line},14 @@ pub fn handler_{f}_{h}() {{\n"
            ));
            diff_payload.push_str("     let before = true;\n");
            for k in 0..5 {
                diff_payload.push_str(&format!("-    old_call_{f}_{h}_{k}();\n"));
            }
            for k in 0..11 {
                diff_payload.push_str(&format!("+    new_call_{f}_{h}_{k}(val);\n"));
            }
            diff_payload.push_str("     let after = true;\n");
        }
    }
    assert!(diff_payload.len() > 8192);
    let diff_req = multi_turn_live_request("ok", "toolu_diff", &diff_payload);
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&diff_req).unwrap()
            )
            .status(),
        200
    );
    let sent_diff = mock.seen().pop().unwrap().json();
    let diff_compacted = sent_diff["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap();
    contains(diff_compacted, "[diff: 6 files, +198/-90, 18 hunks");
    contains(diff_compacted, "src/mod_0.rs (+33/-15)");
    let diff_id = extract_recall_id(diff_compacted);
    assert_eq!(recall(root, &diff_id).stdout, diff_payload.as_bytes());
    // Extract a real `[LA-LB]` hunk span and verify `justless recall <id> --from A --to B`!
    let hunk_summary = diff_compacted
        .lines()
        .find(|line| line.starts_with("  @@ ") && line.contains("handler_0_1"))
        .expect("handler_0_1 hunk summary line");
    let (from_s, to_s) = hunk_summary
        .rsplit_once("[L")
        .and_then(|(_, rest)| rest.strip_suffix(']'))
        .and_then(|span| span.split_once("-L"))
        .expect("[LA-LB] span");
    let ranged = justless(root, &["recall", &diff_id, "--from", from_s, "--to", to_s]);
    assert!(ranged.status.success(), "{}", text(&ranged.stderr));
    let ranged_text = text(&ranged.stdout);
    assert!(
        ranged_text.starts_with("@@ -70,8 +70,14 @@ pub fn handler_0_1()"),
        "{ranged_text}"
    );
    assert!(ranged_text.trim_end().ends_with("let after = true;"));

    // 3. CSV payload -> csvview + exact recall.
    let mut csv_payload = String::from("id,service,region,env,status,latency_ms,owner\n");
    for i in 0..260 {
        csv_payload.push_str(&format!(
            "{i},orders-api,us-east-1,production,healthy,{},platform\n",
            12 + (i % 45)
        ));
    }
    let csv_req = multi_turn_live_request("ok", "toolu_csv", &csv_payload);
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&csv_req).unwrap()
            )
            .status(),
        200
    );
    let csv_compacted = mock.seen().pop().unwrap().json()["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&csv_compacted, "orders-api");
    let csv_id = extract_recall_id(&csv_compacted);
    assert_eq!(recall(root, &csv_id).stdout, csv_payload.as_bytes());

    // 4. BuildKit failing build log -> buildkit view + preserved error + exact recall.
    let mut bk_payload =
        String::from("#0 building with \"default\" instance using docker driver\n");
    bk_payload.push_str("#1 [internal] load build definition from Dockerfile\n#1 DONE 0.1s\n");
    bk_payload.push_str("#2 [builder 1/3] FROM docker.io/library/rust:1.91-slim\n#2 CACHED\n");
    bk_payload.push_str("#3 [builder 2/3] RUN cargo build --release\n");
    for i in 0..220 {
        bk_payload.push_str(&format!(
            "#3 1.{i:03}    Compiling worker_dep_{i:03} v0.1.{i} (/usr/local/cargo/registry/src/dep_{i:03})\n"
        ));
    }
    bk_payload.push_str("#3 14.20 error[E0425]: cannot find value `missing_token` in this scope\n");
    bk_payload.push_str("#3 ERROR: process \"/bin/sh -c cargo build --release\" did not complete successfully: exit code: 101\n");
    bk_payload.push_str("------\n > [builder 2/3] RUN cargo build --release:\n14.20 error[E0425]: cannot find value `missing_token` in this scope\n------\n");
    let bk_req = multi_turn_live_request("ok", "toolu_bk", &bk_payload);
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&bk_req).unwrap()
            )
            .status(),
        200
    );
    let bk_compacted = mock.seen().pop().unwrap().json()["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&bk_compacted, "missing_token");
    let bk_id = extract_recall_id(&bk_compacted);
    assert_eq!(recall(root, &bk_id).stdout, bk_payload.as_bytes());

    // 5. Middle-failure compiler/test output -> failure lines + context survive + exact recall.
    let mut test_payload = String::new();
    for i in 0..200 {
        test_payload.push_str(&format!("test suite::unit_case_{i:03} ... ok\n"));
    }
    test_payload.push_str("---- billing::tests::reject_negative_total stdout ----\n");
    test_payload.push_str(
        "thread 'billing::tests::reject_negative_total' panicked at src/billing.rs:88:9:\n",
    );
    test_payload.push_str("assertion `left == right` failed: invoice total must not be negative\n");
    test_payload.push_str("  left: -42\n");
    test_payload.push_str(" right: 0\n");
    for i in 200..400 {
        test_payload.push_str(&format!("test suite::unit_case_{i:03} ... ok\n"));
    }
    test_payload.push_str("test result: FAILED. 400 passed; 1 failed; 0 ignored\n");
    assert!(test_payload.len() > 12_000);
    let test_req = multi_turn_live_request("ok", "toolu_mid_fail", &test_payload);
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&test_req).unwrap()
            )
            .status(),
        200
    );
    let test_compacted = mock.seen().pop().unwrap().json()["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&test_compacted, "panicked at src/billing.rs:88:9");
    contains(&test_compacted, "invoice total must not be negative");
    contains(&test_compacted, "left: -42");
    contains(&test_compacted, "test result: FAILED");
    let test_id = extract_recall_id(&test_compacted);
    assert_eq!(recall(root, &test_id).stdout, test_payload.as_bytes());

    proxy.stop();
}

#[test]
fn live_zone_outlines_source_and_markdown_reads_sticky_across_turns_and_recalls_ranges() {
    let (dir, mock, proxy) = session(|_| ok_json(), "--compact-live");
    let root = dir.path();
    let anth_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
        ("x-claude-code-session-id", "sess-source-outline"),
    ];
    let openai_headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-test"),
    ];

    // Large Rust source file (raw + Claude Code `123→` guttered variant with starting offset L41).
    let mut rust_src = String::from(concat!(
        "use std::collections::HashMap;\n",
        "use std::fmt;\n",
        "use std::io;\n\n",
        "pub struct LedgerAccount {\n",
        "    pub id: String,\n",
        "    pub balance_cents: i64,\n",
        "}\n\n",
    ));
    for i in 0..28 {
        rust_src.push_str(&format!(
            "pub fn apply_ledger_entry_{i:02}(acct: &mut LedgerAccount, delta_cents: i64) -> i64 {{\n\
                 let next = acct.balance_cents.saturating_add(delta_cents);\n\
                 let fee = if delta_cents > 10_000 {{ {i} + 5 }} else {{ 0 }};\n\
                 let settled = next.saturating_sub(fee);\n\
                 let note = format!(\"acct={{}}#entry-{i:02}={{settled}}\", acct.id);\n\
                 let _ = note.len();\n\
                 acct.balance_cents = settled;\n\
                 settled\n\
             }}\n\n"
        ));
    }
    assert!(rust_src.len() > 10_000);

    let mut rust_arrow_offset = String::new();
    for (idx, line) in rust_src.split_inclusive('\n').enumerate() {
        rust_arrow_offset.push_str(&format!("{:>6}→{line}", 41 + idx));
    }

    // Large TypeScript source with `   123 | ` pipe gutter.
    let mut ts_src = String::from(
        "import { Router } from 'express';\n\
         import { AuthContext } from './auth';\n\
         import { AuditLog } from './audit';\n\n\
         export interface PaymentIntent {\n\
           intentId: string;\n\
           amountCents: number;\n\
         }\n\n",
    );
    for i in 0..26 {
        ts_src.push_str(&format!(
            "export async function handlePaymentStage{i:02}(ctx: AuthContext, intent: PaymentIntent): Promise<number> {{\n\
               const gross = intent.amountCents + {i} * 15;\n\
               const fee = Math.round(gross * 0.025) + 25;\n\
               const refKey = `${{ctx.tenantId}}:${{intent.intentId}}:stage-{i:02}`;\n\
               if (!refKey) {{ throw new Error('missing ref'); }}\n\
               return gross + fee;\n\
             }}\n\n"
        ));
    }
    let mut ts_pipe = String::new();
    for (idx, line) in ts_src.split_inclusive('\n').enumerate() {
        ts_pipe.push_str(&format!("{:>5} | {line}", 1 + idx));
    }
    assert!(ts_pipe.len() > 9_000);

    // Large Python source & large Markdown document.
    let mut py_src = String::from(
        "import json\n\
         from dataclasses import dataclass\n\n\
         @dataclass\n\
         class SettlementBatch:\n\
             batch_id: str\n\
             total_cents: int\n\n",
    );
    for i in 0..28 {
        py_src.push_str(&format!(
            "def settle_partition_{i:02}(batches: list[SettlementBatch], fee_bps: int) -> int:\n\
                 gross = sum(item.total_cents for item in batches)\n\
                 fee = (gross * fee_bps) // 10000 + {i}\n\
                 summary = json.dumps({{'partition': {i}, 'batches': len(batches)}})\n\
                 if not summary:\n\
                     raise RuntimeError('empty summary')\n\
                 return gross - fee\n\n"
        ));
    }
    assert!(py_src.len() > 8_500);

    let mut md_doc =
        String::from("# Deployment Runbook\n\nProduction checklist for local proxy rollouts.\n\n");
    for i in 0..24 {
        md_doc.push_str(&format!("## Phase {i:02}: Verification Gate {i:02}\n\n"));
        for p in 0..5 {
            md_doc.push_str(&format!(
                "Step {p} of phase {i:02}: verify deterministic prefix alignment, zero outbound telemetry, and lossless observation archive round-trips before proceeding.\n\n"
            ));
        }
    }
    assert!(md_doc.len() > 16_000);

    // Turn 1 (Anthropic): Read raw Rust + offset-guttered Rust (`41→`).
    let anth_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": "Inspect ledger implementation."},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_rs_raw", "name": "Read", "input": {"file_path": "src/ledger.rs"}},
                {"type": "tool_use", "id": "toolu_rs_off", "name": "Read", "input": {"file_path": "src/ledger_window.rs"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_rs_raw", "content": rust_src},
                {"type": "tool_result", "tool_use_id": "toolu_rs_off", "content": rust_arrow_offset}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_t1 = mock.seen().pop().unwrap().json();
    let rs_outline = sent_t1["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let rs_off_outline = sent_t1["messages"][2]["content"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&rs_outline, "[outline: src/ledger.rs · ");
    contains(&rs_outline, "struct LedgerAccount");
    contains(&rs_outline, "apply_ledger_entry_00");
    contains(&rs_outline, " --from A --to B · compacted ");
    contains(&rs_off_outline, "[outline: src/ledger_window.rs · L41-L");
    contains(&rs_off_outline, "L45-48 struct LedgerAccount");
    assert!(rs_outline.len() <= 4096 && rs_off_outline.len() <= 4096);

    let rs_id = extract_recall_id(&rs_outline);
    let rs_off_id = extract_recall_id(&rs_off_outline);

    // Turn 2 (Anthropic): Sticky replay of Turn 1 + live Markdown outline!
    let mut anth_t2 = anth_t1.clone();
    anth_t2["messages"][2]["content"][1]["cache_control"] = json!({"type": "ephemeral"});
    anth_t2["messages"].as_array_mut().unwrap().push(json!({
        "role": "assistant",
        "content": [{"type": "tool_use", "id": "toolu_md_doc", "name": "Read", "input": {"file_path": "docs/runbook.md"}}]
    }));
    anth_t2["messages"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "content": [{"type": "tool_result", "tool_use_id": "toolu_md_doc", "content": md_doc}]
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_t2 = mock.seen().pop().unwrap().json();
    assert_eq!(
        sent_t2["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap(),
        rs_outline,
        "Turn 2 must replay Turn 1's Rust outline byte-for-byte"
    );
    assert_eq!(
        sent_t2["messages"][2]["content"][1]["content"]
            .as_str()
            .unwrap(),
        rs_off_outline,
        "Turn 2 must replay Turn 1's offset Rust outline byte-for-byte"
    );
    let md_outline = sent_t2["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&md_outline, "[outline: docs/runbook.md · ");
    contains(&md_outline, "h1 Deployment Runbook");
    contains(&md_outline, "h2 Phase 00: Verification Gate 00");
    let md_id = extract_recall_id(&md_outline);

    // OpenAI Chat: TypeScript read with `   123 | ` pipe gutter + `TargetFile`.
    let chat_ts = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_ts_1",
                "type": "function",
                "function": {"name": "read_file", "arguments": "{\"TargetFile\":\"src/payments.ts\"}"}
            }]},
            {"role": "tool", "tool_call_id": "call_ts_1", "content": ts_pipe}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &openai_headers,
                &serde_json::to_vec(&chat_ts).unwrap()
            )
            .status(),
        200
    );
    let ts_outline = mock.seen().pop().unwrap().json()["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&ts_outline, "[outline: src/payments.ts · ");
    contains(&ts_outline, "interface PaymentIntent");
    contains(&ts_outline, "handlePaymentStage00");
    let ts_id = extract_recall_id(&ts_outline);

    // OpenAI Responses: Python read with `AbsolutePath`.
    let resp_py = json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "function_call", "call_id": "call_py_1", "name": "view_file", "arguments": "{\"AbsolutePath\":\"/workspace/src/settle.py\"}"},
            {"type": "function_call_output", "call_id": "call_py_1", "output": py_src}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &openai_headers,
                &serde_json::to_vec(&resp_py).unwrap()
            )
            .status(),
        200
    );
    let py_outline = mock.seen().pop().unwrap().json()["input"][1]["output"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&py_outline, "[outline: /workspace/src/settle.py · ");
    contains(&py_outline, "class SettlementBatch");
    contains(&py_outline, "settle_partition_00");
    let py_id = extract_recall_id(&py_outline);

    proxy.stop();

    // Exact byte-for-byte recall round-trips (including original gutters!).
    assert_eq!(recall(root, &rs_id).stdout, rust_src.as_bytes());
    assert_eq!(
        recall(root, &rs_off_id).stdout,
        rust_arrow_offset.as_bytes()
    );
    assert_eq!(recall(root, &md_id).stdout, md_doc.as_bytes());
    assert_eq!(recall(root, &ts_id).stdout, ts_pipe.as_bytes());
    assert_eq!(recall(root, &py_id).stdout, py_src.as_bytes());

    // Verify `justless recall <id> --from A --to B` retrieves exact symbol lines from `rs_outline`!
    let struct_range = justless(root, &["recall", &rs_id, "--from", "5", "--to", "8"]);
    assert!(
        struct_range.status.success(),
        "{}",
        text(&struct_range.stderr)
    );
    assert_eq!(
        text(&struct_range.stdout),
        "pub struct LedgerAccount {\n    pub id: String,\n    pub balance_cents: i64,\n}\n"
    );

    // Zero prefix drift across Anthropic Turn 1 -> Turn 2!
    let records = ledger(root);
    for (idx, rec) in records.iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }
}

#[test]
fn live_zone_compacts_playwright_html_dom_snapshots_and_rejects_non_html_code() {
    let (dir, mock, proxy) = session(|_| ok_json(), "--compact-live");
    let root = dir.path();
    let headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
    ];

    let mut html_doc = String::from(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n\
         <meta charset=\"utf-8\">\n<title>Playwright Checkout App</title>\n<style>\n",
    );
    for i in 0..95 {
        html_doc.push_str(&format!(
            ".tw-gen-{i:03} {{ display: flex; padding: {i}px; background: #0f172a; }}\n"
        ));
    }
    html_doc.push_str("</style>\n<script>\n");
    for i in 0..95 {
        html_doc.push_str(&format!(
            "window.__HYDRATE_{i:03}__ = (a, b) => a < b ? a + {i} : b;\n"
        ));
    }
    let img_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJ".repeat(55);
    html_doc.push_str(&format!(
        "</script>\n</head>\n<body class=\"min-h-screen bg-slate-950 text-slate-100 antialiased\">\n\
         <!-- hydration boundary -->\n\
         <noscript>JavaScript required</noscript>\n\
         <div class=\"flex flex-col min-h-screen max-w-6xl mx-auto px-6 py-8 gap-6\" style=\"background:#020617\" data-track-id=\"trk-99\">\n\
           <header>\n\
             <h1>Checkout App</h1>\n\
             <nav aria-label=\"Main links\"><a href=\"/cart\" data-testid=\"nav-cart\">Cart</a></nav>\n\
           </header>\n\
           <main>\n\
             <div role=\"alert\" class=\"error-banner\" data-testid=\"checkout-error\">Payment declined: expired card</div>\n\
             <form action=\"/checkout\" method=\"post\" data-testid=\"checkout-form\">\n\
               <input id=\"card\" name=\"card\" type=\"text\" placeholder=\"4242\" aria-label=\"Card number\" data-testid=\"card-input\" required>\n\
               <button type=\"submit\" data-testid=\"pay-now\" aria-label=\"Pay now\"><svg viewBox=\"0 0 16 16\"><path d=\"M1 8h14\"/></svg>Pay $49.00</button>\n\
             </form>\n\
             <img alt=\"Brand mark\" src=\"data:image/png;base64,{img_b64}\">\n\
           </main>\n\
         </div>\n</body>\n</html>\n"
    ));
    assert!(html_doc.len() > 15_000);

    // 1. Raw HTML snapshot (Playwright / browser MCP)
    let raw_req = multi_turn_live_request("ok", "toolu_html_raw", &html_doc);
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&raw_req).unwrap()
            )
            .status(),
        200
    );
    let sent_html = mock.seen().pop().unwrap().json()["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let saved_pct = (html_doc.len() - sent_html.len()) * 100 / html_doc.len();
    assert!(
        saved_pct > 70,
        "expected >70% HTML savings, got {saved_pct}% ({} -> {})",
        html_doc.len(),
        sent_html.len()
    );
    contains(&sent_html, "[html: compact DOM]");
    contains(&sent_html, "<title>Playwright Checkout App</title>");
    contains(&sent_html, "<h1>Checkout App</h1>");
    contains(&sent_html, "aria-label=\"Main links\"");
    contains(&sent_html, "href=\"/cart\"");
    contains(&sent_html, "data-testid=\"checkout-error\"");
    contains(&sent_html, "Payment declined: expired card");
    contains(&sent_html, "data-testid=\"card-input\"");
    contains(&sent_html, "aria-label=\"Card number\"");
    contains(&sent_html, "data-testid=\"pay-now\"");
    contains(&sent_html, "[svg] Pay $49.00");
    contains(&sent_html, "src=\"[data-uri]\"");
    assert!(!sent_html.contains("__HYDRATE_000__"));
    assert!(!sent_html.contains("tw-gen-"));
    assert!(!sent_html.contains("iVBORw0KGgo"));
    assert!(!sent_html.contains("data-track-id"));
    assert!(!sent_html.contains("style="));
    let raw_html_id = extract_recall_id(&sent_html);

    // 2. JSON-wrapped HTML tool envelope `{"url": ..., "html": "<!DOCTYPE html>..."}`
    let env_payload = serde_json::to_string(&json!({
        "url": "https://shop.example/checkout",
        "html": html_doc
    }))
    .unwrap();
    let env_req = multi_turn_live_request("ok", "toolu_html_env", &env_payload);
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&env_req).unwrap()
            )
            .status(),
        200
    );
    let sent_env_str = mock.seen().pop().unwrap().json()["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let parsed_env: Value = serde_json::from_str(&sent_env_str).expect("valid JSON envelope");
    assert_eq!(parsed_env["url"], "https://shop.example/checkout");
    let inner_dom = parsed_env["html"].as_str().unwrap();
    contains(inner_dom, "[html: compact DOM]");
    contains(inner_dom, "Payment declined: expired card");
    let env_html_id = extract_recall_id(inner_dom);

    // 3. Non-HTML payloads (Rust generics, JSX/TSX, plain prose) are NEVER misclassified as HTML.
    let mut rust_generics = String::new();
    for i in 0..90 {
        rust_generics.push_str(&format!(
            "pub fn collect_{i:02}<T>(x: Vec<Option<Result<Box<T>, String>>>) -> Vec<Option<String>> {{ let _ = x; Vec::new() }}\n"
        ));
    }
    let mut jsx_src = String::from(
        "import React from 'react';\nexport function Panel() {\n  return (<section className=\"p-4\">\n",
    );
    for i in 0..160 {
        jsx_src.push_str(&format!(
            "    <div key={{row_{i}}} onClick={{() => select({i})}}><Badge label={{lbl_{i}}} /></div>\n"
        ));
    }
    jsx_src.push_str("  </section>);\n}\n");
    let prose = "Modern browsers parse <main>, <nav>, <section>, and <form> landmarks while keeping plain prose readable.\n".repeat(120);

    for (id, payload) in [
        ("toolu_nonhtml_rust", &rust_generics),
        ("toolu_nonhtml_jsx", &jsx_src),
        ("toolu_nonhtml_prose", &prose),
    ] {
        let req = multi_turn_live_request("ok", id, payload);
        assert_eq!(
            proxy
                .send(
                    "POST",
                    "/v1/messages",
                    &headers,
                    &serde_json::to_vec(&req).unwrap()
                )
                .status(),
            200
        );
        let compacted = mock.seen().pop().unwrap().json()["messages"][4]["content"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            !compacted.contains("[html: compact DOM]"),
            "{id} was misclassified as HTML:\n{compacted}"
        );
    }

    proxy.stop();

    // Exact byte-for-byte recall round-trips for both raw HTML and JSON-wrapped HTML!
    assert_eq!(recall(root, &raw_html_id).stdout, html_doc.as_bytes());
    assert_eq!(recall(root, &env_html_id).stdout, env_payload.as_bytes());
}

#[test]
fn live_zone_compacts_search_listing_lint_and_test_outputs_across_providers_with_sticky_replay() {
    let (dir, mock, proxy) = session(|_| ok_json(), "--compact-live");
    let root = dir.path();
    let anth_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
    ];
    let openai_headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-test"),
    ];
    let gemini_headers = [
        ("content-type", "application/json"),
        ("x-goog-api-key", "gem-test"),
    ];

    // 1. Multi-file ripgrep output (~12 KB)
    let mut grep_raw = String::new();
    let files = [
        "crates/billing/src/invoice.rs",
        "crates/billing/src/ledger.rs",
        "crates/billing/src/checkout.rs",
        "crates/billing/src/settlement.rs",
        "crates/billing/src/webhooks.rs",
    ];
    for i in 0..115 {
        let file = files[i % files.len()];
        let ln = 10 + (i / files.len()) * 6;
        grep_raw.push_str(&format!(
            "{file}:{ln}:    let settled = dispatch_settlement_entry(ctx, account_id, invoice_id, amount_cents)?;\n"
        ));
    }
    assert!(grep_raw.len() > 11_000);

    // 2. `cargo test` with 150 passing tests + 1 failure (> 9 KB)
    let mut cargo_test_raw = String::from(
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.42s\n\
         \x20    Running unittests src/lib.rs (target/debug/deps/billing-a1b2c3d4)\n\n\
         running 151 tests\n",
    );
    for i in 0..150 {
        cargo_test_raw.push_str(&format!(
            "test billing::settlement::test_valid_case_{i:03} ... ok\n"
        ));
    }
    cargo_test_raw.push_str(
        "test billing::settlement::test_negative_refund ... FAILED\n\n\
         failures:\n\n\
         ---- billing::settlement::test_negative_refund stdout ----\n\
         thread 'billing::settlement::test_negative_refund' panicked at crates/billing/src/settlement.rs:88:9:\n\
         assertion `left == right` failed\n  \
           left: -500\n \
          right: 0\n\n\
         failures:\n    \
         billing::settlement::test_negative_refund\n\n\
         test result: FAILED. 150 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.25s\n",
    );
    assert!(cargo_test_raw.len() > 8_192);

    // 3. `find` listing (~9 KB)
    let mut find_raw = String::new();
    let dirs = [
        "crates/api/src/handlers",
        "crates/api/src/models",
        "crates/worker/src/jobs",
        "web/src/components/checkout",
        "docs/runbooks",
    ];
    for i in 0..190 {
        let d = dirs[i % dirs.len()];
        let ext = if d.starts_with("web/") {
            "tsx"
        } else if d.starts_with("docs/") {
            "md"
        } else {
            "rs"
        };
        find_raw.push_str(&format!("{d}/settlement_module_unit_{i:03}.{ext}\n"));
    }
    assert!(find_raw.len() > 8_500);

    // 4. `cargo clippy` output (~11 KB)
    let mut clippy_raw = String::from("    Checking billing v0.1.0 (/workspace/crates/billing)\n");
    clippy_raw.push_str(
        "error[E0308]: mismatched types\n \
         --> src/ledger.rs:42:12\n  \
          |\n\
         42 |     return \"invalid\";\n  \
          |            ^^^^^^^^^ expected `i64`, found `&str`\n\n",
    );
    for i in 0..50 {
        clippy_raw.push_str(&format!(
            "warning: unneeded `return` statement\n \
             --> src/handler_{:02}.rs:{}:5\n  \
              |\n\
             {} |     return total_cents;\n  \
              |     ^^^^^^^^^^^^^^^^^^^\n  \
              |\n  \
              = note: `#[warn(clippy::needless_return)]` on by default\n\n",
            i % 6,
            10 + i * 4,
            10 + i * 4
        ));
    }
    clippy_raw.push_str(
        "warning: `billing` (lib) generated 50 warnings\n\
         error: could not compile `billing` (lib) due to 1 previous error; 50 warnings emitted\n",
    );
    assert!(clippy_raw.len() > 9_000);

    // 5. `pytest` output with 50 passed + 1 failed (~9 KB)
    let mut pytest_raw = String::from(
        "============================= test session starts ==============================\n\
         platform darwin -- Python 3.12.4, pytest-8.3.2\n\
         collected 51 items\n\n",
    );
    for i in 0..50 {
        pytest_raw.push_str(&format!(
            "tests/test_billing_settlement_pipeline.py::test_valid_settlement_case_{i:03} PASSED [ {:>2}%]\n",
            i * 2
        ));
    }
    pytest_raw.push_str(
        "tests/test_billing_settlement_pipeline.py::test_currency_overflow FAILED [100%]\n\n\
         =================================== FAILURES ===================================\n\
         ___________________________ test_currency_overflow _____________________________\n\n\
         \x20   def test_currency_overflow():\n\
         >       assert convert_cents(100, 'JPY') == 1000\n\
         E       AssertionError: assert 100 == 1000\n\n",
    );
    for i in 0..45 {
        pytest_raw.push_str(&format!(
            "  File \"/usr/lib/python3.12/site-packages/framework/mw_{i:02}.py\", line {}, in call\n    return nxt()\n",
            100 + i
        ));
    }
    pytest_raw.push_str(
        "tests/test_billing_settlement_pipeline.py:142: AssertionError\n\
         =========================== short test summary info ============================\n\
         FAILED tests/test_billing_settlement_pipeline.py::test_currency_overflow - AssertionError: assert 100 == 1000\n\
         ========================= 1 failed, 50 passed in 0.48s =========================\n",
    );
    assert!(pytest_raw.len() > 8_192);

    // 6. `go test` output (~9 KB)
    let mut go_test_raw = String::new();
    for i in 0..90 {
        go_test_raw.push_str(&format!(
            "=== RUN   TestBillingSettlementPipelineCase{i:03}\n--- PASS: TestBillingSettlementPipelineCase{i:03} (0.00s)\n"
        ));
    }
    go_test_raw.push_str(
        "=== RUN   TestNegativeRefund\n\
         \x20   settlement_test.go:74: expected 0, got -500\n\
         --- FAIL: TestNegativeRefund (0.01s)\n\
         FAIL\n\
         FAIL\tgithub.com/acme/billing/settlement\t0.142s\n",
    );
    for i in 0..12 {
        go_test_raw.push_str(&format!(
            "ok  \tgithub.com/acme/billing/pkg{i:02}\t0.015s\n"
        ));
    }
    assert!(go_test_raw.len() > 8_192);

    // Anthropic Turn 1: live compact Grep + cargo test
    let anth_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": "Investigate settlement failures."},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_grep_1", "name": "Grep", "input": {"pattern": "dispatch_settlement_entry"}},
                {"type": "tool_use", "id": "tu_cargo_1", "name": "Bash", "input": {"command": "cargo test"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_grep_1", "content": grep_raw},
                {"type": "tool_result", "tool_use_id": "tu_cargo_1", "content": cargo_test_raw}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_t1 = mock.seen().pop().unwrap().json();
    let grep_out = sent_t1["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let cargo_out = sent_t1["messages"][2]["content"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&grep_out, "search: 115 matches in 5 files");
    assert!(!grep_out.contains("[stdout:"), "{grep_out}");
    assert!((grep_raw.len() - grep_out.len()) * 100 / grep_raw.len() >= 70);
    contains(&cargo_out, "billing::settlement::test_negative_refund");
    contains(&cargo_out, "150 passed; 1 failed");
    assert!(!cargo_out.contains("[stdout:"), "{cargo_out}");
    assert!((cargo_test_raw.len() - cargo_out.len()) * 100 / cargo_test_raw.len() >= 70);
    let grep_id = extract_recall_id(&grep_out);
    let cargo_id = extract_recall_id(&cargo_out);

    // Anthropic Turn 2: StickyCache replays Turn 1 byte-for-byte + live compacts Glob + clippy!
    let mut anth_t2 = anth_t1.clone();
    anth_t2["messages"].as_array_mut().unwrap().push(json!({
        "role": "assistant",
        "content": [
            {"type": "tool_use", "id": "tu_find_2", "name": "Glob", "input": {"pattern": "**/*"}},
            {"type": "tool_use", "id": "tu_clippy_2", "name": "Bash", "input": {"command": "cargo clippy"}}
        ]
    }));
    anth_t2["messages"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "content": [
            {"type": "tool_result", "tool_use_id": "tu_find_2", "content": find_raw},
            {"type": "tool_result", "tool_use_id": "tu_clippy_2", "content": clippy_raw}
        ]
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_t2 = mock.seen().pop().unwrap().json();
    assert_eq!(
        sent_t2["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap(),
        grep_out,
        "Turn 2 must replay Turn 1 grep output byte-for-byte"
    );
    assert_eq!(
        sent_t2["messages"][2]["content"][1]["content"]
            .as_str()
            .unwrap(),
        cargo_out,
        "Turn 2 must replay Turn 1 cargo test output byte-for-byte"
    );
    let find_out = sent_t2["messages"][4]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let clippy_out = sent_t2["messages"][4]["content"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&find_out, "listing: 190 entries in 5 directories");
    assert!((find_raw.len() - find_out.len()) * 100 / find_raw.len() >= 70);
    contains(&clippy_out, "error E0308 ×1");
    contains(&clippy_out, "warning clippy::needless_return ×50");
    assert!((clippy_raw.len() - clippy_out.len()) * 100 / clippy_raw.len() >= 70);
    let find_id = extract_recall_id(&find_out);
    let clippy_id = extract_recall_id(&clippy_out);

    // OpenAI Chat: pytest with embedded traceback
    let chat_req = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_pytest", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"pytest\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_pytest", "content": pytest_raw}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &openai_headers,
                &serde_json::to_vec(&chat_req).unwrap()
            )
            .status(),
        200
    );
    let pytest_out = mock.seen().pop().unwrap().json()["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&pytest_out, "test_currency_overflow");
    contains(&pytest_out, "AssertionError");
    contains(&pytest_out, "50 passed");
    assert!(!pytest_out.contains("[stdout:"), "{pytest_out}");
    let pytest_id = extract_recall_id(&pytest_out);

    // OpenAI Responses: go test
    let resp_req = json!({
        "model": "gpt-5.4",
        "input": [
            {"type": "function_call", "call_id": "call_go", "name": "shell", "arguments": "{\"command\":\"go test -v ./...\"}" },
            {"type": "function_call_output", "call_id": "call_go", "output": go_test_raw}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &openai_headers,
                &serde_json::to_vec(&resp_req).unwrap()
            )
            .status(),
        200
    );
    let go_out = mock.seen().pop().unwrap().json()["input"][1]["output"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&go_out, "TestNegativeRefund");
    contains(&go_out, "settlement_test.go:74");
    contains(&go_out, "12 passed package(s)");
    assert!(!go_out.contains("[stdout:"), "{go_out}");
    let go_id = extract_recall_id(&go_out);

    // Gemini: ripgrep search
    let gem_req = json!({
        "contents": [
            {"role": "model", "parts": [{"functionCall": {"id": "gem_rg", "name": "grep", "args": {"pattern": "dispatch"}}}]},
            {"role": "function", "parts": [{"functionResponse": {"id": "gem_rg", "name": "grep", "response": {"output": grep_raw}}}]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1beta/models/gemini-2.5-pro:generateContent",
                &gemini_headers,
                &serde_json::to_vec(&gem_req).unwrap()
            )
            .status(),
        200
    );
    let gem_out = mock.seen().pop().unwrap().json()["contents"][1]["parts"][0]["functionResponse"]
        ["response"]["output"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&gem_out, "search: 115 matches in 5 files");
    assert!(!gem_out.contains("[stdout:"), "{gem_out}");

    proxy.stop();

    // Byte-for-byte recall verification across every compacted tool output!
    assert_eq!(recall(root, &grep_id).stdout, grep_raw.as_bytes());
    assert_eq!(recall(root, &cargo_id).stdout, cargo_test_raw.as_bytes());
    assert_eq!(recall(root, &find_id).stdout, find_raw.as_bytes());
    assert_eq!(recall(root, &clippy_id).stdout, clippy_raw.as_bytes());
    assert_eq!(recall(root, &pytest_id).stdout, pytest_raw.as_bytes());
    assert_eq!(recall(root, &go_id).stdout, go_test_raw.as_bytes());

    // Extract the actual emitted `[LA-LB]` pointer for the failing test and verify
    // `justless recall <id> --from A --to B` retrieves those exact panic lines!
    let fail_line = cargo_out
        .lines()
        .find(|l| l.contains("billing::settlement::test_negative_refund"))
        .expect("failure line in compacted cargo test output");
    let (_, after_open) = fail_line
        .rsplit_once("[L")
        .expect("emitted [LA-LB] pointer");
    let span = after_open.split(']').next().unwrap();
    let (from_s, to_s) = span.split_once("-L").unwrap_or((span, span));
    let range = justless(root, &["recall", &cargo_id, "--from", from_s, "--to", to_s]);
    assert!(range.status.success(), "{}", text(&range.stderr));
    contains(
        &text(&range.stdout),
        "panicked at crates/billing/src/settlement.rs:88:9",
    );

    // Zero prefix drift across Anthropic Turn 1 -> Turn 2!
    let records = ledger(root);
    for (idx, rec) in records.iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }
}

#[test]
fn gemini_multi_turn_parity_fifo_keyed_thoughts_env_guard_structured_object_and_mask_round_trip() {
    let gemini_reply = |req: &Message| {
        if req.target().contains("streamGenerateContent") {
            stream(vec![
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Analyzed.\"}]},\"finishReason\":\"STOP\"}]}\n\n"
                    .into(),
            ])
        } else {
            Reply::Json(
                200,
                json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}}]}),
            )
        }
    };
    let (dir, mock, proxy) = session(gemini_reply, "--compact-live");
    let root = dir.path();
    let headers = [
        ("content-type", "application/json"),
        ("x-goog-api-key", "AIza-parity-test"),
    ];

    // Large Rust source (> 9 KB) for unkeyed FIFO outline with `"file"` arg.
    let mut rs_src = String::from(
        "use std::collections::HashMap;\n\n\
         pub struct SettlementLedger {\n\
         \x20   pub entries: HashMap<String, i64>,\n\
         }\n\n",
    );
    for i in 0..30 {
        rs_src.push_str(&format!(
            "pub fn apply_settlement_step_{i:02}(subtotal_cents: i64, bps: i64) -> i64 {{\n\
             \x20   let tax = subtotal_cents.saturating_mul(bps) / 10_000;\n\
             \x20   let fee = (subtotal_cents + tax) / 100;\n\
             \x20   let tag = format!(\"step-{i:02}-{{tax}}-{{fee}}\");\n\
             \x20   let _ = tag.len();\n\
             \x20   subtotal_cents + tax + fee + {i}\n\
             }}\n\n"
        ));
    }
    assert!(rs_src.len() > 8_192);

    // Large `cargo test` output (> 9 KB) with 1 failure.
    let mut cargo_test_raw = String::from(
        "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.41s\n\
         \x20    Running unittests src/lib.rs (target/debug/deps/billing-7a8b9c)\n\n\
         running 191 tests\n",
    );
    for i in 0..190 {
        cargo_test_raw.push_str(&format!("test billing::ledger::test_case_{i:03} ... ok\n"));
    }
    cargo_test_raw.push_str(
        "test billing::ledger::test_overdraft_reject ... FAILED\n\n\
         failures:\n\n\
         ---- billing::ledger::test_overdraft_reject stdout ----\n\
         thread 'billing::ledger::test_overdraft_reject' panicked at src/ledger.rs:94:5:\n\
         assertion `left == right` failed\n  \
           left: -10\n \
          right: 0\n\n\
         failures:\n    \
         billing::ledger::test_overdraft_reject\n\n\
         test result: FAILED. 190 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.22s\n",
    );
    assert!(cargo_test_raw.len() > 8_192);

    // Large `cargo tree` output (> 9 KB).
    let mut cargo_tree_raw = String::from("billing-api v0.4.2 (/workspace/billing-api)\n");
    for i in 0..18 {
        let syn_ver = if i % 6 == 0 { "v1.0.109" } else { "v2.0.87" };
        cargo_tree_raw.push_str(&format!(
            "├── billing-crate-{i:02} v1.{i}.0\n\
             │   ├── serde v1.0.215\n\
             │   │   └── serde_derive v1.0.215 (proc-macro)\n\
             │   │       ├── proc-macro2 v1.0.89\n\
             │   │       │   └── unicode-ident v1.0.13\n\
             │   │       ├── quote v1.0.37\n\
             │   │       │   └── proc-macro2 v1.0.89 (*)\n\
             │   │       └── syn {syn_ver}\n\
             │   │           ├── proc-macro2 v1.0.89 (*)\n\
             │   │           ├── quote v1.0.37 (*)\n\
             │   │           └── unicode-ident v1.0.13 (*)\n\
             │   └── tokio v1.40.0\n\
             │       ├── bytes v1.7.2\n\
             │       └── mio v1.0.2\n"
        ));
    }
    assert!(cargo_tree_raw.len() > 8_192);

    // Turn 1: Unkeyed FIFO pairing (`read_file` with `"file"`, `run_shell` cargo test + cargo tree)
    // plus `thought: true` + `thoughtSignature` over `:streamGenerateContent?alt=sse`.
    let t1 = json!({
        "systemInstruction": {"parts": [{"text": "You are Gemini coding agent."}]},
        "tools": [{"functionDeclarations": [
            {"name": "read_file", "description": "Read source"},
            {"name": "run_shell", "description": "Run shell"}
        ]}],
        "contents": [
            {"role": "user", "parts": [{"text": "Debug billing ledger and inspect deps."}]},
            {"role": "model", "parts": [
                {"thought": true, "text": "Read ledger.rs, run tests, inspect cargo tree."},
                {"thoughtSignature": "sig_gem_parity_01", "functionCall": {"name": "run_shell", "args": {"command": "cargo test"}}},
                {"functionCall": {"name": "read_file", "args": {"file": "src/ledger.rs"}}},
                {"functionCall": {"name": "run_shell", "args": {"command": "cargo tree"}}}
            ]},
            // Tool names reordered relative to calls while preserving per-name FIFO!
            {"role": "user", "parts": [
                {"functionResponse": {"name": "read_file", "response": {"content": rs_src}}},
                {"functionResponse": {"name": "run_shell", "response": {"output": cargo_test_raw, "exitCode": 101}}},
                {"functionResponse": {"name": "run_shell", "response": {"output": cargo_tree_raw, "exitCode": 0}}}
            ]}
        ]
    });
    let t1_target = "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse";
    let resp1 = proxy.send(
        "POST",
        t1_target,
        &headers,
        &serde_json::to_vec(&t1).unwrap(),
    );
    assert_eq!(resp1.status(), 200);
    let fwd1 = mock.seen().pop().unwrap();
    assert_eq!(fwd1.target(), t1_target);
    assert!(fwd1.header("anthropic-beta").is_none());
    let sent1 = fwd1.json();
    assert_eq!(
        sent1["contents"][1], t1["contents"][1],
        "thought & thoughtSignature untouched"
    );

    let t1_rs = sent1["contents"][2]["parts"][0]["functionResponse"]["response"]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let t1_test = sent1["contents"][2]["parts"][1]["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap()
        .to_owned();
    let t1_tree = sent1["contents"][2]["parts"][2]["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        sent1["contents"][2]["parts"][1]["functionResponse"]["response"]["exitCode"],
        101
    );
    assert_eq!(
        sent1["contents"][2]["parts"][2]["functionResponse"]["response"]["exitCode"],
        0
    );
    contains(&t1_rs, "[outline: src/ledger.rs · ");
    contains(&t1_rs, "struct SettlementLedger");
    contains(&t1_test, "billing::ledger::test_overdraft_reject");
    contains(&t1_test, "190 passed; 1 failed");
    contains(&t1_tree, "cargo tree: billing-api v0.4.2");
    contains(&t1_tree, "syn (v1.0.109");
    assert!(!t1_test.contains("[stdout:") && !t1_tree.contains("[stdout:"));

    let rs_id = extract_recall_id(&t1_rs);
    let test_id = extract_recall_id(&t1_test);
    let tree_id = extract_recall_id(&t1_tree);

    // Turn 2: StickyCache replays Turn 1 byte-identically + keyed `id` calls for `.env`
    // (redacted & never outlined!) and structured non-string JSON object response!
    let fake_gh = format!("{}{}Q9mK2wP7xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e", "gh", "p_");
    let mut env_raw = format!("GITHUB_TOKEN={fake_gh}\n");
    for i in 0..220 {
        env_raw.push_str(&format!("BILLING_FLAG_{i:03}=enabled_cluster_{i:03}\n"));
    }
    let structured_items: Vec<Value> = (0..180)
        .map(|i| {
            json!({
                "order_id": format!("ord-{i:04}"),
                "region": "us-east-1",
                "status": if i == 77 { "failed" } else { "settled" },
                "amount_cents": 1000 + i
            })
        })
        .collect();
    let structured_resp = json!({
        "service": "billing-api",
        "count": 180,
        "items": structured_items
    });

    let mut t2 = t1.clone();
    t2["contents"].as_array_mut().unwrap().push(json!({
        "role": "model",
        "parts": [
            {"thought": true, "text": "Inspect .env and orders object."},
            {"thoughtSignature": "sig_gem_parity_02", "functionCall": {"id": "gc_env", "name": "read_file", "args": {"path": "deploy/.env.production"}}},
            {"functionCall": {"id": "gc_orders", "name": "list_orders", "args": {"limit": 180}}}
        ]
    }));
    t2["contents"].as_array_mut().unwrap().push(json!({
        "role": "function",
        "parts": [
            {"functionResponse": {"id": "gc_orders", "name": "list_orders", "response": structured_resp}},
            {"functionResponse": {"id": "gc_env", "name": "read_file", "response": {"content": env_raw}}}
        ]
    }));
    let t2_target = "/v1beta/models/gemini-2.5-pro:generateContent";
    let resp2 = proxy.send(
        "POST",
        t2_target,
        &headers,
        &serde_json::to_vec(&t2).unwrap(),
    );
    assert_eq!(resp2.status(), 200);
    let fwd2 = mock.seen().pop().unwrap();
    assert_eq!(fwd2.target(), t2_target);
    let sent2 = fwd2.json();

    // Turn 1 prefix is 100% byte-identical via StickyCache!
    for i in 0..=2 {
        assert_eq!(
            sent2["contents"][i], sent1["contents"][i],
            "Turn 2 contents[{i}] must match Turn 1 outbound prefix"
        );
    }
    assert_eq!(
        sent2["contents"][3], t2["contents"][3],
        "Turn 2 thoughts untouched"
    );

    // Structured response stayed a valid JSON object `{"output": "..."}`!
    let struct_obj = &sent2["contents"][4]["parts"][0]["functionResponse"]["response"];
    assert!(
        struct_obj.is_object(),
        "response must stay a JSON object: {struct_obj}"
    );
    let struct_out = struct_obj["output"].as_str().unwrap().to_owned();
    contains(&struct_out, "failed");
    let struct_id = extract_recall_id(&struct_out);

    // `.env` is protected by `secret_path`: never outlined, never value-cached in StickyCache,
    // and passes through untouched (zero prefix drift on Turn 3)!
    let env_out = sent2["contents"][4]["parts"][1]["functionResponse"]["response"]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(env_out, env_raw, ".env must pass through untouched");

    // Turn 3 over Vertex AI path verifies path preservation and StickyCache replay for both turns!
    let mut t3 = t2.clone();
    t3["contents"].as_array_mut().unwrap().push(json!({
        "role": "model",
        "parts": [{"text": "Root cause found."}]
    }));
    t3["contents"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "parts": [{"text": "Summarize briefly."}]
    }));
    let vertex_target = "/v1/projects/acme-prod/locations/us-central1/publishers/google/models/gemini-2.5-pro:generateContent";
    let resp3 = proxy.send(
        "POST",
        vertex_target,
        &headers,
        &serde_json::to_vec(&t3).unwrap(),
    );
    assert_eq!(resp3.status(), 200);
    let fwd3 = mock.seen().pop().unwrap();
    assert_eq!(fwd3.target(), vertex_target);
    let sent3 = fwd3.json();
    assert_eq!(sent3["contents"][2], sent1["contents"][2]);
    assert_eq!(sent3["contents"][4], sent2["contents"][4]);

    proxy.stop();

    // Verify exact byte-for-byte recall for every archived non-secret result!
    assert_eq!(recall(root, &rs_id).stdout, rs_src.as_bytes());
    assert_eq!(recall(root, &test_id).stdout, cargo_test_raw.as_bytes());
    assert_eq!(recall(root, &tree_id).stdout, cargo_tree_raw.as_bytes());
    let recalled_struct: Value =
        serde_json::from_slice(&recall(root, &format!("{struct_id} --json")).stdout).unwrap();
    assert_eq!(recalled_struct, structured_resp);

    // Verify zero prefix drift across all 3 Gemini turns!
    let records = ledger(root);
    assert_eq!(records.len(), 3);
    for (idx, rec) in records.iter().enumerate() {
        assert_eq!(rec["path"], "gemini");
        assert_eq!(rec["model"], "gemini-2.5-pro");
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }

    // Verify `justless mask --model gemini-2.5-pro --keep 1` cleanly retires old Gemini turns
    // while keeping every `functionResponse.response` a valid JSON object and round-tripping!
    let mut mask_cmd = Command::new(BIN);
    mask_cmd
        .current_dir(root)
        .args([
            "--root",
            root.to_str().unwrap(),
            "mask",
            "--model",
            "gemini-2.5-pro",
            "--keep",
            "1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut mask_child = mask_cmd.spawn().unwrap();
    mask_child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&t2).unwrap())
        .unwrap();
    let mask_out = mask_child.wait_with_output().unwrap();
    assert!(mask_out.status.success(), "{}", text(&mask_out.stderr));
    let masked: Value = serde_json::from_slice(&mask_out.stdout).unwrap();
    assert!(masked["contents"][2]["parts"][0]["functionResponse"]["response"].is_object());
    assert!(masked["contents"][4]["parts"][0]["functionResponse"]["response"].is_object());
    contains(
        masked["contents"][2]["parts"][0]["functionResponse"]["response"]["content"]
            .as_str()
            .unwrap(),
        "[justless recall ",
    );
    // `justless mask --restore` reproduces the exact original Gemini request!
    let mut restore_cmd = Command::new(BIN);
    restore_cmd
        .current_dir(root)
        .args(["--root", root.to_str().unwrap(), "mask", "--restore"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut restore_child = restore_cmd.spawn().unwrap();
    restore_child
        .stdin
        .take()
        .unwrap()
        .write_all(&mask_out.stdout)
        .unwrap();
    let restore_out = restore_child.wait_with_output().unwrap();
    assert!(
        restore_out.status.success(),
        "{}",
        text(&restore_out.stderr)
    );
    let restored: Value = serde_json::from_slice(&restore_out.stdout).unwrap();
    assert_eq!(restored, t2);
}

#[test]
fn live_zone_compacts_deptree_outputs_with_range_recall_and_fails_closed_on_prose_and_fs_tree() {
    let reply = |req: &Message| {
        if req.target().contains("generateContent") {
            Reply::Json(
                200,
                json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}}]}),
            )
        } else {
            ok_json()
        }
    };
    let (dir, mock, proxy) = session(reply, "--compact-live");
    let root = dir.path();
    let anth_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-test"),
    ];
    let openai_headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-test"),
    ];
    let gemini_headers = [
        ("content-type", "application/json"),
        ("x-goog-api-key", "gem-test"),
    ];

    // 1. `poetry show --tree` (> 9 KB)
    let mut poetry_raw = String::from(
        "Warning: The lock file is not up to date with the latest changes in pyproject.toml.\n",
    );
    for i in 0..22 {
        let core_ver = if i == 21 { "2.20.1" } else { "2.23.4" };
        poetry_raw.push_str(&format!(
            "service-pkg-{i:02} 1.{i}.0 Internal HTTP and validation framework package #{i} for billing workers\n\
             ├── pydantic >=1.7.4,<3.0.0\n\
             │   ├── annotated-types >=0.4.0\n\
             │   ├── pydantic-core {core_ver}\n\
             │   │   └── typing-extensions >=4.6.0\n\
             │   └── typing-extensions >=4.6.1\n\
             └── starlette >=0.37.2,<0.40.0\n\
             \x20   └── anyio >=3.4.0,<5\n\
             \x20       ├── idna >=2.8\n\
             \x20       └── sniffio >=1.1\n"
        ));
    }
    assert!(poetry_raw.len() > 8_192);

    // 2. `dotnet list package --include-transitive` (> 8.5 KB)
    let mut dotnet_raw = String::from(
        "Project 'Billing.Api' has the following package references\n\
         \x20  [net8.0]: \n\
         \x20  Top-level Package                     Requested   Resolved\n\
         \x20  > Microsoft.AspNetCore.OpenApi        8.0.8       8.0.8\n\
         \x20  > Newtonsoft.Json                     13.0.1      13.0.1\n\
         \x20  > Serilog.AspNetCore                  8.0.2       8.0.2   (A)\n\n\
         \x20  Transitive Package                                Resolved\n",
    );
    for i in 1..=85 {
        dotnet_raw.push_str(&format!(
            "   > Microsoft.Extensions.Component{i:03}           8.0.0\n"
        ));
    }
    for i in 1..=70 {
        dotnet_raw.push_str(&format!(
            "   > System.Runtime.Feature{i:03}                   8.0.4\n"
        ));
    }
    dotnet_raw.push_str("   > Polly                                          8.4.1\n");
    assert!(dotnet_raw.len() > 8_192);

    // 3. `flutter pub deps` (> 9 KB)
    let mut flutter_raw = String::from(
        "Dart SDK 3.5.4\n\
         Flutter SDK 3.24.5\n\
         billing_mobile 1.0.0+1\n\
         dependencies:\n",
    );
    for i in 0..24 {
        flutter_raw.push_str(&format!(
            "├── feature_module_{i:02} 1.{i}.0\n\
             │   ├── http 1.2.2\n\
             │   │   ├── async 2.11.0\n\
             │   │   ├── http_parser 4.0.2\n\
             │   │   │   ├── collection 1.18.0\n\
             │   │   │   ├── source_span 1.10.0\n\
             │   │   │   └── typed_data 1.3.2\n\
             │   │   └── meta 1.15.0\n\
             │   └── provider 6.1.2\n\
             │       └── nested 1.0.0\n"
        ));
    }
    flutter_raw.push_str("└── intl 0.19.0\n");
    assert!(flutter_raw.len() > 8_192);

    // 4. Filesystem `tree` (> 8.5 KB) — must route to `listing`, NEVER `deptree`!
    let mut fs_tree_raw = String::from(".\n");
    for i in 0..115 {
        fs_tree_raw.push_str(&format!(
            "├── crates/billing_module_{i:03}\n│   ├── lib.rs\n│   └── settlement_{i:03}.rs\n"
        ));
    }
    fs_tree_raw.push_str("115 directories, 230 files\n");
    assert!(fs_tree_raw.len() > 8_192);

    // Anthropic: poetry show --tree + filesystem tree (fail-closed deptree check)
    let anth_req = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_poetry", "name": "Bash", "input": {"command": "poetry show --tree"}},
                {"type": "tool_use", "id": "tu_fstree", "name": "Bash", "input": {"command": "tree"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_poetry", "content": poetry_raw},
                {"type": "tool_result", "tool_use_id": "tu_fstree", "content": fs_tree_raw}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_req).unwrap()
            )
            .status(),
        200
    );
    let sent_anth = mock.seen().pop().unwrap().json();
    let poetry_out = sent_anth["messages"][1]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let fstree_out = sent_anth["messages"][1]["content"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&poetry_out, "poetry show --tree:");
    contains(&poetry_out, "pydantic-core");
    assert!(!poetry_out.contains("[stdout:"), "{poetry_out}");
    contains(&fstree_out, "listing:");
    let poetry_id = extract_recall_id(&poetry_out);
    let fstree_id = extract_recall_id(&fstree_out);

    // OpenAI Chat: dotnet list package --include-transitive (without cmd_hint!)
    let chat_req = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_dotnet", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_dotnet", "content": dotnet_raw}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &openai_headers,
                &serde_json::to_vec(&chat_req).unwrap()
            )
            .status(),
        200
    );
    let dotnet_out = mock.seen().pop().unwrap().json()["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&dotnet_out, "dotnet list package:");
    contains(&dotnet_out, "Microsoft.* ×85");
    assert!(!dotnet_out.contains("[stdout:"), "{dotnet_out}");
    let dotnet_id = extract_recall_id(&dotnet_out);

    // Gemini: flutter pub deps
    let gem_req = json!({
        "contents": [
            {"role": "model", "parts": [{"functionCall": {"name": "run_shell", "args": {"command": "flutter pub deps"}}}]},
            {"role": "user", "parts": [{"functionResponse": {"name": "run_shell", "response": {"output": flutter_raw}}}]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1beta/models/gemini-2.5-pro:generateContent",
                &gemini_headers,
                &serde_json::to_vec(&gem_req).unwrap()
            )
            .status(),
        200
    );
    let flutter_out = mock.seen().pop().unwrap().json()["contents"][1]["parts"][0]
        ["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&flutter_out, "flutter pub deps: billing_mobile 1.0.0+1");
    contains(&flutter_out, "Flutter SDK 3.24.5");
    assert!(!flutter_out.contains("[stdout:"), "{flutter_out}");
    let flutter_id = extract_recall_id(&flutter_out);

    proxy.stop();

    // Exact full recall for every deptree output + filesystem tree!
    assert_eq!(recall(root, &poetry_id).stdout, poetry_raw.as_bytes());
    assert_eq!(recall(root, &dotnet_id).stdout, dotnet_raw.as_bytes());
    assert_eq!(recall(root, &flutter_id).stdout, flutter_raw.as_bytes());
    assert_eq!(recall(root, &fstree_id).stdout, fs_tree_raw.as_bytes());

    // Extract an emitted `[LA-LB]` span from `poetry_out` and verify range recall!
    let pkg_line = poetry_out
        .lines()
        .find(|l| l.contains("service-pkg-00") && l.contains("[L"))
        .expect("service-pkg-00 pointer line in poetry output");
    let (_, after_open) = pkg_line.rsplit_once("[L").expect("[L pointer");
    let span = after_open.split(']').next().unwrap();
    let (from_s, to_s) = span.split_once("-L").unwrap_or((span, span));
    let range = justless(
        root,
        &["recall", &poetry_id, "--from", from_s, "--to", to_s],
    );
    assert!(range.status.success(), "{}", text(&range.stderr));
    contains(&text(&range.stdout), "service-pkg-00 1.0.0");
    contains(&text(&range.stdout), "pydantic >=1.7.4,<3.0.0");
}

#[test]
fn live_zone_wave28_outlines_sticky_replay_and_secret_path_redaction_e2e() {
    let (dir, mock, proxy) = session(|_| ok_json(), "--compact-live");
    let root = dir.path();
    let headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-wave28-test"),
    ];

    // 1. Build realistic Wave 28-3 oversized payloads (> 8 KiB each).
    let mut just_raw = String::from(
        "set shell := [\"bash\", \"-euo\", \"pipefail\", \"-c\"]\nset dotenv-load\n\n",
    );
    for i in 0..42 {
        just_raw.push_str(&format!(
            "deploy_stage_{i:02} target=\"staging\":\n\
             \x20   @echo \"Deploying billing stage {i:02} to {{{{target}}}}\"\n\
             \x20   cargo build --release --package billing-worker-{i:02}\n\
             \x20   ./scripts/verify_rollout.sh --stage {i:02} --env {{{{target}}}}\n\n"
        ));
    }
    let just_guttered: String = just_raw
        .lines()
        .enumerate()
        .map(|(idx, line)| format!("{:>6}→{line}\n", idx + 10))
        .collect();

    let mut nginx_raw = String::from(
        "worker_processes auto;\nhttp {\n\
         \x20   upstream billing_backend {\n\
         \x20       server 10.0.1.10:8080;\n\
         \x20       keepalive 64;\n\
         \x20   }\n\
         \x20   server {\n\
         \x20       listen 443 ssl http2;\n\
         \x20       server_name api.billing.example.com;\n",
    );
    for i in 0..42 {
        nginx_raw.push_str(&format!(
            "        location /v1/service-{i:02}/ {{\n\
             \x20           proxy_pass http://billing_backend;\n\
             \x20           proxy_set_header Host $host;\n\
             \x20           proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n\
             \x20           proxy_read_timeout 30s;\n\
             \x20       }}\n"
        ));
    }
    nginx_raw.push_str("    }\n}\n");

    let mut gitlab_raw = String::from(
        "stages:\n  - lint\n  - test\n  - deploy\n\n\
         .rust_base:\n  image: rust:1.91-bookworm\n\n",
    );
    for i in 0..55 {
        gitlab_raw.push_str(&format!(
            "verify_service_{i:02}:\n\
             \x20 extends: .rust_base\n\
             \x20 stage: test\n\
             \x20 script:\n\
             \x20   - cargo clippy --locked -p billing-service-{i:02} -- -D warnings\n\
             \x20   - cargo test --locked -p billing-service-{i:02}\n\n"
        ));
    }

    let mut openapi_yaml =
        String::from("openapi: 3.1.0\ninfo:\n  title: Billing API\n  version: 2.0.0\npaths:\n");
    for i in 0..32 {
        openapi_yaml.push_str(&format!(
            "  /v1/ledgers/{i:02}:\n\
             \x20   get:\n\
             \x20     operationId: getLedger{i:02}\n\
             \x20     summary: Fetch billing ledger shard {i:02}\n\
             \x20     responses:\n\
             \x20       '200':\n\
             \x20         description: Ledger shard payload for partition {i:02}\n\
             \x20   post:\n\
             \x20     operationId: syncLedger{i:02}\n\
             \x20     summary: Sync billing ledger shard {i:02}\n\
             \x20     responses:\n\
             \x20       '202':\n\
             \x20         description: Queued sync for partition {i:02}\n"
        ));
    }

    let mut openapi_paths = Map::new();
    for i in 0..36 {
        openapi_paths.insert(
            format!("/v1/invoices/{i:02}"),
            json!({
                "get": {
                    "operationId": format!("listInvoices{i:02}"),
                    "summary": format!("List invoices in shard {i:02}"),
                    "parameters": [
                        {"name": "cursor", "in": "query", "schema": {"type": "string"}, "description": format!("Pagination cursor for shard {i:02}")},
                        {"name": "limit", "in": "query", "schema": {"type": "integer"}, "description": "Page size limit"}
                    ],
                    "responses": {"200": {"description": format!("Invoices page for shard {i:02}")}}
                },
                "post": {
                    "operationId": format!("createInvoice{i:02}"),
                    "summary": format!("Create invoice in shard {i:02}"),
                    "responses": {"201": {"description": format!("Created invoice for shard {i:02}")}}
                }
            }),
        );
    }
    let openapi_json = serde_json::to_string_pretty(&json!({
        "openapi": "3.1.0",
        "info": {"title": "Invoice Gateway", "version": "3.0.0"},
        "paths": openapi_paths
    }))
    .unwrap();

    let mut sql_raw = String::from("CREATE SCHEMA IF NOT EXISTS billing;\n\n");
    for i in 0..36 {
        sql_raw.push_str(&format!(
            "CREATE TABLE billing.settlement_batch_{i:02} (\n\
             \x20   id BIGSERIAL PRIMARY KEY,\n\
             \x20   tenant_id UUID NOT NULL,\n\
             \x20   amount_cents BIGINT NOT NULL DEFAULT 0,\n\
             \x20   status TEXT NOT NULL DEFAULT 'pending',\n\
             \x20   created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n\
             );\n\
             CREATE INDEX idx_settlement_batch_{i:02}_tenant ON billing.settlement_batch_{i:02} (tenant_id);\n\n"
        ));
    }

    let plain_json = serde_json::to_string_pretty(
        &(0..180)
            .map(|i| {
                json!({
                    "id": i,
                    "service": "billing-api",
                    "region": "us-east-1",
                    "status": if i == 42 { "degraded" } else { "healthy" },
                    "latency_ms": 10 + (i % 40)
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();

    for (name, len) in [
        ("just_guttered", just_guttered.len()),
        ("nginx_raw", nginx_raw.len()),
        ("gitlab_raw", gitlab_raw.len()),
        ("openapi_yaml", openapi_yaml.len()),
        ("openapi_json", openapi_json.len()),
        ("sql_raw", sql_raw.len()),
        ("plain_json", plain_json.len()),
    ] {
        assert!(len > 8_192, "{name} too small ({len} bytes)");
    }

    let wave28_cases = [
        (
            "tu_just",
            "Justfile",
            just_guttered.as_str(),
            "[outline: Justfile · L10-L",
            "deploy_stage_00",
        ),
        (
            "tu_nginx",
            "nginx.conf",
            nginx_raw.as_str(),
            "[outline: nginx.conf · ",
            "billing_backend",
        ),
        (
            "tu_gitlab",
            ".gitlab-ci.yml",
            gitlab_raw.as_str(),
            "[outline: .gitlab-ci.yml · ",
            "verify_service_00",
        ),
        (
            "tu_oa_yaml",
            "api/openapi.yaml",
            openapi_yaml.as_str(),
            "[outline: api/openapi.yaml · ",
            "GET /v1/ledgers/00",
        ),
        (
            "tu_oa_json",
            "api/openapi.json",
            openapi_json.as_str(),
            "[outline: api/openapi.json · ",
            "GET /v1/invoices/00",
        ),
        (
            "tu_sql",
            "db/migrations/001_schema.sql",
            sql_raw.as_str(),
            "[outline: db/migrations/001_schema.sql · ",
            "billing.settlement_batch_00",
        ),
    ];

    let mut t1_uses: Vec<Value> = wave28_cases
        .iter()
        .map(|(id, path, _, _, _)| {
            json!({"type": "tool_use", "id": id, "name": "Read", "input": {"file_path": path}})
        })
        .collect();
    t1_uses.push(json!({"type": "tool_use", "id": "tu_plain", "name": "Read", "input": {"file_path": "data/payload.json"}}));
    let mut t1_results: Vec<Value> = wave28_cases
        .iter()
        .map(|(id, _, content, _, _)| {
            json!({"type": "tool_result", "tool_use_id": id, "content": content})
        })
        .collect();
    t1_results
        .push(json!({"type": "tool_result", "tool_use_id": "tu_plain", "content": plain_json}));

    let t1_req = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "assistant", "content": t1_uses},
            {"role": "user", "content": t1_results}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&t1_req).unwrap()
            )
            .status(),
        200
    );
    let sent1 = mock.seen().pop().unwrap().json();
    let mut t1_wire = Vec::new();
    let mut recall_ids = Vec::new();
    for (idx, (_, path, orig, prefix, sym)) in wave28_cases.iter().enumerate() {
        let out = sent1["messages"][1]["content"][idx]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            out.starts_with(prefix),
            "{path} outline header mismatch:\n{out}"
        );
        contains(&out, sym);
        contains(&out, " --from A --to B · compacted ");
        let id = extract_recall_id(&out);
        recall_ids.push((path.to_owned(), id, orig.as_bytes().to_vec()));
        t1_wire.push(out);
    }
    let plain_out = sent1["messages"][1]["content"][6]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        !plain_out.starts_with("[outline:"),
        "plain JSON must use lossless jsonview:\n{plain_out}"
    );
    contains(&plain_out, "degraded");
    let plain_id = extract_recall_id(&plain_out);
    t1_wire.push(plain_out);

    // 2. Turn 2: StickyCache replays all 7 Turn 1 items verbatim AND secret paths
    //    (`.env-prod`, `.npmrc`, `certs/server.pem`) are NEVER outlined and ALWAYS redacted!
    let fake_gh = format!("{}{}Q9mK2wP7xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e", "gh", "p_");
    let fake_npm = format!("{}{}A7kM2pQ9xR4vL8nT3yJ6cF5bH0dZ1gS8qW2e", "npm", "_");
    let fake_pem_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7v9xK2mP7wR4q";
    let mut env_raw = format!("GITHUB_TOKEN={fake_gh}\n");
    let mut npmrc_raw = format!("//registry.npmjs.org/:_authToken={fake_npm}\n");
    let mut pem_raw = format!(
        "-----BEGIN RSA PRIVATE KEY-----\n{fake_pem_body}\n{fake_pem_body}\n-----END RSA PRIVATE KEY-----\n"
    );
    for i in 0..220 {
        env_raw.push_str(&format!("BILLING_FEATURE_{i:03}=enabled_us_east_{i:03}\n"));
        npmrc_raw.push_str(&format!(
            "@acme-pkg-{i:03}:registry=https://npm.internal/\n"
        ));
        pem_raw.push_str(&format!(
            "# certificate metadata comment line number {i:03} for tls cluster\n"
        ));
    }
    assert!(env_raw.len() > 8_192 && npmrc_raw.len() > 8_192 && pem_raw.len() > 8_192);

    let mut t2_req = t1_req.clone();
    t2_req["messages"].as_array_mut().unwrap().push(json!({
        "role": "assistant",
        "content": [
            {"type": "tool_use", "id": "tu_env_dash", "name": "Read", "input": {"file_path": "deploy/.env-prod"}},
            {"type": "tool_use", "id": "tu_npmrc", "name": "Read", "input": {"file_path": "/home/alice/.npmrc"}},
            {"type": "tool_use", "id": "tu_pem", "name": "Read", "input": {"file_path": "certs/server.pem"}}
        ]
    }));
    t2_req["messages"].as_array_mut().unwrap().push(json!({
        "role": "user",
        "content": [
            {"type": "tool_result", "tool_use_id": "tu_env_dash", "content": env_raw},
            {"type": "tool_result", "tool_use_id": "tu_npmrc", "content": npmrc_raw},
            {"type": "tool_result", "tool_use_id": "tu_pem", "content": pem_raw}
        ]
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&t2_req).unwrap()
            )
            .status(),
        200
    );
    let sent2 = mock.seen().pop().unwrap().json();
    for (idx, expected) in t1_wire.iter().enumerate() {
        assert_eq!(
            sent2["messages"][1]["content"][idx]["content"]
                .as_str()
                .unwrap(),
            expected,
            "Turn 2 StickyCache replay mismatch at index {idx}"
        );
    }

    let secret_assertions = [
        (0, ".env-prod", &env_raw),
        (1, ".npmrc", &npmrc_raw),
        (2, "server.pem", &pem_raw),
    ];
    for (idx, label, orig) in secret_assertions {
        let out = sent2["messages"][3]["content"][idx]["content"]
            .as_str()
            .unwrap();
        assert_eq!(
            out, orig,
            "{label} must pass through untouched (never outlined or cached)"
        );
    }

    proxy.stop();

    // 3. Exact byte-for-byte recall for all Wave 28-3 outlines and plain JSON!
    for (path, id, orig) in &recall_ids {
        assert_eq!(recall(root, id).stdout, *orig, "recall mismatch for {path}");
    }
    assert_eq!(recall(root, &plain_id).stdout, plain_json.as_bytes());
    // Verify `--from A --to B` range recall against the Justfile outline!
    let range = justless(
        root,
        &["recall", &recall_ids[0].1, "--from", "1", "--to", "3"],
    );
    assert!(range.status.success(), "{}", text(&range.stderr));
    contains(&text(&range.stdout), "set dotenv-load");

    // Zero prefix drift between Turn 1 and Turn 2!
    for (idx, rec) in ledger(root).iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }
}

#[test]
fn http_proxy_resilience_chunked_compaction_multi_provider_sse_errors_hop_headers_and_fail_open() {
    // -----------------------------------------------------------------------
    // Part 1: Chunked request compaction with accurate forwarded Content-Length,
    //         upstream 429/502/503/529 passthrough, hop-by-hop + Host + X-Justless-*,
    //         malformed JSON / non-JSON / gzip fail-open, and clean --verbose stderr.
    let error_429 =
        br#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
    let error_503 = br#"{"error":{"code":503,"message":"service temporarily unavailable"}}"#;
    let error_529 =
        br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;

    let (dir, mock, proxy) = session(
        move |req| match req.header("x-mock-mode") {
            Some("429") => Reply::Raw {
                status: 429,
                headers: vec![
                    ("content-type", "application/json".into()),
                    ("retry-after", "17".into()),
                ],
                body: error_429.to_vec(),
            },
            Some("502") => Reply::Raw {
                status: 502,
                headers: vec![("content-type", "application/json".into())],
                body: br#"{"error":"bad gateway"}"#.to_vec(),
            },
            Some("503") => Reply::Raw {
                status: 503,
                headers: vec![("content-type", "application/json".into())],
                body: error_503.to_vec(),
            },
            Some("529") => Reply::Raw {
                status: 529,
                headers: vec![("content-type", "application/json".into())],
                body: error_529.to_vec(),
            },
            Some("hop") => Reply::Raw {
                status: 200,
                headers: vec![
                    ("content-type", "application/json".into()),
                    ("connection", "close, X-Resp-Hop".into()),
                    ("x-resp-hop", "must-be-stripped".into()),
                    ("keep-alive", "timeout=5".into()),
                    ("proxy-authenticate", "Basic realm=\"internal\"".into()),
                    ("x-justless-upstream", "preserved-ok".into()),
                ],
                body: br#"{"ok":true}"#.to_vec(),
            },
            _ => ok_json(),
        },
        "--compact-live --verbose",
    );
    let root = dir.path();

    // 1A. Transfer-Encoding: chunked request with oversized live-zone output -> compacted
    //     with Transfer-Encoding removed and accurate forwarded Content-Length!
    let big_items: Vec<Value> = (0..180)
        .map(|i| {
            json!({
                "id": i,
                "service": "checkout-api",
                "region": "eu-west-1",
                "status": if i == 55 { "failing" } else { "healthy" },
                "latency_ms": 12 + (i % 35)
            })
        })
        .collect();
    let big_json = serde_json::to_string_pretty(&big_items).unwrap();
    assert!(big_json.len() > 8_192);

    let chunked_chat = serde_json::to_vec(&json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_chunk_1", "type": "function", "function": {"name": "list_health", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_chunk_1", "content": big_json}
        ]
    }))
    .unwrap();
    {
        let mut stream = connect(proxy.port, 10);
        stream
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\n\
                  Host: 127.0.0.1\r\n\
                  Content-Type: application/json\r\n\
                  Transfer-Encoding: chunked\r\n\
                  Connection: close\r\n\r\n",
            )
            .unwrap();
        for part in chunked_chat.chunks(777) {
            let chunk_head = format!("{:x}\r\n", part.len());
            stream.write_all(chunk_head.as_bytes()).unwrap();
            stream.write_all(part).unwrap();
            stream.write_all(b"\r\n").unwrap();
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
        let resp = read_message(&mut BufReader::new(stream), false).unwrap();
        assert_eq!(resp.status(), 200);
    }
    let fwd_chunked = mock.seen().pop().unwrap();
    assert!(fwd_chunked.header("transfer-encoding").is_none());
    let expected_cl = fwd_chunked.body.len().to_string();
    assert_eq!(
        fwd_chunked.header("content-length"),
        Some(expected_cl.as_str()),
        "forwarded Content-Length must exactly match compacted body length"
    );
    assert!(
        fwd_chunked.body.len() < chunked_chat.len(),
        "chunked request should have been live-compacted"
    );
    let fwd_chunked_json = fwd_chunked.json();
    let compacted_tool = fwd_chunked_json["messages"][1]["content"].as_str().unwrap();
    contains(compacted_tool, "failing");
    let chunked_recall_id = extract_recall_id(compacted_tool);

    // 1B. Upstream 429, 502, 503, 529 error responses forwarded verbatim with exact status,
    //     headers, and error JSON; AND a failed 429 live-compacted turn must NOT commit StickyCache!
    let err_live_req = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_err_429", "type": "function", "function": {"name": "list_health", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_err_429", "content": big_json}
        ]
    });
    let r429 = proxy.send(
        "POST",
        "/v1/chat/completions",
        &[("content-type", "application/json"), ("x-mock-mode", "429")],
        &serde_json::to_vec(&err_live_req).unwrap(),
    );
    assert_eq!(r429.status(), 429);
    assert_eq!(r429.header("retry-after"), Some("17"));
    assert_eq!(r429.body, error_429);

    // Follow-up turn referencing `call_err_429` as a PRIOR turn: because Turn 1 failed with 429,
    // StickyCache was NOT committed so `call_err_429` stays unmutated!
    let mut after_429 = err_live_req.clone();
    after_429["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "assistant", "content": "retrying"}));
    after_429["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "continue"}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &[("content-type", "application/json")],
                &serde_json::to_vec(&after_429).unwrap(),
            )
            .status(),
        200
    );
    assert_eq!(
        mock.seen().pop().unwrap().json()["messages"][1]["content"]
            .as_str()
            .unwrap(),
        big_json,
        "429 failed turn must not commit StickyCache"
    );

    for (mode, expected_status, expected_body) in [
        ("502", 502u16, br#"{"error":"bad gateway"}"#.as_slice()),
        ("503", 503u16, error_503.as_slice()),
        ("529", 529u16, error_529.as_slice()),
    ] {
        let resp = proxy.send(
            "POST",
            "/v1/messages",
            &[("content-type", "application/json"), ("x-mock-mode", mode)],
            br#"{"model":"claude-haiku-4-5","messages":[{"role":"user","content":"hi"}]}"#,
        );
        assert_eq!(resp.status(), expected_status, "mode {mode}");
        assert_eq!(resp.body, expected_body, "mode {mode}");
    }

    // 1C. Hop-by-hop headers (fixed + Connection-nominated + Proxy-Auth*), Host rewrite
    //     to upstream authority, and X-Justless-* pass-through!
    {
        let mut stream = connect(proxy.port, 10);
        let payload =
            br#"{"model":"claude-haiku-4-5","messages":[{"role":"user","content":"hi"}]}"#;
        let raw_req = format!(
            "POST /v1/messages HTTP/1.1\r\n\
             Host: local-client.invalid:9999\r\n\
             Content-Type: application/json\r\n\
             Connection: close, X-Custom-Hop\r\n\
             Keep-Alive: timeout=5, max=100\r\n\
             Proxy-Connection: keep-alive\r\n\
             TE: trailers\r\n\
             Trailer: X-Sum\r\n\
             Upgrade: h2c\r\n\
             Proxy-Authorization: Basic c2VjcmV0\r\n\
             X-Custom-Hop: drop-me\r\n\
             X-Justless-Trace: trace-w30\r\n\
             X-Mock-Mode: hop\r\n\
             Content-Length: {}\r\n\r\n",
            payload.len()
        );
        stream.write_all(raw_req.as_bytes()).unwrap();
        stream.write_all(payload).unwrap();
        let resp = read_message(&mut BufReader::new(stream), false).unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.body, br#"{"ok":true}"#);
        assert_eq!(resp.header("x-justless-upstream"), Some("preserved-ok"));
        for stripped in ["x-resp-hop", "keep-alive", "proxy-authenticate"] {
            assert!(
                resp.header(stripped).is_none(),
                "response leaked hop-by-hop header {stripped}: {:?}",
                resp.headers
            );
        }
    }
    let fwd_hop = mock.seen().pop().unwrap();
    let expected_host = mock.addr.to_string();
    assert_eq!(
        fwd_hop.header("host"),
        Some(expected_host.as_str()),
        "Host header must forward upstream authority, not client Host"
    );
    assert_eq!(fwd_hop.header("x-justless-trace"), Some("trace-w30"));
    for stripped in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "upgrade",
        "proxy-authorization",
        "x-custom-hop",
    ] {
        assert!(
            fwd_hop.header(stripped).is_none(),
            "request leaked hop-by-hop header {stripped}: {:?}",
            fwd_hop.headers
        );
    }

    // 1D. Clean fail-open for malformed JSON, non-JSON Content-Type, and gzip-compressed
    //     request bodies across providers!
    let malformed = b"{\"messages\":[{\"role\":\"user\"";
    let resp_bad_json = proxy.send(
        "POST",
        "/v1/chat/completions",
        &[("content-type", "application/json")],
        malformed,
    );
    assert_eq!(resp_bad_json.status(), 200);
    assert_eq!(mock.seen().pop().unwrap().body, malformed);

    let plain_text_body = serde_json::to_vec(&err_live_req).unwrap();
    let resp_non_json = proxy.send(
        "POST",
        "/v1/chat/completions",
        &[("content-type", "text/plain; charset=utf-8")],
        &plain_text_body,
    );
    assert_eq!(resp_non_json.status(), 200);
    assert_eq!(mock.seen().pop().unwrap().body, plain_text_body);

    // Gzip magic + compressed bytes with `Content-Encoding: gzip` on Anthropic + Gemini!
    let gzip_bytes: &[u8] = &[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03];
    for target in [
        "/v1/messages",
        "/v1beta/models/gemini-2.5-pro:generateContent",
    ] {
        let resp_gz = proxy.send(
            "POST",
            target,
            &[
                ("content-type", "application/json"),
                ("content-encoding", "gzip"),
            ],
            gzip_bytes,
        );
        assert_eq!(resp_gz.status(), 200, "{target}");
        let fwd_gz = mock.seen().pop().unwrap();
        assert_eq!(fwd_gz.header("content-encoding"), Some("gzip"));
        assert_eq!(fwd_gz.body, gzip_bytes);
    }

    let stop_out = proxy.stop();
    let stderr = text(&stop_out.stderr);
    // `--verbose` logs cleanly to stderr, one line per request, with no leaked credentials!
    contains(
        &stderr,
        "200 chat_completions gpt-4o - · compact · live compacted 1",
    );
    contains(&stderr, "429 chat_completions gpt-4o");
    contains(&stderr, "529 messages claude-haiku-4-5");
    contains(&stderr, "encoded-request");
    contains(&stderr, "non-json");
    assert!(!stderr.contains("c2VjcmV0"), "leaked Proxy-Authorization");
    // Exact recall of the chunked compacted request!
    assert_eq!(recall(root, &chunked_recall_id).stdout, big_json.as_bytes());
    let reasons: Vec<String> = ledger(root)
        .iter()
        .filter_map(|r| r["reason"].as_str().map(str::to_owned))
        .collect();
    assert!(reasons.contains(&"unparsed".to_owned()), "{reasons:?}");
    assert!(reasons.contains(&"non-json".to_owned()), "{reasons:?}");
    assert!(
        reasons
            .iter()
            .filter(|r| r.as_str() == "encoded-request")
            .count()
            == 2,
        "{reasons:?}"
    );

    // -----------------------------------------------------------------------
    // Part 2: Gated `Transfer-Encoding: chunked` SSE streaming passthrough with
    //         ZERO buffering stalls across Anthropic, OpenAI Chat/Responses,
    //         and Google Gemini `:streamGenerateContent?alt=sse`!
    let sse_cases = [
        (
            "anthropic",
            "/v1/messages",
            vec![
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sse\",\"model\":\"claude-opus-5-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n".to_owned(),
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n".to_owned(),
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned(),
            ],
            "message_start",
            "message_stop",
        ),
        (
            "openai_chat",
            "/v1/chat/completions",
            vec![
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"chunk-1\"}}]}\n\n".to_owned(),
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"chunk-2\"}}]}\n\n".to_owned(),
                "data: [DONE]\n\n".to_owned(),
            ],
            "chunk-1",
            "data: [DONE]",
        ),
        (
            "openai_responses",
            "/v1/responses",
            vec![
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"resp-1\"}\n\n".to_owned(),
                "event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n".to_owned(),
            ],
            "resp-1",
            "response.completed",
        ),
        (
            "gemini",
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            vec![
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"gem-first\"}]}}]}\n\n".to_owned(),
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"gem-final\"}]},\"finishReason\":\"STOP\"}]}\n\n".to_owned(),
            ],
            "gem-first",
            "gem-final",
        ),
    ];

    for (label, target, sse_events, first_marker, last_marker) in sse_cases {
        let (gate_tx, gate_rx) = mpsc::channel();
        let gate = Arc::new(Mutex::new(Some(gate_rx)));
        let events_for_mock = sse_events.clone();
        let (_sdir, _smock, sproxy) = session(
            move |_| Reply::ChunkedEvents {
                events: events_for_mock.clone(),
                gate: gate.lock().unwrap().take(),
            },
            "--compact-live",
        );

        let mut stream = connect(sproxy.port, 5);
        let req_body = b"{\"stream\":true}";
        let req = request_bytes(
            "POST",
            target,
            &[("content-type", "application/json")],
            req_body,
        );
        stream.write_all(&req).unwrap();

        let started = Instant::now();
        let mut received = Vec::new();
        let mut buf = [0u8; 4096];
        while !text(&received).contains(first_marker) {
            let n = stream
                .read(&mut buf)
                .unwrap_or_else(|e| panic!("{label}: stalled waiting for first SSE event: {e}"));
            assert!(n > 0, "{label}: closed before first SSE event");
            received.extend_from_slice(&buf[..n]);
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{label}: first SSE event buffered"
        );
        let so_far = text(&received);
        contains(&so_far, "text/event-stream");
        contains(&so_far, "transfer-encoding: chunked");
        assert!(
            !so_far.contains(last_marker),
            "{label}: gate had not opened yet"
        );

        gate_tx.send(()).unwrap();
        stream.read_to_end(&mut received).unwrap();
        let full = text(&received);
        assert!(
            full.ends_with("0\r\n\r\n"),
            "{label}: missing chunked terminator:\n{full}"
        );
        // Decode the HTTP response and verify exact verbatim SSE byte parity!
        let decoded = read_message(&mut BufReader::new(received.as_slice()), false).unwrap();
        assert_eq!(decoded.status(), 200, "{label}");
        assert_eq!(
            text(&decoded.body),
            sse_events.concat(),
            "{label}: SSE stream bytes were mutated"
        );
        sproxy.stop();
    }
}

#[test]
fn live_zone_wave31_cloud_audits_and_wave29_logs_stacktraces_anthropic_and_gemini_sticky_recall() {
    let reply = |req: &Message| {
        if req.target().contains("generateContent") {
            Reply::Json(
                200,
                json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}}]}),
            )
        } else {
            ok_json()
        }
    };
    let (dir, mock, proxy) = session(reply, "--compact-live");
    let root = dir.path();
    let anth_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-wave31"),
    ];
    let gemini_headers = [
        ("content-type", "application/json"),
        ("x-goog-api-key", "gem-wave31"),
    ];

    // --- Cloud & Security Audit fixtures (> 8 KiB each) ---
    let mut tf_validate_raw = String::new();
    for i in 0..38 {
        tf_validate_raw.push_str(&format!(
            "╷\n│ Warning: Argument is deprecated\n│\n│   with module.net.aws_s3_bucket.b_{i:02},\n│   on modules/net/s3.tf line {}, in resource \"aws_s3_bucket\" \"b_{i:02}\":\n│   {}:   acl = \"private\"\n│\n│ Use the aws_s3_bucket_acl resource instead.\n╵\n",
            10 + i * 5,
            10 + i * 5
        ));
    }
    tf_validate_raw.push_str(
        "╷\n│ Error: Missing required argument\n│\n│   on main.tf line 22, in resource \"aws_instance\" \"web\":\n│   22: resource \"aws_instance\" \"web\" {\n│\n│ The argument \"ami\" is required, but no definition was found.\n╵\n",
    );

    let mut rollout_raw = String::from("deployment.apps/checkout-api\nREVISION  CHANGE-CAUSE\n");
    for rev in 1..=520 {
        rollout_raw.push_str(&format!("{rev:<10}<none>\n"));
    }
    rollout_raw.push_str(
        "521       kubectl set image deployment/checkout-api api=ghcr.io/acme/api:2.4.0 --record=true\n",
    );
    for rev in 522..=545 {
        rollout_raw.push_str(&format!("{rev:<10}<none>\n"));
    }
    rollout_raw.push_str(
        "546       kubectl set image deployment/checkout-api api=ghcr.io/acme/api:2.4.1 --record=true\n",
    );

    let mut ec2_text_raw = String::new();
    for i in 1..=85 {
        ec2_text_raw.push_str(&format!(
            "RESERVATIONS\t123456789012\tr-{i:08x}\nINSTANCES\t0\tx86_64\ti-{i:016x}\tm6i.large\t10.0.1.{}\nSTATE\t16\trunning\nTAGS\tName\tapi-node-{i:03}\n",
            (i % 250) + 1
        ));
    }
    ec2_text_raw.push_str(
        "RESERVATIONS\t123456789012\tr-deadbeef\nINSTANCES\t0\tx86_64\ti-00000000deadbeef\tc7g.xlarge\t10.0.2.9\nSTATE\t80\tstopped\nTAGS\tName\tbatch-worker-01\n",
    );

    let mut gcloud_sql_raw = String::from(
        "NAME              DATABASE_VERSION  LOCATION       TIER              PRIMARY_ADDRESS  STATUS\n",
    );
    for i in 1..=105 {
        gcloud_sql_raw.push_str(&format!(
            "pg-prod-{i:03}       POSTGRES_16       us-central1-a  db-custom-4-16384 10.10.0.{:<3}      RUNNABLE\n",
            (i % 250) + 1
        ));
    }
    gcloud_sql_raw.push_str(
        "pg-staging-01     POSTGRES_16       us-central1-b  db-custom-2-8192  10.10.1.9        SUSPENDED\n",
    );

    let mut az_np_raw = String::from(
        "Name            OsType    Count    ProvisioningState    PowerState\n\
         --------------  --------  -------  -------------------  ------------\n",
    );
    for i in 1..=130 {
        az_np_raw.push_str(&format!(
            "pool-prod-{i:03}   Linux     3        Succeeded            Running\n"
        ));
    }
    az_np_raw.push_str("gpupool-01      Linux     0        Failed               Stopped\n");

    let mut pip_audit_raw = String::from(
        "Found 65 known vulnerabilities in 65 packages\n\
         Name             Version  ID                  Fix Versions  Aliases         Description\n\
         ---------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------\n\
         cryptography     41.0.3   PYSEC-2023-254      41.0.6        CVE-2023-49083  NULL-dereference when loading PKCS7 certificates\n",
    );
    for i in 0..64 {
        pip_audit_raw.push_str(&format!(
            "urllib3-{i:02}       1.26.{:<2}  GHSA-aaaa-bbbb-{i:04} 1.26.19       CVE-2024-{i:05}   Proxy-Authorization header leak across cross-origin redirects in urllib3\n",
            i % 20
        ));
    }

    let mut bundle_audit_raw = String::new();
    for i in 0..45 {
        bundle_audit_raw.push_str(&format!(
            "Name: lowgem-{i:02}\nVersion: 1.0.{i}\nAdvisory: CVE-2024-10{i:02}\nCriticality: Low\nURL: https://example.test/adv/{i}\nTitle: Minor low-impact disclosure in lowgem-{i:02}\nSolution: upgrade to >= 1.0.99\n\n"
        ));
    }
    bundle_audit_raw.push_str(
        "Name: rack\nVersion: 2.2.6\nCVE: CVE-2024-99999\nGHSA: GHSA-2222-3333-4444\nCriticality: Critical\nURL: https://github.com/advisories/GHSA-2222-3333-4444\nTitle: Remote code execution in Rack multipart parser\nSolution: upgrade to >= 2.2.9\n\nVulnerabilities found!\n",
    );

    // --- Wave 29 Log & Stacktrace fixtures (> 8 KiB each) ---
    let mut tracing_logs = String::new();
    for i in 1..=95 {
        let mm = (i / 60) % 60;
        let ss = i % 60;
        tracing_logs.push_str(&format!(
            "2026-12-27T10:{mm:02}:{ss:02}.{i:06}Z  INFO request{{req_id=req-{i:04}}}: orders_svc::http: handled GET /api/orders/{} status=200 latency_ms={:.1}\n",
            1000 + i,
            1.2 + (i % 9) as f64 * 0.3
        ));
    }
    tracing_logs.push_str(
        "[2026-12-27T10:02:01Z ERROR orders_svc::db] connection pool exhausted pool=primary\n\
         [2026-12-27T10:02:02Z ERROR orders_svc::db] connection pool exhausted pool=primary\n",
    );

    let mut uvicorn_logs = String::new();
    for i in 1..=105 {
        uvicorn_logs.push_str(&format!(
            "INFO:     127.0.0.1:{} - \"GET /health HTTP/1.1\" 200 OK\n",
            50000 + i
        ));
        if i <= 35 {
            uvicorn_logs.push_str(&format!(
                "[info     ] order_synced                   order_id={} latency_ms={i}.4\n",
                8000 + i
            ));
        }
    }
    uvicorn_logs.push_str(
        "INFO:     10.0.0.9:51125 - \"POST /api/orders HTTP/1.1\" 500 Internal Server Error\n\
         [error    ] payment_failed                 order_id=9999 err='card declined'\n",
    );

    let mut otel_logs = String::new();
    for i in 1..=65 {
        let ns = 1_766_829_600_000_000_000u64 + (i as u64) * 1_000_000_000;
        otel_logs.push_str(&format!(
            r#"{{"timeUnixNano":"{ns}","severityNumber":9,"body":{{"stringValue":"synced span batch {i}"}},"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"otel-ingest"}}}}]}}}}"#
        ));
        otel_logs.push('\n');
    }
    otel_logs.push_str(
        r#"{"timeUnixNano":"1766829699000000000","severityText":"ERROR2","severityNumber":18,"body":{"stringValue":"exporter dropped batch"},"resource":{"service.name":"otel-ingest"},"attributes":{"http.response.status_code":503}}"#,
    );
    otel_logs.push('\n');

    let mut swift_trace = String::from(
        "Fatal error: Unexpectedly found nil while unwrapping an Optional value\n\
         Thread 0 Crashed:\n\
         0   libswiftCore.dylib              0x0000000190011223 _assertionFailure(_:_:file:line:flags:) + 264\n\
         1   MyApp                           0x0000000104a2b3c4 OrderService.create(_:) + 124 (OrderService.swift:42)\n",
    );
    for i in 2..92 {
        swift_trace.push_str(&format!(
            "{i:<4}SwiftUI                         0x00000001a234{:04x} ViewGraph.updateOutputsStep{i:02}() + {}\n",
            i * 16,
            40 + i
        ));
    }
    swift_trace.push_str("92  MyApp                           0x0000000104a10004 main + 32\n");

    let ws_root_str = root.canonicalize().unwrap().display().to_string();
    let mut asan_trace = format!(
        "==12345==ERROR: AddressSanitizer: heap-use-after-free on address 0x602000000010\n\
         \x20   #0 0x55a123456789 in OrderService::create() {ws_root_str}/src/orders.cpp:42:5\n"
    );
    for i in 1..90 {
        asan_trace.push_str(&format!(
            "    #{i} 0x7f8a1234{:04x} in std::__invoke_impl<void, handler_{i:02}> (/usr/lib/x86_64-linux-gnu/libstdc++.so.6+0x{:x})\n",
            i * 16,
            0x10000 + i * 32
        ));
    }
    asan_trace.push_str(&format!(
        "    #90 0x55a123450001 in main {ws_root_str}/src/main.cpp:18:3\n"
    ));

    // -----------------------------------------------------------------------
    // 1. Anthropic `/v1/messages`: Turn 1 live compaction + Turn 2 StickyCache replay
    let anth_cases = [
        (
            "tu_tf",
            "terraform validate",
            &tf_validate_raw,
            "terraform validate:",
            "error Missing required argument ×1",
        ),
        (
            "tu_roll",
            "kubectl -n prod rollout history deployment/checkout-api",
            &rollout_raw,
            "kubectl rollout history:",
            "#521  kubectl set image",
        ),
        (
            "tu_ec2",
            "aws ec2 describe-instances --output text",
            &ec2_text_raw,
            "aws ec2 describe-instances:",
            "i-00000000deadbeef (batch-worker-01)",
        ),
        (
            "tu_pip",
            "pip-audit --desc --aliases",
            &pip_audit_raw,
            "pip-audit:",
            "cryptography 41.0.3 (PYSEC-2023-254, CVE-2023-49083)",
        ),
        (
            "tu_ba",
            "bundle audit check",
            &bundle_audit_raw,
            "bundle-audit:",
            "[critical] rack 2.2.6 (CVE-2024-99999, GHSA-2222-3333-4444)",
        ),
        (
            "tu_rust_log",
            "docker logs orders-svc",
            &tracing_logs,
            "Errors & warnings:",
            "first L",
        ),
        (
            "tu_uv_log",
            "docker logs py-api",
            &uvicorn_logs,
            "Errors & warnings:",
            "payment_failed",
        ),
        (
            "tu_otel",
            "docker logs otel-ingest",
            &otel_logs,
            "[otel-ingest] ERROR exporter dropped batch",
            "×65",
        ),
        (
            "tu_swift",
            "swift test",
            &swift_trace,
            "OrderService.create(_:)",
            "runtime/dependency frames (SwiftUI)",
        ),
        (
            "tu_asan",
            "./build/orders_test",
            &asan_trace,
            "/src/orders.cpp:42:5",
            "runtime/dependency frames (libstdc++)",
        ),
    ];

    let anth_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "assistant", "content": anth_cases.iter().map(|(id, cmd, _, _, _)| {
                json!({"type": "tool_use", "id": id, "name": "Bash", "input": {"command": cmd}})
            }).collect::<Vec<_>>()},
            {"role": "user", "content": anth_cases.iter().map(|(id, _, raw, _, _)| {
                json!({"type": "tool_result", "tool_use_id": id, "content": raw})
            }).collect::<Vec<_>>()}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_anth_t1 = mock.seen().pop().unwrap().json();
    let mut anth_t1_wire = Vec::new();
    let mut recall_pairs: Vec<(&str, String, &[u8])> = Vec::new();
    for (idx, (_, label, orig, m1, m2)) in anth_cases.iter().enumerate() {
        let out = sent_anth_t1["messages"][1]["content"][idx]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        contains(&out, m1);
        contains(&out, m2);
        assert!(
            !out.contains("[stdout:")
                && !out.contains("[stderr:")
                && !out.contains("first stdout:")
                && !out.contains("last stdout:"),
            "Anthropic {label} leaked stream ref:\n{out}"
        );
        let id = extract_recall_id(&out);
        recall_pairs.push((label, id, orig.as_bytes()));
        anth_t1_wire.push(out);
    }

    // Anthropic Turn 2: StickyCache replays all 10 Turn 1 results verbatim!
    let mut anth_t2 = anth_t1.clone();
    anth_t2["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "assistant", "content": "Diagnosed all issues."}));
    anth_t2["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "Apply the fixes."}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_anth_t2 = mock.seen().pop().unwrap().json();
    for (idx, expected) in anth_t1_wire.iter().enumerate() {
        assert_eq!(
            sent_anth_t2["messages"][1]["content"][idx]["content"]
                .as_str()
                .unwrap(),
            expected,
            "Anthropic Turn 2 StickyCache replay mismatch at index {idx}"
        );
    }

    // -----------------------------------------------------------------------
    // 2. Google Gemini `:generateContent`: Turn 1 live compaction + Turn 2 StickyCache replay
    let gem_cases = [
        (
            "gem_tf",
            "tofu -chdir=infra validate",
            &tf_validate_raw,
            "tofu validate:",
            "error Missing required argument ×1",
        ),
        (
            "gem_gcloud",
            "gcloud sql instances list",
            &gcloud_sql_raw,
            "gcloud sql instances list:",
            "pg-staging-01",
        ),
        (
            "gem_az",
            "az aks nodepool list -o table",
            &az_np_raw,
            "az aks nodepool list:",
            "gpupool-01",
        ),
        (
            "gem_pip",
            "pip-audit --desc",
            &pip_audit_raw,
            "pip-audit:",
            "cryptography 41.0.3",
        ),
        (
            "gem_otel",
            "docker logs otel-ingest",
            &otel_logs,
            "[otel-ingest] ERROR exporter dropped batch",
            "×65",
        ),
        (
            "gem_swift",
            "swift test",
            &swift_trace,
            "OrderService.create(_:)",
            "runtime/dependency frames (SwiftUI)",
        ),
        (
            "gem_asan",
            "./build/orders_test",
            &asan_trace,
            "/src/orders.cpp:42:5",
            "runtime/dependency frames (libstdc++)",
        ),
    ];

    let gem_t1 = json!({
        "contents": [
            {"role": "model", "parts": gem_cases.iter().map(|(id, cmd, _, _, _)| {
                json!({"functionCall": {"id": id, "name": "run_shell", "args": {"command": cmd}}})
            }).collect::<Vec<_>>()},
            {"role": "user", "parts": gem_cases.iter().map(|(id, _, raw, _, _)| {
                json!({"functionResponse": {"id": id, "name": "run_shell", "response": {"output": raw}}})
            }).collect::<Vec<_>>()}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1beta/models/gemini-2.5-pro:generateContent",
                &gemini_headers,
                &serde_json::to_vec(&gem_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_gem_t1 = mock.seen().pop().unwrap().json();
    let mut gem_t1_wire = Vec::new();
    for (idx, (_, label, orig, m1, m2)) in gem_cases.iter().enumerate() {
        let out =
            sent_gem_t1["contents"][1]["parts"][idx]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap()
                .to_owned();
        contains(&out, m1);
        contains(&out, m2);
        assert!(
            !out.contains("[stdout:")
                && !out.contains("[stderr:")
                && !out.contains("first stdout:")
                && !out.contains("last stdout:"),
            "Gemini {label} leaked stream ref:\n{out}"
        );
        let id = extract_recall_id(&out);
        recall_pairs.push((label, id, orig.as_bytes()));
        gem_t1_wire.push(out);
    }

    // Gemini Turn 2: StickyCache replays all 7 Turn 1 results verbatim!
    let mut gem_t2 = gem_t1.clone();
    gem_t2["contents"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "model", "parts": [{"text": "Analyzed all outputs."}]}));
    gem_t2["contents"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "parts": [{"text": "Proceed."}]}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1beta/models/gemini-2.5-pro:generateContent",
                &gemini_headers,
                &serde_json::to_vec(&gem_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_gem_t2 = mock.seen().pop().unwrap().json();
    for (idx, expected) in gem_t1_wire.iter().enumerate() {
        assert_eq!(
            sent_gem_t2["contents"][1]["parts"][idx]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap(),
            expected,
            "Gemini Turn 2 StickyCache replay mismatch at index {idx}"
        );
    }

    proxy.stop();

    // 3. Exact byte-for-byte `justless recall` across EVERY Anthropic + Gemini output!
    for (label, id, orig) in &recall_pairs {
        assert_eq!(
            recall(root, id).stdout,
            *orig,
            "exact recall mismatch for {label}"
        );
    }

    // 4. Verify `--from A --to B` line-range recall using an emitted `[LA-LB]` pointer from `terraform validate`!
    let tf_out = &anth_t1_wire[0];
    let err_loc_line = tf_out
        .lines()
        .find(|l| l.contains("main.tf:22") && l.contains("[L"))
        .expect("terraform validate error location line");
    let (_, after_open) = err_loc_line.rsplit_once("[L").expect("[L pointer");
    let span = after_open.split(']').next().unwrap();
    let (from_s, to_s) = span.split_once("-L").unwrap_or((span, span));
    let tf_range = justless(
        root,
        &["recall", &recall_pairs[0].1, "--from", from_s, "--to", to_s],
    );
    assert!(tf_range.status.success(), "{}", text(&tf_range.stderr));
    contains(&text(&tf_range.stdout), "Missing required argument");

    // 5. Verify ZERO `prefix_drift` across all 4 turns (2 Anthropic + 2 Gemini)!
    let records = ledger(root);
    assert_eq!(records.len(), 4);
    for (idx, rec) in records.iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }
}

#[test]
fn live_zone_wave33_outlines_secret_tfvars_and_devops_cloud_audit_all_providers_e2e() {
    let reply = |req: &Message| {
        if req.target().contains("generateContent") {
            Reply::Json(
                200,
                json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}}]}),
            )
        } else if req.target().ends_with("/chat/completions") {
            Reply::Json(
                200,
                json!({"id":"chatcmpl-w33","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}),
            )
        } else if req.target().ends_with("/responses") {
            Reply::Json(
                200,
                json!({"id":"resp_w33","object":"response","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}),
            )
        } else {
            ok_json()
        }
    };
    let (dir, mock, proxy) = session(reply, "--compact-live");
    let root = dir.path();

    let anth_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-wave33"),
    ];
    let oai_headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer oai-wave33-test"),
    ];
    let gem_headers = [
        ("content-type", "application/json"),
        ("x-goog-api-key", "gem-wave33-test"),
    ];

    // --- Wave 31-4 outline fixtures (>8 KiB each) ---
    let mut asyncapi_yaml = String::from(
        "asyncapi: 3.0.0\ninfo:\n  title: Orders Stream\n  version: 3.0.0\nchannels:\n",
    );
    for i in 0..28 {
        asyncapi_yaml.push_str(&format!(
            "  orderEvents{i:02}:\n\
             \x20   address: orders.v3.shard.{i:02}\n\
             \x20   messages:\n\
             \x20     orderCreated{i:02}:\n\
             \x20       payload:\n\
             \x20         type: object\n\
             \x20         properties:\n\
             \x20           orderId:\n\
             \x20             type: string\n"
        ));
    }
    asyncapi_yaml.push_str("operations:\n");
    for i in 0..28 {
        asyncapi_yaml.push_str(&format!(
            "  sendOrderCreated{i:02}:\n\
             \x20   action: send\n\
             \x20   channel:\n\
             \x20     $ref: '#/channels/orderEvents{i:02}'\n\
             \x20   summary: Emit order created event for shard {i:02}\n"
        ));
    }

    let mut asyncapi_channels = Map::new();
    let mut asyncapi_ops = Map::new();
    for i in 0..24 {
        asyncapi_channels.insert(
            format!("paymentChannel{i:02}"),
            json!({
                "address": format!("payments.events.{i:02}"),
                "description": format!("Payment stream partition {i:02}"),
                "messages": {"settled": {"payload": {"type": "object", "properties": {"id": {"type": "string"}}}}}
            }),
        );
        asyncapi_ops.insert(
            format!("receivePayment{i:02}"),
            json!({
                "action": "receive",
                "channel": {"$ref": format!("#/channels/paymentChannel{i:02}")},
                "summary": format!("Process payment on shard {i:02}")
            }),
        );
    }
    let asyncapi_json = serde_json::to_string_pretty(&json!({
        "asyncapi": "3.0.0",
        "info": {"title": "Payments Stream", "version": "1.0.0"},
        "channels": asyncapi_channels,
        "operations": asyncapi_ops
    }))
    .unwrap();

    let mut compose_yml = String::from("services:\n");
    for i in 0..56 {
        compose_yml.push_str(&format!(
            "  svc_{i:02}:\n\
             \x20   image: ghcr.io/acme/svc:2.{i}.0\n\
             \x20   ports:\n\
             \x20     - \"{}:8080\"\n\
             \x20   depends_on:\n\
             \x20     - postgres\n\
             \x20   environment:\n\
             \x20     LOG_LEVEL: info\n",
            8100 + i
        ));
    }

    let mut tf_main = String::new();
    for i in 0..52 {
        tf_main.push_str(&format!(
            "resource \"aws_sqs_queue\" \"orders_dlq_{i:02}\" {{\n\
             \x20 name = \"acme-orders-dlq-{i:02}\"\n\
             \x20 message_retention_seconds = 1209600\n\
             \x20 tags = {{\n\
             \x20   Service = \"orders\"\n\
             \x20   Shard   = \"{i:02}\"\n\
             \x20 }}\n\
             }}\n\n"
        ));
    }

    // Secret fixtures (MUST pass through untouched, NEVER outlined, NEVER cached!)
    let mut tfvars_hcl = String::from("region = \"us-east-1\"\ndb_password = \"PlaintextPass\"\n");
    let mut tfvars_json_map = Map::new();
    tfvars_json_map.insert("region".into(), json!("us-east-1"));
    tfvars_json_map.insert("db_password".into(), json!("PlaintextJsonPass"));
    for i in 0..220 {
        tfvars_hcl.push_str(&format!(
            "secret_var_{i:03} = \"internal_cluster_value_{i:03}_east\"\n"
        ));
        tfvars_json_map.insert(
            format!("secret_var_{i:03}"),
            json!(format!("internal_cluster_value_{i:03}_east")),
        );
    }
    let tfvars_json =
        serde_json::to_string_pretty(&Value::Object(tfvars_json_map.clone())).unwrap();

    // --- Wave 31-8 DevOps / Cloud / Audit fixtures (>8 KiB each) ---
    let mut helm_hist = String::from(
        "REVISION\tUPDATED                 \tSTATUS         \tCHART        \tAPP VERSION\tDESCRIPTION\n",
    );
    for r in 1..=105 {
        helm_hist.push_str(&format!(
            "{r:<8}\tMon Jan {:2} 10:00:00 2026\tsuperseded     \tapi-1.0.{:<5}\t1.0.{:<7}\tUpgrade complete for shard {r}\n",
            (r % 28) + 1,
            r,
            r
        ));
    }
    helm_hist.push_str(
        "106     \tTue Jan 28 14:22:00 2026\tfailed         \tapi-1.1.0    \t1.1.0      \tUpgrade \"api\" failed: deadline exceeded\n",
    );
    helm_hist.push_str(
        "107     \tThu Jan 30 09:12:00 2026\tdeployed       \tapi-1.1.1    \t1.1.1      \tUpgrade complete\n",
    );

    let mut helm_status = String::from(
        "NAME: billing\nLAST DEPLOYED: Thu Jan 30 09:12:00 2026\nNAMESPACE: prod\nSTATUS: deployed\nREVISION: 107\nRESOURCES:\n==> v1/Pod(related)\nNAME                             READY   STATUS             RESTARTS   AGE\n",
    );
    for i in 1..=115 {
        helm_status.push_str(&format!(
            "billing-api-7f9b8c-pod{i:03}        1/1     Running            0          2d\n"
        ));
    }
    helm_status.push_str(
        "billing-api-7f9b8c-bad99         0/1     CrashLoopBackOff   9          8m\n\nNOTES:\nService URL: https://billing.internal.example.com\n",
    );

    let mut docker_ps = String::from(
        "NAME                 IMAGE                  COMMAND                   SERVICE     CREATED       STATUS                       PORTS\n",
    );
    for i in 1..=80 {
        docker_ps.push_str(&format!(
            "shop-worker-{i:<3}      ghcr.io/acme/wrk:1.4   \"worker --queues=all\"     worker      3 hours ago   Up 3 hours (healthy)         8080/tcp\n"
        ));
    }
    docker_ps.push_str(
        "shop-migrate-1       ghcr.io/acme/api:1.4   \"./migrate up\"            migrate     6 min ago     Exited (1) 5 minutes ago\n",
    );

    let mut podman_ps = String::from(
        "CONTAINER ID  IMAGE                  COMMAND           CREATED       STATUS                     PORTS      NAMES\n",
    );
    for i in 1..=85 {
        podman_ps.push_str(&format!(
            "a1b2c3d4e{i:03}  ghcr.io/acme/api:1.4   \"./api-server\"    2 hours ago   Up 2 hours (healthy)       8080/tcp   app_api_{i}\n"
        ));
    }
    podman_ps.push_str(
        "f9e8d7c6b5a4  ghcr.io/acme/cron:1.4  \"./cron-runner\"   1 hour ago    Exited (137) 4 minutes ago            app_cron_1\n",
    );

    let mut grun = String::from(
        "   SERVICE              REGION       URL                                              LAST DEPLOYED BY        LAST DEPLOYED AT\n",
    );
    for i in 1..=70 {
        grun.push_str(&format!(
            "✓  svc-edge-{i:03}         us-central1  https://svc-edge-{i:03}-abc-uc.a.run.app         deploy@acme.iam         2026-01-29T09:00:00Z\n"
        ));
    }
    grun.push_str(
        "!  svc-checkout-err     us-central1  https://svc-checkout-err-abc-uc.a.run.app      deploy@acme.iam         2026-01-29T09:05:00Z\n",
    );

    let mut gke = String::from(
        "NAME            LOCATION       MASTER_VERSION   MASTER_IP     MACHINE_TYPE   NODE_VERSION     NUM_NODES  STATUS\n",
    );
    for i in 1..=75 {
        gke.push_str(&format!(
            "prod-gke-{i:03}    us-central1-a  1.30.5-gke.1000  34.10.0.{:<3}   e2-standard-4  1.30.5-gke.1000  6          RUNNING\n",
            (i % 250) + 1
        ));
    }
    gke.push_str(
        "staging-gke-01  us-central1-b  1.30.5-gke.1000  34.10.1.9     e2-standard-4  1.30.5-gke.1000  3          DEGRADED\n",
    );

    let mut az_wa = String::from(
        "Name               Location    State      AvailabilityState    ResourceGroup    DefaultHostName\n\
         -----------------  ----------  ---------  -------------------  ---------------  -----------------------------------------\n",
    );
    for i in 1..=75 {
        az_wa.push_str(&format!(
            "web-frontend-{i:03}   eastus      Running    Normal               rg-prod          web-frontend-{i:03}.azurewebsites.net\n"
        ));
    }
    az_wa.push_str(
        "web-checkout-01    eastus      Stopped    Normal               rg-prod          web-checkout-01.azurewebsites.net\n",
    );

    let mut az_ca = String::from(
        "Name               Location    ResourceGroup    ProvisioningState    RunningStatus    Fqdn\n\
         -----------------  ----------  ---------------  -------------------  ---------------  ----------------------------------------------------------\n",
    );
    for i in 1..=70 {
        az_ca.push_str(&format!(
            "ca-worker-{i:03}      eastus      rg-prod          Succeeded            Running          ca-worker-{i:03}.eastus.azurecontainerapps.io\n"
        ));
    }
    az_ca.push_str(
        "ca-jobs-stopped    eastus      rg-prod          Succeeded            Stopped          ca-jobs-stopped.eastus.azurecontainerapps.io\n",
    );

    let mut pip_raw = String::from(
        "Found 65 known vulnerabilities in 65 packages\n\
         Name             Version  ID                  Fix Versions  Aliases         Description\n\
         ---------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------\n\
         cryptography     41.0.3   PYSEC-2023-254      41.0.6        CVE-2023-49083  NULL-dereference when loading PKCS7 certificates\n",
    );
    for i in 0..64 {
        pip_raw.push_str(&format!(
            "urllib3-{i:02}       1.26.{:<2}  GHSA-aaaa-bbbb-{i:04} 1.26.19       CVE-2024-{i:05}   Proxy header leak across cross-origin redirects in urllib3\n",
            i % 20
        ));
    }

    let mut ba_raw = String::new();
    for i in 0..45 {
        ba_raw.push_str(&format!(
            "Name: lowgem-{i:02}\nVersion: 1.0.{i}\nAdvisory: CVE-2024-10{i:02}\nCriticality: Low\nURL: https://example.test/adv/{i}\nTitle: Minor low-impact disclosure in lowgem-{i:02}\nSolution: upgrade to >= 1.0.99\n\n"
        ));
    }
    ba_raw.push_str(
        "Name: rack\nVersion: 2.2.6\nCVE: CVE-2024-99999\nCriticality: Critical\nTitle: RCE in Rack\nSolution: upgrade to >= 2.2.9\n\nVulnerabilities found!\n",
    );

    let json_machine_raw = serde_json::to_string_pretty(&json!({
        "items": (0..220).map(|i| json!({"name": format!("svc-{i:03}"), "status": "ok"})).collect::<Vec<_>>()
    }))
    .unwrap();

    let mut recalls: Vec<(&str, String, &[u8])> = Vec::new();

    // -----------------------------------------------------------------------
    // 1. Anthropic `/v1/messages`: Outlines + Wave 31-8 views + secret tfvars + bypass flags + Turn 2 StickyCache
    let anth_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "Reading configs and checking stack.", "signature": "sig_w33_anth_01"},
                {"type": "redacted_thinking", "data": "redacted_w33_01=="},
                {"type": "tool_use", "id": "a_aa_yml", "name": "Read", "input": {"file_path": "asyncapi.yaml"}},
                {"type": "tool_use", "id": "a_aa_json", "name": "Read", "input": {"file_path": "specs/payments-asyncapi.json"}},
                {"type": "tool_use", "id": "a_compose", "name": "Read", "input": {"file_path": "docker-compose.yml"}},
                {"type": "tool_use", "id": "a_tf", "name": "Read", "input": {"file_path": "infra/main.tf"}},
                {"type": "tool_use", "id": "a_tfvars", "name": "Read", "input": {"file_path": "infra/prod.tfvars"}},
                {"type": "tool_use", "id": "a_auto_tfvars", "name": "Read", "input": {"file_path": "infra/secrets.auto.tfvars"}},
                {"type": "tool_use", "id": "a_tfvars_json", "name": "Read", "input": {"file_path": "infra/prod.tfvars.json"}},
                {"type": "tool_use", "id": "a_hh", "name": "Bash", "input": {"command": "helm history api"}},
                {"type": "tool_use", "id": "a_cps", "name": "Bash", "input": {"command": "docker compose ps -a"}},
                {"type": "tool_use", "id": "a_grun", "name": "Bash", "input": {"command": "gcloud run services list"}},
                {"type": "tool_use", "id": "a_azwa", "name": "Bash", "input": {"command": "az webapp list -o table"}},
                {"type": "tool_use", "id": "a_pip_fjson", "name": "Bash", "input": {"command": "pip-audit -fjson"}},
                {"type": "tool_use", "id": "a_ba_lu", "name": "Bash", "input": {"command": "bundle-audit check -lu"}},
                {"type": "tool_use", "id": "a_ba_upd", "name": "Bash", "input": {"command": "bundle-audit update"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "a_aa_yml", "content": asyncapi_yaml},
                {"type": "tool_result", "tool_use_id": "a_aa_json", "content": asyncapi_json},
                {"type": "tool_result", "tool_use_id": "a_compose", "content": compose_yml},
                {"type": "tool_result", "tool_use_id": "a_tf", "content": tf_main},
                {"type": "tool_result", "tool_use_id": "a_tfvars", "content": tfvars_hcl},
                {"type": "tool_result", "tool_use_id": "a_auto_tfvars", "content": tfvars_hcl},
                {"type": "tool_result", "tool_use_id": "a_tfvars_json", "content": tfvars_json},
                {"type": "tool_result", "tool_use_id": "a_hh", "content": helm_hist},
                {"type": "tool_result", "tool_use_id": "a_cps", "content": docker_ps},
                {"type": "tool_result", "tool_use_id": "a_grun", "content": grun},
                {"type": "tool_result", "tool_use_id": "a_azwa", "content": az_wa},
                {"type": "tool_result", "tool_use_id": "a_pip_fjson", "content": json_machine_raw},
                {"type": "tool_result", "tool_use_id": "a_ba_lu", "content": ba_raw},
                {"type": "tool_result", "tool_use_id": "a_ba_upd", "content": ba_raw}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_a1 = mock.seen().pop().unwrap().json();
    // Thinking & redacted_thinking blocks untouched!
    assert_eq!(sent_a1["messages"][0], anth_t1["messages"][0]);
    let ab1 = sent_a1["messages"][1]["content"].as_array().unwrap();
    for (idx, label, prefix, needle, orig) in [
        (
            0usize,
            "asyncapi.yaml",
            "[outline: asyncapi.yaml · ",
            "sendOrderCreated00",
            asyncapi_yaml.as_bytes(),
        ),
        (
            1,
            "asyncapi.json",
            "[outline: specs/payments-asyncapi.json · ",
            "receivePayment00",
            asyncapi_json.as_bytes(),
        ),
        (
            2,
            "docker-compose.yml",
            "[outline: docker-compose.yml · ",
            "svc_00",
            compose_yml.as_bytes(),
        ),
        (
            3,
            "infra/main.tf",
            "[outline: infra/main.tf · ",
            "aws_sqs_queue.orders_dlq_00",
            tf_main.as_bytes(),
        ),
        (
            7,
            "helm history",
            "helm history:",
            "#106  failed",
            helm_hist.as_bytes(),
        ),
        (
            8,
            "docker compose ps",
            "docker compose ps:",
            "shop-migrate-1 (migrate)",
            docker_ps.as_bytes(),
        ),
        (
            9,
            "gcloud run services",
            "gcloud run services list:",
            "svc-checkout-err",
            grun.as_bytes(),
        ),
        (
            10,
            "az webapp list",
            "az webapp list:",
            "web-checkout-01",
            az_wa.as_bytes(),
        ),
    ] {
        let s = ab1[idx]["content"].as_str().unwrap();
        assert!(s.starts_with(prefix), "{label}:\n{s}");
        contains(s, needle);
        assert!(
            !s.contains("[stdout:") && !s.contains("[stderr:"),
            "{label} leaked stream ref:\n{s}"
        );
        recalls.push((label, extract_recall_id(s), orig));
    }
    // All 3 secret `.tfvars*` files AND all 3 bypass audit commands passed through 100% untouched!
    assert_eq!(ab1[4]["content"].as_str().unwrap(), tfvars_hcl);
    assert_eq!(ab1[5]["content"].as_str().unwrap(), tfvars_hcl);
    assert_eq!(ab1[6]["content"].as_str().unwrap(), tfvars_json);
    assert_eq!(ab1[11]["content"].as_str().unwrap(), json_machine_raw);
    assert_eq!(ab1[12]["content"].as_str().unwrap(), ba_raw);
    assert_eq!(ab1[13]["content"].as_str().unwrap(), ba_raw);

    // Anthropic Turn 2: StickyCache replays all 8 compacted entries verbatim, secrets/bypasses stay untouched!
    let mut anth_t2 = anth_t1.clone();
    anth_t2["messages"].as_array_mut().unwrap().push(json!({"role": "assistant", "content": [
        {"type": "thinking", "thinking": "All checks verified.", "signature": "sig_w33_anth_02"},
        {"type": "text", "text": "Proceeding."}
    ]}));
    anth_t2["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "Next."}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_a2 = mock.seen().pop().unwrap().json();
    assert_eq!(sent_a2["messages"][1], sent_a1["messages"][1]);
    assert_eq!(sent_a2["messages"][2], anth_t2["messages"][2]);

    // -----------------------------------------------------------------------
    // 2. OpenAI Chat `/v1/chat/completions`: `podman compose ps`, `gcloud container clusters list`, `az containerapp list`
    let chat_t1 = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "user", "content": "Inspect cloud services."},
            {"role": "assistant", "tool_calls": [
                {"id": "oc_podman", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"podman compose ps -a\"}"}},
                {"id": "oc_gke", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"gcloud container clusters list\"}"}},
                {"id": "oc_azca", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"az containerapp list -o table\"}"}},
                {"id": "oc_pip", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"uv run --frozen pip-audit\"}"}},
                {"id": "oc_bypass", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"az containerapp list -o json\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "oc_podman", "content": podman_ps},
            {"role": "tool", "tool_call_id": "oc_gke", "content": gke},
            {"role": "tool", "tool_call_id": "oc_azca", "content": az_ca},
            {"role": "tool", "tool_call_id": "oc_pip", "content": pip_raw},
            {"role": "tool", "tool_call_id": "oc_bypass", "content": json_machine_raw}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &oai_headers,
                &serde_json::to_vec(&chat_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_c1 = mock.seen().pop().unwrap().json();
    for (idx, label, prefix, needle, orig) in [
        (
            2usize,
            "podman compose ps",
            "podman compose ps:",
            "app_cron_1",
            podman_ps.as_bytes(),
        ),
        (
            3,
            "gcloud container clusters",
            "gcloud container clusters list:",
            "staging-gke-01",
            gke.as_bytes(),
        ),
        (
            4,
            "az containerapp list",
            "az containerapp list:",
            "ca-jobs-stopped",
            az_ca.as_bytes(),
        ),
        (
            5,
            "uv run pip-audit",
            "pip-audit:",
            "cryptography 41.0.3",
            pip_raw.as_bytes(),
        ),
    ] {
        let s = sent_c1["messages"][idx]["content"].as_str().unwrap();
        assert!(s.starts_with(prefix), "{label}:\n{s}");
        contains(s, needle);
        assert!(!s.contains("[stdout:"), "{label} leaked [stdout:\n{s}");
        recalls.push((label, extract_recall_id(s), orig));
    }
    assert_eq!(
        sent_c1["messages"][6]["content"].as_str().unwrap(),
        json_machine_raw
    );

    // -----------------------------------------------------------------------
    // 3. OpenAI Responses `/v1/responses`: `reasoning` item preserved verbatim + paired `helm status` / `docker-compose ps` / `bundle audit` + Turn 2 StickyCache
    let resp_t1 = json!({
        "model": "o3",
        "input": [
            {"type": "message", "role": "user", "content": "Audit deployment."},
            {"type": "reasoning", "id": "rs_w33_1", "status": "completed", "summary": [{"type": "summary_text", "text": "Checking helm status and gems"}], "encrypted_content": "enc_w33_blob_001=="},
            {"type": "function_call", "call_id": "fc_hs", "name": "shell", "arguments": "{\"command\":\"helm status billing --show-resources\"}"},
            {"type": "function_call", "call_id": "fc_dc", "name": "shell", "arguments": "{\"command\":\"docker-compose ps -a\"}"},
            {"type": "function_call", "call_id": "fc_ba", "name": "shell", "arguments": "{\"command\":\"bundle exec bundle audit\"}"},
            {"type": "function_call_output", "call_id": "fc_hs", "output": helm_status},
            {"type": "function_call_output", "call_id": "fc_dc", "output": docker_ps},
            {"type": "function_call_output", "call_id": "fc_ba", "output": ba_raw}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &oai_headers,
                &serde_json::to_vec(&resp_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_r1 = mock.seen().pop().unwrap().json();
    assert_eq!(
        sent_r1["input"][1], resp_t1["input"][1],
        "reasoning item must stay verbatim"
    );
    for (idx, label, prefix, needle, orig) in [
        (
            5usize,
            "responses helm status",
            "helm status: billing",
            "CrashLoopBackOff",
            helm_status.as_bytes(),
        ),
        (
            6,
            "responses docker-compose ps",
            "docker compose ps:",
            "shop-migrate-1 (migrate)",
            docker_ps.as_bytes(),
        ),
        (
            7,
            "responses bundle audit",
            "bundle-audit:",
            "[critical] rack 2.2.6",
            ba_raw.as_bytes(),
        ),
    ] {
        let s = sent_r1["input"][idx]["output"].as_str().unwrap();
        assert!(s.starts_with(prefix), "{label}:\n{s}");
        contains(s, needle);
        assert!(!s.contains("[stdout:"), "{label} leaked [stdout:\n{s}");
        recalls.push((label, extract_recall_id(s), orig));
    }

    let mut resp_t2 = resp_t1.clone();
    resp_t2["input"].as_array_mut().unwrap().push(json!({
        "type": "reasoning",
        "id": "rs_w33_2",
        "status": "completed",
        "encrypted_content": "enc_w33_blob_002=="
    }));
    resp_t2["input"].as_array_mut().unwrap().push(json!({
        "type": "message",
        "role": "user",
        "content": "Summarize."
    }));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &oai_headers,
                &serde_json::to_vec(&resp_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_r2 = mock.seen().pop().unwrap().json();
    assert_eq!(sent_r2["input"][1], resp_t2["input"][1]);
    assert_eq!(sent_r2["input"][5], sent_r1["input"][5]);
    assert_eq!(sent_r2["input"][6], sent_r1["input"][6]);
    assert_eq!(sent_r2["input"][7], sent_r1["input"][7]);
    assert_eq!(sent_r2["input"][8], resp_t2["input"][8]);

    // -----------------------------------------------------------------------
    // 4. Google Gemini `:generateContent`: `thought: true` + `thoughtSignature` + `podman-compose ps` + `helm history` + secret `prod.tfvars.json` structured object
    let gem_t1 = json!({
        "contents": [
            {"role": "model", "parts": [
                {"thought": true, "text": "Checking helm history, podman-compose, compose.yaml, and tfvars."},
                {"thoughtSignature": "sig_w33_gem_01", "functionCall": {"id": "g_hh", "name": "run_shell", "args": {"command": "helm history api"}}},
                {"functionCall": {"id": "g_pcps", "name": "run_shell", "args": {"command": "podman-compose ps -a"}}},
                {"functionCall": {"id": "g_comp", "name": "read_file", "args": {"file_path": "compose.yaml"}}},
                {"functionCall": {"id": "g_tfvars", "name": "read_file", "args": {"file_path": "infra/prod.tfvars.json"}}},
                {"functionCall": {"id": "g_bypass", "name": "run_shell", "args": {"command": "pip-audit -fjson"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"id": "g_hh", "name": "run_shell", "response": {"output": helm_hist}}},
                {"functionResponse": {"id": "g_pcps", "name": "run_shell", "response": {"output": podman_ps}}},
                {"functionResponse": {"id": "g_comp", "name": "read_file", "response": {"content": compose_yml}}},
                {"functionResponse": {"id": "g_tfvars", "name": "read_file", "response": Value::Object(tfvars_json_map.clone())}},
                {"functionResponse": {"id": "g_bypass", "name": "run_shell", "response": {"output": json_machine_raw}}}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1beta/models/gemini-2.5-pro:generateContent",
                &gem_headers,
                &serde_json::to_vec(&gem_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_g1 = mock.seen().pop().unwrap().json();
    assert_eq!(
        sent_g1["contents"][0], gem_t1["contents"][0],
        "Gemini thought + thoughtSignature untouched"
    );
    let g_hh = sent_g1["contents"][1]["parts"][0]["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap();
    let g_pcps = sent_g1["contents"][1]["parts"][1]["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap();
    let g_comp = sent_g1["contents"][1]["parts"][2]["functionResponse"]["response"]["content"]
        .as_str()
        .unwrap();
    assert!(
        g_hh.starts_with("helm history:") && !g_hh.contains("[stdout:"),
        "{g_hh}"
    );
    assert!(
        g_pcps.starts_with("podman compose ps:") && !g_pcps.contains("[stdout:"),
        "{g_pcps}"
    );
    assert!(
        g_comp.starts_with("[outline: compose.yaml · ") && g_comp.contains("svc_00"),
        "{g_comp}"
    );
    // Secret `prod.tfvars.json` structured object AND `pip-audit -fjson` passed through untouched!
    assert_eq!(
        sent_g1["contents"][1]["parts"][3]["functionResponse"]["response"],
        Value::Object(tfvars_json_map)
    );
    assert_eq!(
        sent_g1["contents"][1]["parts"][4]["functionResponse"]["response"]["output"]
            .as_str()
            .unwrap(),
        json_machine_raw
    );
    recalls.push((
        "gemini helm history",
        extract_recall_id(g_hh),
        helm_hist.as_bytes(),
    ));
    recalls.push((
        "gemini podman-compose ps",
        extract_recall_id(g_pcps),
        podman_ps.as_bytes(),
    ));
    recalls.push((
        "gemini compose.yaml",
        extract_recall_id(g_comp),
        compose_yml.as_bytes(),
    ));

    let mut gem_t2 = gem_t1.clone();
    gem_t2["contents"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "model", "parts": [{"text": "Done."}]}));
    gem_t2["contents"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "parts": [{"text": "Next."}]}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1beta/models/gemini-2.5-pro:generateContent",
                &gem_headers,
                &serde_json::to_vec(&gem_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_g2 = mock.seen().pop().unwrap().json();
    assert_eq!(sent_g2["contents"][1], sent_g1["contents"][1]);

    proxy.stop();

    // Exact byte-for-byte recall for EVERY compacted result across all 4 providers!
    for (label, id, orig) in &recalls {
        assert_eq!(
            recall(root, id).stdout,
            *orig,
            "exact recall mismatch for {label}"
        );
    }
    // Range recall on `asyncapi.yaml` outline!
    let range = justless(root, &["recall", &recalls[0].1, "--from", "1", "--to", "4"]);
    assert!(range.status.success(), "{}", text(&range.stderr));
    contains(&text(&range.stdout), "asyncapi: 3.0.0");

    // ZERO prefix_drift across all 7 requests (Anthropic 2 + Chat 1 + Responses 2 + Gemini 2)!
    let records = ledger(root);
    assert_eq!(records.len(), 7);
    for (idx, rec) in records.iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }
}

#[test]
fn provider_block_resilience_thinking_redacted_clearing_fallback_and_cache_control_e2e() {
    let (dir, mock, proxy) = session(
        |request| {
            if text(&request.body).contains("clear_tool_uses_20250919") {
                Reply::Json(
                    400,
                    json!({"type":"error","error":{"type":"invalid_request_error",
                        "message":"claude-x-think does not support 'clear_tool_uses_20250919'"}}),
                )
            } else {
                ok_json()
            }
        },
        &format!("{CLEARING} --compact-live"),
    );
    let root = dir.path();
    let headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-think-fallback"),
    ];

    let big_json = live_json_payload();
    let big_log = live_structured_log_payload();

    // Turn 1: below clearing threshold -> live compaction compacts `tu_00` while preserving
    // `thinking` (`signature`), `redacted_thinking` (`data`), and `cache_control` breakpoints verbatim!
    let t1 = json!({
        "model": "claude-x-think",
        "max_tokens": 4096,
        "thinking": {"type": "enabled", "budget_tokens": 8192},
        "system": [{"type": "text", "text": "Coding agent.", "cache_control": {"type": "ephemeral"}}],
        "messages": [
            {"role": "user", "content": "Diagnose cluster."},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "Step 1 reasoning.", "signature": "sig_fallback_001"},
                {"type": "redacted_thinking", "data": "redacted_fallback_001=="},
                {"type": "tool_use", "id": "tu_00", "name": "Bash", "input": {"command": "curl /items"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_00", "content": big_json}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&t1).unwrap()
            )
            .status(),
        200
    );
    let sent_t1 = mock.seen().pop().unwrap().json();
    assert_eq!(sent_t1["thinking"], t1["thinking"]);
    assert_eq!(sent_t1["messages"][1], t1["messages"][1]);
    let t1_compacted = sent_t1["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&t1_compacted, "[justless recall ");
    let t1_recall_id = extract_recall_id(&t1_compacted);

    // Turn 2: grows past clearing threshold (6 uses) so proxy adds `clear_tool_uses_20250919`,
    // upstream refuses with 400 -> fallback retries WITHOUT clearing edit while KEEPING
    // Turn 1's sticky-replayed prefix, Turn 2's live compaction, AND all signed thinking blocks intact!
    let mut t2_msgs = t1["messages"].as_array().unwrap().clone();
    // Slide `cache_control` onto Turn 1's tool_result as Claude Code does.
    t2_msgs[2]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
    for i in 1..5 {
        let id = format!("tu_{i:02}");
        t2_msgs.push(json!({
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": format!("Step {i} reasoning."), "signature": format!("sig_fallback_{i:03}")},
                {"type": "redacted_thinking", "data": format!("redacted_fallback_{i:03}==")},
                {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": format!("cmd_{i}")}}
            ]
        }));
        t2_msgs.push(json!({
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": id, "content": tool_output(2000)}]
        }));
    }
    t2_msgs.push(json!({
        "role": "assistant",
        "content": [
            {"type": "thinking", "thinking": "Inspecting live logs.", "signature": "sig_fallback_005"},
            {"type": "tool_use", "id": "tu_05", "name": "Bash", "input": {"command": "docker logs api"}}
        ]
    }));
    t2_msgs.push(json!({
        "role": "user",
        "content": [{"type": "tool_result", "tool_use_id": "tu_05", "content": big_log}]
    }));
    let t2 = json!({
        "model": "claude-x-think",
        "max_tokens": 4096,
        "thinking": {"type": "enabled", "budget_tokens": 8192},
        "system": t1["system"],
        "messages": t2_msgs
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&t2).unwrap()
            )
            .status(),
        200
    );
    let seen = mock.seen();
    assert_eq!(
        seen.len(),
        3,
        "Turn 1 + refused Turn 2 + fallback retry Turn 2"
    );
    assert!(our_edit(&seen[1].json()).is_some());
    let fallback_sent = seen[2].json();
    assert!(our_edit(&fallback_sent).is_none());
    assert!(seen[2].header("anthropic-beta").is_none());
    // Turn 1's sticky compaction MUST survive the clearing fallback so `sig_fallback_001`..`005` stay valid!
    assert_eq!(
        fallback_sent["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap(),
        t1_compacted
    );
    assert_eq!(
        fallback_sent["messages"][2]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    // Every `thinking` (`signature`) and `redacted_thinking` (`data`) block survived verbatim!
    for idx in [1usize, 3, 5, 7, 9, 11] {
        assert_eq!(fallback_sent["messages"][idx], t2["messages"][idx]);
    }
    let t2_compacted = fallback_sent["messages"][12]["content"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    contains(&t2_compacted, "[justless recall ");
    let t2_recall_id = extract_recall_id(&t2_compacted);

    // Turn 3: model is remembered as refused; BOTH Turn 1 and Turn 2 replay verbatim with ZERO prefix_drift!
    let mut t3 = t2.clone();
    t3["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "assistant", "content": "Root cause identified."}));
    t3["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "Apply fix."}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &headers,
                &serde_json::to_vec(&t3).unwrap()
            )
            .status(),
        200
    );
    let sent_t3 = mock.seen().pop().unwrap().json();
    assert!(our_edit(&sent_t3).is_none());
    assert_eq!(
        sent_t3["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap(),
        t1_compacted
    );
    assert_eq!(
        sent_t3["messages"][12]["content"][0]["content"]
            .as_str()
            .unwrap(),
        t2_compacted
    );

    proxy.stop();

    assert_eq!(recall(root, &t1_recall_id).stdout, big_json.as_bytes());
    assert_eq!(recall(root, &t2_recall_id).stdout, big_log.as_bytes());
    let records = ledger(root);
    assert_eq!(records.len(), 3);
    assert_eq!(records[1]["mode"], "fallback");
    for (idx, rec) in records.iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }
}

#[test]
fn wave34_outlines_kube_events_audit_deny_gh_list_and_k8s_secret_isolation_e2e() {
    let (dir, mock, proxy) = session(|_| ok_json(), "--no-clear --compact-live");
    let root = dir.path();
    let anth_headers = [
        ("content-type", "application/json"),
        ("x-api-key", "sk-ant-w34"),
    ];
    let oai_headers = [
        ("content-type", "application/json"),
        ("authorization", "Bearer sk-oai-w34"),
    ];
    let gem_headers = [
        ("content-type", "application/json"),
        ("x-goog-api-key", "gem-w34"),
    ];

    // Wave 34 fixtures (> 8 KiB each).
    let mut makefile = String::from(
        ".PHONY: all build test lint fmt check clean deploy\n\n\
         APP_NAME := billing-service\n\
         GO_FLAGS := -race -count=1\n\n",
    );
    for i in 0..50 {
        makefile.push_str(&format!(
            "service-target-{i:02}: build\n\
             \t@echo \"Running workflow step {i:02} for $(APP_NAME)\"\n\
             \t@cargo check --package service_{i:02} --all-targets\n\
             \t@cargo test --package service_{i:02} --lib -- --nocapture\n\n"
        ));
    }

    let mut scripts_map = Map::new();
    scripts_map.insert("dev".into(), json!("vite --port 3000"));
    scripts_map.insert("build".into(), json!("tsc -b && vite build"));
    scripts_map.insert("test".into(), json!("vitest run"));
    for i in 0..22 {
        scripts_map.insert(
            format!("codegen:module-{i:02}"),
            json!(format!("tsx scripts/codegen.ts --module mod-{i:02}")),
        );
    }
    let mut deps_map = Map::new();
    let mut dev_deps_map = Map::new();
    for i in 0..95 {
        deps_map.insert(format!("@acme/runtime-pkg-{i:03}"), json!("^2.1.0"));
        dev_deps_map.insert(format!("@acme/tooling-pkg-{i:03}"), json!("^1.4.0"));
    }
    let package_json = serde_json::to_string_pretty(&json!({
        "name": "@acme/web-console",
        "version": "4.2.0",
        "private": true,
        "type": "module",
        "packageManager": "pnpm@9.15.0",
        "workspaces": ["apps/*", "packages/*"],
        "exports": {
            ".": {"types": "./dist/index.d.ts", "import": "./dist/index.js"},
            "./client": {"types": "./dist/client.d.ts", "import": "./dist/client.js"}
        },
        "scripts": Value::Object(scripts_map),
        "dependencies": Value::Object(deps_map),
        "devDependencies": Value::Object(dev_deps_map)
    }))
    .unwrap();

    let mut k8s_stack = String::from(
        "\
apiVersion: apps/v1
kind: Deployment
metadata:
  name: billing-api
  namespace: prod
spec:
  replicas: 3
  template:
    spec:
      containers:
        - name: api
          image: ghcr.io/acme/billing-api:2.4.0
          ports:
            - containerPort: 8080
          env:
            - name: DB_URL
              valueFrom:
                secretKeyRef:
                  name: billing-db-creds
                  key: url
---
apiVersion: v1
kind: Service
metadata:
  name: billing-api
  namespace: prod
spec:
  type: ClusterIP
  ports:
    - port: 80
      targetPort: 8080
---
apiVersion: autoscaling/v2
kind: HorizontalPodAutoscaler
metadata:
  name: billing-api
  namespace: prod
spec:
  scaleTargetRef:
    apiVersion: apps/v1
    kind: Deployment
    name: billing-api
  minReplicas: 2
  maxReplicas: 12
",
    );
    for i in 0..32 {
        k8s_stack.push_str(&format!(
            "\
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: worker-shard-{i:02}
  namespace: prod
spec:
  replicas: 2
  template:
    spec:
      containers:
        - name: worker
          image: ghcr.io/acme/worker:2.4.{i}
          ports:
            - containerPort: 90{i:02}
"
        ));
    }

    let secret_sentinel = ["K8S_E2E_SECRET_", "VALUE_", "NEVER_LEAK"].concat();
    let mut k8s_secret = String::from(
        "\
apiVersion: v1
kind: Secret
metadata:
  name: billing-db-creds
  namespace: prod
type: Opaque
stringData:
",
    );
    for i in 0..170 {
        k8s_secret.push_str(&format!(
            "  CRED_{i:03}: \"{secret_sentinel}_item_{i:03}_padding\"\n"
        ));
    }
    let k8s_mixed_secret = format!("{k8s_stack}\n---\n{k8s_secret}");
    let mut secret_json_data = Map::new();
    for i in 0..160 {
        secret_json_data.insert(
            format!("KEY_{i:03}"),
            json!(format!("{secret_sentinel}_json_{i:03}")),
        );
    }
    let k8s_secret_json_obj = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "billing-db-creds", "namespace": "prod"},
        "stringData": Value::Object(secret_json_data)
    });

    let mut kube_events = String::from(
        "NAMESPACE   LAST SEEN              TYPE      REASON             OBJECT                         MESSAGE\n",
    );
    for i in 1..=30 {
        let pod = format!("Pod/api-7f9b8c-p{i:02}x9");
        let age = format!("{}m", i + 2);
        kube_events.push_str(&format!(
            "prod        {age:<22} Normal    Scheduled          {pod:<30} Successfully assigned prod/api-{i:02} to node-01\n\
             prod        {age:<22} Normal    Pulled             {pod:<30} Container image \"ghcr.io/acme/api:1.4\" already present on machine\n\
             prod        {age:<22} Normal    Created            {pod:<30} Created container app\n\
             prod        {age:<22} Normal    Started            {pod:<30} Started container app\n"
        ));
    }
    kube_events.push_str(
        "prod        4m12s                  Warning   BackOff            Pod/api-01                     Back-off restarting failed container app\n\
         prod        1m02s                  Warning   FailedMount        Pod/db-0                       MountVolume.SetUp failed for volume \"pgdata\"\n",
    );

    let mut cargo_audit_raw = String::new();
    for i in 0..42 {
        cargo_audit_raw.push_str(&format!(
            "Crate:     dep-{i:02}\nVersion:   0.1.{i}\nWarning:   unmaintained\nTitle:     Unmaintained crate {i:02} in transitive tree\nID:        RUSTSEC-2024-{i:04}\nDependency tree:\ndep-{i:02} 0.1.{i}\n└── app 1.0.0\n\n"
        ));
    }
    cargo_audit_raw.push_str(
        "Crate:     tls-core\nVersion:   2.0.0\nTitle:     Certificate validation bypass\nID:        RUSTSEC-2026-0001\nSeverity:  9.1\nSolution:  Upgrade to >=2.0.1\nDependency tree:\ntls-core 2.0.0\n└── app 1.0.0\n\nerror: 1 vulnerability found!\n",
    );

    let mut cargo_deny_raw = String::new();
    for i in 0..45 {
        cargo_deny_raw.push_str(&format!(
            "error[unlicensed]: failed to satisfy license requirements\n   ┌─ Cargo.lock:{}:1\n   │\n{} │ dep_{i:02} 1.0.0 registry+https://github.com/rust-lang/crates.io-index\n   │ ─── license expression was not encountered\n\n",
            10 + i * 4,
            10 + i * 4
        ));
    }
    cargo_deny_raw.push_str("advisories ok, bans ok, licenses FAILED, sources ok\n");

    let mut gh_runs = String::from(
        "STATUS  TITLE                                            WORKFLOW  BRANCH  EVENT  ID          ELAPSED  AGE\n",
    );
    for i in 1..=95 {
        let (status, title) = if i == 68 {
            ("X", "fix(billing): reject negative invoice total")
        } else {
            ("✓", "chore(deps): sync workspace lockfile")
        };
        gh_runs.push_str(&format!(
            "{status:<7} {title:<48} CI        main    push   {}  2m14s    {}m\n",
            9_800_000_000u64 + i as u64,
            i
        ));
    }

    let mut gh_prs = String::from(
        "Showing 95 of 240 open pull requests in acme/widget\n\nID      TITLE                                                      BRANCH                          CREATED AT\n",
    );
    for i in 1..=95 {
        gh_prs.push_str(&format!(
            "#{:<6} {:<58} {:<31} about {} hours ago\n",
            500 + i,
            format!("feat(api): add cursor pagination batch {i:02}"),
            format!("feat/cursor-page-{i:02}"),
            i
        ));
    }

    let machine_json = serde_json::to_string_pretty(&json!({
        "items": (0..220).map(|i| json!({"id": i, "status": "ok"})).collect::<Vec<_>>()
    }))
    .unwrap();

    let mut recalls: Vec<(&str, String, &[u8])> = Vec::new();

    // -----------------------------------------------------------------------
    // 1. Anthropic `/v1/messages`: Wave 34 outlines + views + K8s Secret isolation + bypasses + Turn 2 StickyCache
    let anth_t1 = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 1024,
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "a_mk", "name": "Read", "input": {"file_path": "Makefile"}},
                {"type": "tool_use", "id": "a_pkg", "name": "Read", "input": {"file_path": "package.json"}},
                {"type": "tool_use", "id": "a_k8s", "name": "Read", "input": {"file_path": "k8s/stack.yaml"}},
                {"type": "tool_use", "id": "a_sec", "name": "Read", "input": {"file_path": "k8s/db-secret.yaml"}},
                {"type": "tool_use", "id": "a_mix_sec", "name": "Read", "input": {"file_path": "k8s/mixed.yaml"}},
                {"type": "tool_use", "id": "a_ke", "name": "Bash", "input": {"command": "kubectl events -A"}},
                {"type": "tool_use", "id": "a_ca", "name": "Bash", "input": {"command": "mise exec -- cargo audit"}},
                {"type": "tool_use", "id": "a_cd", "name": "Bash", "input": {"command": "mise x -C packages/api -- cargo-deny check"}},
                {"type": "tool_use", "id": "a_ghr", "name": "Bash", "input": {"command": "volta run --node 20 gh run list"}},
                {"type": "tool_use", "id": "a_ke_rej", "name": "Bash", "input": {"command": "kubectl events -o json"}},
                {"type": "tool_use", "id": "a_ca_rej", "name": "Bash", "input": {"command": "mise exec -- cargo audit --json"}},
                {"type": "tool_use", "id": "a_cd_rej", "name": "Bash", "input": {"command": "cargo deny check --format json"}},
                {"type": "tool_use", "id": "a_gh_rej", "name": "Bash", "input": {"command": "gh run list --json databaseId"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "a_mk", "content": makefile},
                {"type": "tool_result", "tool_use_id": "a_pkg", "content": package_json},
                {"type": "tool_result", "tool_use_id": "a_k8s", "content": k8s_stack},
                {"type": "tool_result", "tool_use_id": "a_sec", "content": k8s_secret},
                {"type": "tool_result", "tool_use_id": "a_mix_sec", "content": k8s_mixed_secret},
                {"type": "tool_result", "tool_use_id": "a_ke", "content": kube_events},
                {"type": "tool_result", "tool_use_id": "a_ca", "content": cargo_audit_raw},
                {"type": "tool_result", "tool_use_id": "a_cd", "content": cargo_deny_raw},
                {"type": "tool_result", "tool_use_id": "a_ghr", "content": gh_runs},
                {"type": "tool_result", "tool_use_id": "a_ke_rej", "content": machine_json},
                {"type": "tool_result", "tool_use_id": "a_ca_rej", "content": machine_json},
                {"type": "tool_result", "tool_use_id": "a_cd_rej", "content": machine_json},
                {"type": "tool_result", "tool_use_id": "a_gh_rej", "content": machine_json}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_a1 = mock.seen().pop().unwrap().json();
    let ab1 = sent_a1["messages"][1]["content"].as_array().unwrap();
    for (idx, label, prefix, needle, orig) in [
        (
            0usize,
            "Makefile",
            "[outline: Makefile · ",
            "service-target-00",
            makefile.as_bytes(),
        ),
        (
            1,
            "package.json",
            "[outline: package.json · ",
            "@acme/web-console@4.2.0",
            package_json.as_bytes(),
        ),
        (
            2,
            "k8s/stack.yaml",
            "[outline: k8s/stack.yaml · ",
            "prod/billing-api",
            k8s_stack.as_bytes(),
        ),
        (
            5,
            "kubectl events",
            "kubectl events:",
            "Warning   BackOff",
            kube_events.as_bytes(),
        ),
        (
            6,
            "mise exec -- cargo audit",
            "cargo audit:",
            "RUSTSEC-2026-0001",
            cargo_audit_raw.as_bytes(),
        ),
        (
            7,
            "mise x -- cargo-deny check",
            "lint:",
            "error unlicensed ×45",
            cargo_deny_raw.as_bytes(),
        ),
        (
            8,
            "volta run gh run list",
            "gh run list:",
            "fix(billing): reject negative invoice total",
            gh_runs.as_bytes(),
        ),
    ] {
        let s = ab1[idx]["content"].as_str().unwrap();
        assert!(s.starts_with(prefix), "{label}:\n{s}");
        contains(s, needle);
        assert!(
            !s.contains("[stdout:") && !s.contains("[stderr:"),
            "{label} leaked stream ref:\n{s}"
        );
        assert!(
            !s.contains(&secret_sentinel),
            "{label} leaked secret sentinel:\n{s}"
        );
        recalls.push((label, extract_recall_id(s), orig));
    }
    // K8s Secret manifests AND all 4 rejected bypass commands passed through 100% untouched!
    assert_eq!(ab1[3]["content"].as_str().unwrap(), k8s_secret);
    assert_eq!(ab1[4]["content"].as_str().unwrap(), k8s_mixed_secret);
    assert_eq!(ab1[9]["content"].as_str().unwrap(), machine_json);
    assert_eq!(ab1[10]["content"].as_str().unwrap(), machine_json);
    assert_eq!(ab1[11]["content"].as_str().unwrap(), machine_json);
    assert_eq!(ab1[12]["content"].as_str().unwrap(), machine_json);

    // Anthropic Turn 2: StickyCache replays all 7 compacted items verbatim; K8s secrets stay uncached!
    let mut anth_t2 = anth_t1.clone();
    anth_t2["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "assistant", "content": "Audited stack."}));
    anth_t2["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "content": "Continue."}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/messages",
                &anth_headers,
                &serde_json::to_vec(&anth_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_a2 = mock.seen().pop().unwrap().json();
    assert_eq!(sent_a2["messages"][1], sent_a1["messages"][1]);

    // -----------------------------------------------------------------------
    // 2. OpenAI Chat `/v1/chat/completions`: `asdf exec gh pr list` + `asdf exec kubectl events`
    let chat_t1 = json!({
        "model": "gpt-4o",
        "messages": [
            {"role": "user", "content": "Check PRs and cluster events."},
            {"role": "assistant", "tool_calls": [
                {"id": "c_pr", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"asdf exec gh pr list\"}"}},
                {"id": "c_ev", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"asdf exec kubectl events -A\"}"}},
                {"id": "c_bypass", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"kubectl events -w\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "c_pr", "content": gh_prs},
            {"role": "tool", "tool_call_id": "c_ev", "content": kube_events},
            {"role": "tool", "tool_call_id": "c_bypass", "content": kube_events}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/chat/completions",
                &oai_headers,
                &serde_json::to_vec(&chat_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_c1 = mock.seen().pop().unwrap().json();
    let c_pr = sent_c1["messages"][2]["content"].as_str().unwrap();
    let c_ev = sent_c1["messages"][3]["content"].as_str().unwrap();
    assert!(
        c_pr.contains("#501") && !c_pr.contains("[stdout:"),
        "{c_pr}"
    );
    assert!(
        c_ev.starts_with("kubectl events:") && !c_ev.contains("[stdout:"),
        "{c_ev}"
    );
    assert_eq!(
        sent_c1["messages"][4]["content"].as_str().unwrap(),
        kube_events
    );
    recalls.push((
        "chat gh pr list",
        extract_recall_id(c_pr),
        gh_prs.as_bytes(),
    ));

    // -----------------------------------------------------------------------
    // 3. OpenAI Responses `/v1/responses`: `oc -n prod events` + `mise exec -- cargo audit` + Turn 2 StickyCache
    let resp_t1 = json!({
        "model": "o3",
        "input": [
            {"type": "message", "role": "user", "content": "Inspect OpenShift events and audit."},
            {"type": "function_call", "call_id": "fc_oc", "name": "shell", "arguments": "{\"command\":\"oc -n prod events\"}"},
            {"type": "function_call", "call_id": "fc_ca", "name": "shell", "arguments": "{\"command\":\"mise exec -- cargo audit\"}"},
            {"type": "function_call_output", "call_id": "fc_oc", "output": kube_events},
            {"type": "function_call_output", "call_id": "fc_ca", "output": cargo_audit_raw}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &oai_headers,
                &serde_json::to_vec(&resp_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_r1 = mock.seen().pop().unwrap().json();
    let r_oc = sent_r1["input"][3]["output"].as_str().unwrap();
    let r_ca = sent_r1["input"][4]["output"].as_str().unwrap();
    assert!(
        r_oc.starts_with("oc events:") && r_oc.contains("[L") && !r_oc.contains("[stdout:"),
        "{r_oc}"
    );
    assert!(
        r_ca.starts_with("cargo audit:") && !r_ca.contains("[stdout:"),
        "{r_ca}"
    );

    let mut resp_t2 = resp_t1.clone();
    resp_t2["input"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "message", "role": "user", "content": "Next."}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1/responses",
                &oai_headers,
                &serde_json::to_vec(&resp_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_r2 = mock.seen().pop().unwrap().json();
    assert_eq!(sent_r2["input"][3], sent_r1["input"][3]);
    assert_eq!(sent_r2["input"][4], sent_r1["input"][4]);

    // -----------------------------------------------------------------------
    // 4. Google Gemini `:generateContent`: `package.json` outline + `volta run gh run list` + K8s JSON Secret untouched
    let gem_t1 = json!({
        "contents": [
            {"role": "model", "parts": [
                {"functionCall": {"id": "g_pkg", "name": "read_file", "args": {"file_path": "apps/web/package.json"}}},
                {"functionCall": {"id": "g_ghr", "name": "run_shell", "args": {"command": "volta run --node 20 gh run list"}}},
                {"functionCall": {"id": "g_k8s_sec", "name": "kubectl_get", "args": {"resource": "secret"}}}
            ]},
            {"role": "user", "parts": [
                {"functionResponse": {"id": "g_pkg", "name": "read_file", "response": {"content": package_json}}},
                {"functionResponse": {"id": "g_ghr", "name": "run_shell", "response": {"output": gh_runs}}},
                {"functionResponse": {"id": "g_k8s_sec", "name": "kubectl_get", "response": k8s_secret_json_obj.clone()}}
            ]}
        ]
    });
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1beta/models/gemini-2.5-pro:generateContent",
                &gem_headers,
                &serde_json::to_vec(&gem_t1).unwrap()
            )
            .status(),
        200
    );
    let sent_g1 = mock.seen().pop().unwrap().json();
    let g_pkg = sent_g1["contents"][1]["parts"][0]["functionResponse"]["response"]["content"]
        .as_str()
        .unwrap();
    let g_ghr = sent_g1["contents"][1]["parts"][1]["functionResponse"]["response"]["output"]
        .as_str()
        .unwrap();
    assert!(
        g_pkg.starts_with("[outline: apps/web/package.json · ")
            && g_pkg.contains("@acme/web-console@4.2.0"),
        "{g_pkg}"
    );
    assert!(
        g_ghr.starts_with("gh run list:")
            && g_ghr.contains("fix(billing): reject negative invoice total")
            && !g_ghr.contains("[stdout:"),
        "{g_ghr}"
    );
    assert_eq!(
        sent_g1["contents"][1]["parts"][2]["functionResponse"]["response"],
        k8s_secret_json_obj
    );
    recalls.push((
        "gemini package.json",
        extract_recall_id(g_pkg),
        package_json.as_bytes(),
    ));

    let mut gem_t2 = gem_t1.clone();
    gem_t2["contents"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "model", "parts": [{"text": "Done."}]}));
    gem_t2["contents"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role": "user", "parts": [{"text": "Next."}]}));
    assert_eq!(
        proxy
            .send(
                "POST",
                "/v1beta/models/gemini-2.5-pro:generateContent",
                &gem_headers,
                &serde_json::to_vec(&gem_t2).unwrap()
            )
            .status(),
        200
    );
    let sent_g2 = mock.seen().pop().unwrap().json();
    assert_eq!(sent_g2["contents"][1], sent_g1["contents"][1]);

    proxy.stop();

    // Exact byte-for-byte recall for every compacted result!
    for (label, id, orig) in &recalls {
        assert_eq!(
            recall(root, id).stdout,
            *orig,
            "exact recall mismatch for {label}"
        );
    }
    // Range recall on `Makefile` outline!
    let range = justless(root, &["recall", &recalls[0].1, "--from", "1", "--to", "3"]);
    assert!(range.status.success(), "{}", text(&range.stderr));
    contains(&text(&range.stdout), ".PHONY: all build test lint");

    // ZERO live-compaction observation written for Gemini's K8s Secret JSON object
    // (Anthropic's separate `--tool-use` history archiver archives raw tool results,
    // while live compaction & StickyCache NEVER touch any K8s Secret payload).
    let gemini_secret_marker = format!("{secret_sentinel}_json_");
    let obs_dir = root.join(".justless/observations");
    for entry in fs::read_dir(&obs_dir).unwrap() {
        let body = fs::read_to_string(entry.unwrap().path()).unwrap();
        assert!(
            !body.contains(&gemini_secret_marker),
            "Gemini K8s secret MUST NEVER be archived by live compaction"
        );
    }

    // ZERO prefix_drift across all 7 requests!
    let records = ledger(root);
    assert_eq!(records.len(), 7);
    for (idx, rec) in records.iter().enumerate() {
        assert!(
            rec.get("prefix_drift").is_none(),
            "record {idx} reported unexpected prefix_drift: {rec}"
        );
    }
}

#[test]
fn p0_http11_framing_rejects_smuggled_te_signed_cl_and_excessive_trailers_with_400() {
    let (_dir, mock, proxy) = session(|_| ok_json(), "");

    let mut excessive_trailers =
        b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n"
            .to_vec();
    for i in 0..129 {
        excessive_trailers.extend_from_slice(format!("X-Trailer-{i}: v\r\n").as_bytes());
    }
    excessive_trailers.extend_from_slice(b"\r\n");

    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "gzip, chunked",
            b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: gzip, chunked\r\nConnection: close\r\n\r\n0\r\n\r\n"
                .to_vec(),
        ),
        (
            "chunked, gzip",
            b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked, gzip\r\nConnection: close\r\n\r\n0\r\n\r\n"
                .to_vec(),
        ),
        (
            "chunked, chunked",
            b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked, chunked\r\nConnection: close\r\n\r\n0\r\n\r\n"
                .to_vec(),
        ),
        (
            "TE + CL",
            b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\nConnection: close\r\n\r\n0\r\n\r\n"
                .to_vec(),
        ),
        (
            "Content-Length: +5",
            b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: +5\r\nConnection: close\r\n\r\nhello"
                .to_vec(),
        ),
        (
            "signed chunk size +5",
            b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n+5\r\nhello\r\n0\r\n\r\n"
                .to_vec(),
        ),
        ("129 chunk trailers", excessive_trailers),
    ];

    for (label, raw) in cases {
        let mut stream = connect(proxy.port, 10);
        stream.write_all(&raw).unwrap();
        let resp = read_message(&mut BufReader::new(stream), false)
            .unwrap_or_else(|| panic!("proxy closed without 400 reply for `{label}`"));
        assert_eq!(
            resp.status(),
            400,
            "expected HTTP 400 for `{label}`, got {}: {}",
            resp.status(),
            text(&resp.body)
        );
    }
    assert!(
        mock.seen().is_empty(),
        "rejected framing requests must NEVER reach upstream"
    );
}

#[test]
fn p0_clearing_boundary_rolls_back_on_429_and_500_before_retry_succeeds() {
    let attempts = Arc::new(Mutex::new(0usize));
    let attempts_mock = attempts.clone();
    let (dir, mock, proxy) = session(
        move |_| {
            let mut n = attempts_mock.lock().unwrap();
            *n += 1;
            match *n {
                1 => Reply::Json(
                    429,
                    json!({"type": "error", "error": {"type": "rate_limit_error", "message": "try later"}}),
                ),
                2 => Reply::Json(
                    500,
                    json!({"type": "error", "error": {"type": "api_error", "message": "boom"}}),
                ),
                _ => stream(events("claude-haiku-4-5", Some((4, 2010)), 1500)),
            }
        },
        CLEARING,
    );

    let body = conversation("claude-haiku-4-5", &SIZES);
    let r1 = proxy.post(&[], &body);
    assert_eq!(r1.status(), 429);
    let r2 = proxy.post(&[], &body);
    assert_eq!(r2.status(), 500);
    let r3 = proxy.post(&[], &body);
    assert_eq!(r3.status(), 200);

    proxy.stop();
    assert_eq!(mock.seen().len(), 3);

    // Because 429 and 500 both rolled back the pushed clearing boundary, the
    // 200 retry still computes and records the real payback move (rather than
    // thinking the boundary was already committed on the failed 429 attempt).
    let records = ledger(dir.path());
    assert_eq!(records.len(), 3);
    assert_eq!(records[0]["status"], 429);
    assert_eq!(records[1]["status"], 500);
    assert_eq!(records[2]["status"], 200);
    assert_eq!(records[2]["mode"], "cleared");
    assert_eq!(records[2]["boundary"], 4);
    assert_eq!(records[2]["move"], "payback");

    let saved: Value = serde_json::from_slice(
        &fs::read(dir.path().join(".justless/proxy/conversations.json")).unwrap(),
    )
    .unwrap();
    let boundaries = saved["conversations"]["toolu_00"]["boundaries"]
        .as_array()
        .unwrap();
    assert_eq!(boundaries, &[json!("toolu_03")]);
}
