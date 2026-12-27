use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{BIN, has, mcp_session, starts, text};

fn mixed_fixture() -> TempDir {
    let target = TempDir::new().unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/mixed");
    for file in [
        "frontend/orders.ts",
        "frontend/format.ts",
        "backend/orders.py",
        "db/schema.sql",
        "docs/operations.md",
        "backend/settings.custom",
    ] {
        let path = target.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::copy(source.join(file), path).unwrap();
    }
    target
}

/// `justless mcp --root ROOT` answering `lines`.
fn exchange(root: &Path, lines: &[String]) -> Vec<Value> {
    let mut command = Command::new(BIN);
    command.args(["mcp", "--root"]).arg(root).current_dir(root);
    mcp_session(command.env_remove("CLAUDE_PROJECT_DIR"), lines).1
}

/// `justless mcp` without `--root`, in `cwd` with `env`: its stderr and responses.
fn serve_from(cwd: &Path, env: &[(&str, &Path)], lines: &[String]) -> (String, Vec<Value>) {
    let mut command = Command::new(BIN);
    command
        .arg("mcp")
        .current_dir(cwd)
        .env_remove("CLAUDE_PROJECT_DIR");
    mcp_session(command.envs(env.iter().copied()), lines)
}

fn request(id: impl Into<Value>, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id.into(), "method": method, "params": params}).to_string()
}

fn call(id: impl Into<Value>, name: &str, arguments: Value) -> String {
    let params = json!({"name": name, "arguments": arguments});
    request(id, "tools/call", params)
}

fn initialize(version: &str) -> String {
    let client = json!({"name": "t", "version": "1"});
    let params = json!({"protocolVersion": version, "capabilities": {}, "clientInfo": client});
    request(0, "initialize", params)
}

fn legacy_initialize() -> String {
    initialize("2025-06-18")
}

fn modern_meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn by_id(responses: &[Value], id: impl Into<Value>) -> &Value {
    let id = id.into();
    responses
        .iter()
        .find(|response| response["id"] == id)
        .unwrap_or_else(|| panic!("no response for {id}: {responses:#?}"))
}

fn tool_text(response: &Value) -> String {
    let content = response["result"]["content"].as_array().unwrap();
    let texts = content.iter().map(|item| {
        assert_eq!(item["type"], "text");
        item["text"].as_str().unwrap()
    });
    texts.collect()
}

fn succeeded(response: &Value) -> String {
    assert_eq!(response["result"]["isError"], false, "{response:#}");
    tool_text(response)
}

fn failed(response: &Value) -> String {
    assert_eq!(response["result"]["isError"], true, "{response:#}");
    tool_text(response)
}

fn find_tool<'a>(tools: &'a [Value], name: &str) -> &'a Value {
    tools.iter().find(|tool| tool["name"] == name).unwrap()
}

#[test]
fn legacy_handshake_lists_and_calls_read_only_tools() {
    let fixture = mixed_fixture();
    // [id, tool, arguments]
    let calls = json!([
        ["query", "query", {"symbol": "purchase_orders", "view": "definition"}],
        ["path", "path", {"from": "fetchOrders", "to": "purchase_orders"}],
        ["read", "read", {"file": "frontend/orders.ts", "outline": true}],
        ["read-dot", "read", {"file": "./frontend/orders.ts", "outline": true, "fresh": true}],
        ["read-curdir", "read", {"file": "."}],
        ["expand", "expand", {"file": "frontend/orders.ts", "selector": "fetchOrders"}],
        ["code", "code", {"file": "db/schema.sql", "from": 1, "to": 2}],
        ["context", "context", {"at": "backend/orders.py:7"}],
        ["context-dot", "context", {"at": "./backend/orders.py:7"}],
        ["pack", "pack", {"question": "What breaks if I rename purchase_orders?", "budget": 800}],
        ["find", "find", {"text": "purchase_orders", "limit": 5}],
        ["find-dot", "find", {"text": "purchase_orders", "path": [".", "./db"], "limit": 5}],
        ["lookup", "lookup", {"question": "purchase orders", "limit": 3}],
        ["lookup-empty", "lookup", {"question": "?!"}],
        ["map", "map", {"budget": 1200}],
        ["affected", "affected", {"target": "purchase_orders", "depth": 2}],
        ["affected-both", "affected", {"target": "purchase_orders", "changes": true}],
        // Values that look like options stay positional.
        ["flag", "find", {"text": "--budget=1"}],
        ["stats", "stats", {}],
        ["missing", "query", {"symbol": "no_such_symbol"}],
        ["escape", "read", {"file": "../outside.txt"}],
        ["absolute", "code", {"file": "/etc/hosts", "to": 1}],
        ["unknown-arg", "read", {"file": "db/schema.sql", "lines": 3}],
        ["range", "find", {"text": "x", "limit": 0}],
        ["both", "context", {"at": "db/schema.sql:1", "changes": true}],
        ["context-at-run", "context", {"at": "db/schema.sql:1", "run_id": "run-1a2b3c"}],
        ["context-bad-run", "context", {"run_id": "../../etc"}],
        ["context-run-staged", "context", {"run_id": "run-1a2b3c", "staged": true}],
        ["base-alone", "context", {"base": "main"}],
        ["base-staged", "context", {"changes": true, "staged": true, "base": "main"}],
        ["base-target", "affected", {"target": "purchase_orders", "base": "main"}],
        // Only `--base` needs a Git repository, so this error shows it was passed.
        ["base", "affected", {"changes": true, "base": "main"}],
        ["review-nogit", "review", {"base": "main", "depth": 2}],
        ["run-id", "log", {"run_id": "../../etc"}],
        ["mutating", "run", {"command": ["true"]}]
    ]);
    let mut lines = vec![
        legacy_initialize(),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        request(2, "ping", json!({})),
        request("list", "tools/list", json!({})),
    ];
    for row in calls.as_array().unwrap() {
        lines.push(call(
            row[0].clone(),
            row[1].as_str().unwrap(),
            row[2].clone(),
        ));
    }
    let arguments = json!({"name": "query", "arguments": "x"});
    lines.extend([
        request("arguments", "tools/call", arguments),
        request(3, "resources/subscribe", json!({})),
        "{not json".into(),
        json!([{"jsonrpc": "2.0", "id": 9, "method": "ping"}]).to_string(),
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 2}})
            .to_string(),
    ]);
    let responses = exchange(fixture.path(), &lines);
    let requests = lines
        .iter()
        .filter(|line| {
            serde_json::from_str::<Value>(line)
                .map(|value| !value.is_object() || value.get("id").is_some())
                .unwrap_or(true)
        })
        .count();
    assert_eq!(responses.len(), requests, "{responses:#?}");

    let initialize = &by_id(&responses, 0)["result"];
    assert_eq!(initialize["protocolVersion"], "2025-06-18");
    assert_eq!(initialize["serverInfo"]["name"], "justless");
    assert!(initialize["capabilities"]["tools"].is_object());
    // Questions go to `lookup` first; `pack` gathers evidence for a task.
    let instructions = initialize["instructions"].as_str().unwrap();
    let lookup = instructions.find("`lookup`").unwrap();
    assert!(
        lookup < instructions.find("`pack`").unwrap(),
        "{instructions}"
    );
    let before = &instructions[..lookup];
    assert!(
        before.ends_with("For a how or where question, start with "),
        "{instructions}"
    );
    assert_eq!(by_id(&responses, 2)["result"], json!({}));

    let tools = by_id(&responses, "list")["result"]["tools"]
        .as_array()
        .unwrap();
    let names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        names,
        BTreeSet::from([
            "affected", "code", "context", "expand", "filters", "find", "history", "log", "lookup",
            "map", "pack", "path", "query", "read", "recall", "resume", "review", "search",
            "stats",
        ])
    );
    // The tool list rides along with every model request, so keep it compact.
    let size = serde_json::to_string(tools).unwrap().len();
    assert!(size < 8_000, "tool list is {size} bytes");
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool:#}");
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        let description = tool["description"].as_str().unwrap().len();
        assert!((40..=200).contains(&description), "{tool:#}");
    }
    let query = find_tool(tools, "query");
    assert_eq!(query["inputSchema"]["required"], json!(["symbol"]));
    assert!(query["inputSchema"]["properties"]["budget"].is_object());
    let expand = find_tool(tools, "expand");
    assert!(expand["inputSchema"]["properties"].get("budget").is_none());
    let lookup = find_tool(tools, "lookup");
    assert_eq!(lookup["inputSchema"]["required"], json!(["question"]));
    assert!(lookup["inputSchema"]["properties"]["logs"].is_object());

    for (id, shown) in [
        ("query", "db/schema.sql:1-3"),
        ("path", "HTTP route at frontend/orders.ts:4"),
        ("read", "fetchOrders"),
        ("read-dot", "fetchOrders"),
        ("expand", "export async function fetchOrders()"),
        ("code", "1 |"),
        ("context", "backend/orders.py"),
        ("context-dot", "backend/orders.py"),
        ("pack", "purchase_orders"),
        ("find", "db/schema.sql:1"),
        ("find-dot", "db/schema.sql:1"),
        ("lookup", "db/schema.sql"),
        ("lookup", "Next: justless "),
        (
            "map",
            "  backend/ → db/ · Python → SQL · possible SQL relation 1 · list_orders backend/orders.py:8 → purchase_orders db/schema.sql:1-3",
        ),
        (
            "affected",
            "  fetchOrders [function] frontend/orders.ts:3-7 · possible HTTP route at frontend/orders.ts:4 → list_orders",
        ),
        ("flag", "No matching indexed text"),
        ("stats", ""),
    ] {
        has(&succeeded(by_id(&responses, id)), shown);
    }
    starts(&succeeded(by_id(&responses, "read")), "revision ");
    assert!(!succeeded(by_id(&responses, "code")).contains("3 |"));
    let map = succeeded(by_id(&responses, "map"));
    assert!(map.len() <= 1200, "{map}");

    for (id, error) in [
        ("lookup-empty", "enter a question or keywords"),
        ("affected-both", "exactly one of `target`"),
        ("missing", "symbol not found"),
        ("escape", "workspace-relative"),
        ("absolute", "workspace-relative"),
        ("read-curdir", "workspace-relative"),
        ("unknown-arg", "unknown argument `lines`"),
        ("range", "from 1 to 1000"),
        ("both", "exactly one"),
        ("context-at-run", "exactly one"),
        ("context-bad-run", "run ID"),
        ("context-run-staged", "exactly one"),
        ("base-alone", "--base needs a Git repository"),
        ("base-target", "exactly one of `target`"),
        ("base-staged", "`staged` or `base`, not both"),
        ("base", "--base needs a Git repository"),
        ("review-nogit", "--base needs a Git repository"),
        ("run-id", "run ID"),
    ] {
        has(&failed(by_id(&responses, id)), error);
    }
    assert_eq!(by_id(&responses, "mutating")["error"]["code"], -32602);
    assert_eq!(by_id(&responses, "arguments")["error"]["code"], -32602);
    assert_eq!(by_id(&responses, 3)["error"]["code"], -32601);
    let nulls = responses
        .iter()
        .filter(|response| response["id"].is_null())
        .map(|response| response["error"]["code"].as_i64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(nulls, [-32700, -32600]);
}

#[test]
fn stateless_requests_declare_their_version() {
    let fixture = mixed_fixture();
    let meta = |extra: Value| {
        let mut params = json!({"_meta": modern_meta()});
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        params
    };
    let query = json!({"name": "query", "arguments": {"symbol": "purchase_orders"}});
    let missing = json!({"name": "code", "arguments": {"file": "db/missing.sql", "to": 2}});
    let old = json!({"io.modelcontextprotocol/protocolVersion": "1900-01-01",
        "io.modelcontextprotocol/clientCapabilities": {}});
    let bare = json!({"io.modelcontextprotocol/protocolVersion": "2026-07-28"});
    let lines = vec![
        request("early", "tools/list", json!({})),
        request("discover", "server/discover", meta(json!({}))),
        request("list", "tools/list", meta(json!({}))),
        request("call", "tools/call", meta(query)),
        request("bad-call", "tools/call", meta(missing)),
        request("old", "tools/list", json!({"_meta": old})),
        request("no-capabilities", "tools/list", json!({"_meta": bare})),
        request("unknown", "prompts/list", meta(json!({}))),
    ];
    let responses = exchange(fixture.path(), &lines);
    assert_eq!(responses.len(), lines.len());

    let early = &by_id(&responses, "early")["error"];
    assert_eq!(early["code"], -32602);
    has(early["message"].as_str().unwrap(), "2026-07-28");

    let discover = &by_id(&responses, "discover")["result"];
    assert_eq!(discover["resultType"], "complete");
    assert_eq!(discover["supportedVersions"][0], "2026-07-28");
    assert!(discover["capabilities"]["tools"].is_object());
    assert!(discover["ttlMs"].is_u64() && discover["cacheScope"] == "public");
    let server = &discover["_meta"]["io.modelcontextprotocol/serverInfo"];
    assert_eq!(server["name"], "justless");

    let list = &by_id(&responses, "list")["result"];
    assert_eq!(list["resultType"], "complete");
    assert_eq!(list["tools"].as_array().unwrap().len(), 19);
    assert!(list["ttlMs"].is_u64());

    let call = by_id(&responses, "call");
    assert_eq!(call["result"]["resultType"], "complete");
    has(&succeeded(call), "db/schema.sql");
    failed(by_id(&responses, "bad-call"));

    let old = &by_id(&responses, "old")["error"];
    assert_eq!(old["code"], -32022);
    assert_eq!(old["data"]["requested"], "1900-01-01");
    let supported = old["data"]["supported"].as_array().unwrap();
    assert!(supported.contains(&json!("2025-11-25")));
    let no_capabilities = &by_id(&responses, "no-capabilities")["error"];
    assert_eq!(no_capabilities["code"], -32602);
    assert_eq!(by_id(&responses, "unknown")["error"]["code"], -32601);
}

#[test]
fn initialize_offers_the_newest_legacy_version_for_unknown_requests() {
    let fixture = mixed_fixture();
    let responses = exchange(fixture.path(), &[initialize("2099-01-01")]);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-11-25");
}

fn install(root: &Path, clients: &[&str]) -> Output {
    let mut command = Command::new(BIN);
    command.arg("--root").arg(root).args(["mcp", "--install"]);
    command.args(clients).current_dir(root).output().unwrap()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn install_merges_client_config_and_is_idempotent() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    let codex = "# Project settings\nmodel = \"gpt-5\" # pinned\n\n[mcp_servers.other]\ncommand = \"other\"\nargs = [\"serve\"]\n";
    for (file, contents) in [
        (
            ".cursor/mcp.json",
            r#"{"mcpServers":{"other":{"command":"other-server","args":["--port","1"]}},"extra":{"keep":true}}"#,
        ),
        (
            ".gemini/settings.json",
            r#"{"theme":"Default","mcpServers":{"other":{"command":"x"}}}"#,
        ),
        (
            ".vscode/mcp.json",
            r#"{"inputs":[{"id":"token","type":"promptString"}],"servers":{}}"#,
        ),
        (".codex/config.toml", codex),
    ] {
        fs::create_dir(root.join(file).parent().unwrap()).unwrap();
        fs::write(root.join(file), contents).unwrap();
    }

    let all = ["claude", "cursor", "gemini", "vscode", "codex"];
    let first = install(root, &all);
    assert!(first.status.success(), "{}", text(&first.stderr));
    assert_eq!(text(&first.stdout).matches("added justless").count(), 5);

    let claude = read_json(&root.join(".mcp.json"));
    let server = json!({"command": "justless", "args": ["mcp"]});
    assert_eq!(claude, json!({"mcpServers": {"justless": server}}));
    let cursor = read_json(&root.join(".cursor/mcp.json"));
    assert_eq!(cursor["extra"], json!({"keep": true}));
    assert_eq!(
        cursor["mcpServers"]["other"]["args"],
        json!(["--port", "1"])
    );
    let justless = &cursor["mcpServers"]["justless"];
    assert_eq!(justless["type"], "stdio");
    assert_eq!(
        justless["args"],
        json!(["mcp", "--root", "${workspaceFolder}"])
    );
    let gemini = read_json(&root.join(".gemini/settings.json"));
    assert_eq!(gemini["theme"], "Default");
    assert_eq!(gemini["mcpServers"]["other"]["command"], "x");
    assert_eq!(gemini["mcpServers"]["justless"]["command"], "justless");
    let vscode = read_json(&root.join(".vscode/mcp.json"));
    assert_eq!(vscode["inputs"][0]["id"], "token");
    assert_eq!(vscode["servers"]["justless"]["type"], "stdio");
    assert!(vscode.get("mcpServers").is_none());
    let toml = fs::read_to_string(root.join(".codex/config.toml")).unwrap();
    starts(&toml, codex);
    has(
        &toml,
        "[mcp_servers.justless]\ncommand = \"justless\"\nargs = [\"mcp\"]\n",
    );

    let files = [
        ".mcp.json",
        ".cursor/mcp.json",
        ".gemini/settings.json",
        ".vscode/mcp.json",
        ".codex/config.toml",
    ];
    let snapshot = files.map(|file| fs::read(root.join(file)).unwrap());
    let second = install(root, &all);
    assert!(second.status.success(), "{}", text(&second.stderr));
    let already = text(&second.stdout)
        .matches("already lists justless")
        .count();
    assert_eq!(already, 5);
    assert_eq!(
        snapshot,
        files.map(|file| fs::read(root.join(file)).unwrap())
    );
}

#[test]
fn install_keeps_existing_entries_and_rejects_unreadable_config() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    let custom = r#"{"mcpServers":{"justless":{"command":"/opt/justless","args":["mcp","--root","/srv/app"]}}}"#;
    fs::write(root.join(".mcp.json"), custom).unwrap();
    let kept = install(root, &["claude"]);
    assert!(kept.status.success(), "{}", text(&kept.stderr));
    assert_eq!(fs::read_to_string(root.join(".mcp.json")).unwrap(), custom);

    // A commented settings file fails before any other client is written.
    fs::create_dir(root.join(".vscode")).unwrap();
    let commented = "{\n  // team servers\n  \"servers\": {}\n}\n";
    let vscode = root.join(".vscode/mcp.json");
    fs::write(&vscode, commented).unwrap();
    let rejected = install(root, &["cursor", "vscode"]);
    assert!(!rejected.status.success());
    has(&text(&rejected.stderr), ".vscode/mcp.json");
    assert_eq!(fs::read_to_string(&vscode).unwrap(), commented);
    assert!(!root.join(".cursor").exists());

    fs::write(&vscode, r#"{"servers":[]}"#).unwrap();
    let wrong = install(root, &["vscode"]);
    assert!(!wrong.status.success());
    has(
        &text(&wrong.stderr),
        "servers in .vscode/mcp.json must contain an object",
    );
}

#[test]
fn claude_project_dir_sets_the_root_without_an_explicit_one() {
    let repo = mixed_fixture();
    let elsewhere = TempDir::new().unwrap();
    let query = call(2, "query", json!({"symbol": "purchase_orders"}));
    let env = [("CLAUDE_PROJECT_DIR", repo.path())];
    let (_, responses) = serve_from(elsewhere.path(), &env, &[legacy_initialize(), query]);
    has(
        &succeeded(by_id(&responses, 2)),
        "db/schema.sql::purchase_orders [table]",
    );
    assert!(!elsewhere.path().join(".justless").exists());

    // A subdirectory finds the project that encloses it.
    let repo = TempDir::new().unwrap();
    let root = repo.path().canonicalize().unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn hello() {}\n").unwrap();
    let src = root.join("src");
    let run = Command::new(BIN)
        .args(["run", "--", "echo", "captured-by-hook"])
        .current_dir(&src)
        .env_remove("CLAUDE_PROJECT_DIR")
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", text(&run.stderr));
    let lines = [
        legacy_initialize(),
        call(1, "history", json!({})),
        call(2, "read", json!({"file": "src/lib.rs"})),
    ];
    let (stderr, responses) = serve_from(&src, &[("CLAUDE_PROJECT_DIR", &src)], &lines);
    has(&stderr, &format!("serving {} over stdio", root.display()));
    has(&succeeded(by_id(&responses, 1)), "run-");
    has(&succeeded(by_id(&responses, 2)), "pub fn hello");
    assert!(!src.join(".justless").exists());
}

#[test]
fn install_writes_to_the_current_project_and_names_the_file() {
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    let (a, b) = (
        a.path().canonicalize().unwrap(),
        b.path().canonicalize().unwrap(),
    );
    for root in [&a, &b] {
        fs::create_dir(root.join(".git")).unwrap();
    }
    let output = Command::new(BIN)
        .args(["mcp", "--install", "cursor"])
        .current_dir(&b)
        .env("CLAUDE_PROJECT_DIR", &a)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let file = b.join(".cursor/mcp.json");
    assert!(file.is_file());
    assert!(!a.join(".cursor").exists() && !a.join(".justless").exists());
    assert_eq!(
        text(&output.stdout),
        format!("Cursor: added justless to {}\n", file.display())
    );
}

#[cfg(unix)]
#[test]
fn install_names_an_unreadable_config_file() {
    use std::os::unix::fs::PermissionsExt;
    let project = TempDir::new().unwrap();
    let root = &project.path().canonicalize().unwrap();
    fs::create_dir(root.join(".codex")).unwrap();
    let config = root.join(".codex/config.toml");
    fs::write(&config, "").unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&config).is_ok() {
        // Running as root: permissions do not apply.
        return;
    }
    let output = install(root, &["claude", "codex"]);
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!output.status.success());
    has(&text(&output.stderr), &format!("read {}", config.display()));
    assert!(!root.join(".mcp.json").exists());
}

#[test]
fn batches_are_answered_only_after_negotiating_2025_03_26() {
    let fixture = mixed_fixture();
    let root = fixture.path();
    let batch = json!([
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "ping"},
        {"jsonrpc": "2.0", "id": 3, "method": "tools/list"},
        1,
    ])
    .to_string();
    let notifications =
        json!([{"jsonrpc": "2.0", "method": "notifications/initialized"}]).to_string();
    let lines = [
        initialize("2025-03-26"),
        batch.clone(),
        notifications,
        "[]".into(),
    ];
    let lines = exchange(root, &lines);
    assert_eq!(lines.len(), 3, "{lines:#?}");
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-03-26");
    let replies = lines[1].as_array().unwrap();
    assert_eq!(replies.len(), 3, "{replies:#?}");
    assert_eq!(replies[0], json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
    assert_eq!(replies[1]["id"], 3);
    assert!(replies[1]["result"]["tools"].as_array().unwrap().len() > 10);
    assert_eq!(replies[2]["error"]["code"], -32600);
    assert_eq!(lines[2]["error"]["code"], -32600);
    assert_eq!(lines[2]["id"], Value::Null);

    // Later revisions removed batching, so an array is still one invalid message.
    let lines = exchange(root, &[legacy_initialize(), batch]);
    assert_eq!(lines[1]["error"]["code"], -32600, "{lines:#?}");
    assert_eq!(lines[1]["id"], Value::Null);
}

/// Captures a shell script with `justless run` and returns its run ID.
fn captured(root: &Path, script: &str) -> String {
    let mut command = Command::new(BIN);
    command
        .args(["--root"])
        .arg(root)
        .args(["run", "--", "sh", "-c", script]);
    crate::common::run_id(&command.current_dir(root).output().unwrap())
}

/// 20,000 ten-byte rows: far more than one 32 KiB page.
const ROWS: &str = "awk 'BEGIN{for(i=1;i<=20000;i++) printf \"row %05d\\n\", i}'";

/// The texts of a successful log call's content.
fn page(responses: &[Value], id: i64) -> Vec<String> {
    let response = by_id(responses, id);
    assert_eq!(response["result"]["isError"], false, "{response:#}");
    let content = response["result"]["content"].as_array().unwrap();
    let texts = content.iter().map(|item| item["text"].as_str().unwrap());
    texts.map(str::to_owned).collect()
}

#[test]
fn log_replays_are_paged_on_line_boundaries() {
    let fixture = mixed_fixture();
    let root = fixture.path();
    let rows = captured(root, &format!("{ROWS}; echo warning >&2"));
    let long = captured(
        root,
        "awk 'BEGIN{s=\"\"; for(i=0;i<40000;i++) s=s \"x\"; print s; print \"after\"}'",
    );
    let lines = exchange(
        root,
        &[
            legacy_initialize(),
            call(1, "log", json!({"run_id": rows})),
            call(
                2,
                "log",
                json!({"run_id": rows, "stream": "stdout", "from": 3277}),
            ),
            call(
                3,
                "log",
                json!({"run_id": rows, "from": 1, "to": 100_000_000}),
            ),
            call(4, "log", json!({"run_id": rows, "stream": "stderr"})),
            call(5, "log", json!({"run_id": long})),
            call(6, "log", json!({"run_id": rows, "from": 19_999})),
        ],
    );
    // 3,276 ten-byte rows fit in 32 KiB.
    let first = page(&lines, 1);
    assert_eq!(first.len(), 2);
    starts(&first[0], "row 00001\n");
    assert!(
        first[0].ends_with(
            "row 03276\n[justless: stdout page ends at line 3276 after 32768 bytes. Call log with stream=\"stdout\", from=3277 for more.]"
        ),
        "{}",
        &first[0][first[0].len() - 200..]
    );
    assert_eq!(
        first[1],
        "[justless: stderr not shown, the page is full. Call log with stream=\"stderr\", from=1.]"
    );
    let second = page(&lines, 2);
    starts(&second[0], "row 03277\n");
    has(&second[0], "from=6553 for more");
    has(&page(&lines, 3)[0], "from=3277, to=100000000 for more");
    assert_eq!(page(&lines, 4), ["warning\n"]);
    let cut = page(&lines, 5);
    assert_eq!(cut.len(), 1);
    starts(&cut[0], &"x".repeat(32_768));
    // The shell the agent runs it in may start anywhere, so the command names the root.
    let server_root = root.canonicalize().unwrap();
    assert!(
        cut[0].contains(&format!(
            "line 1 is longer than 32768 bytes and was cut. Run `justless --root {} log {long} --stream stdout --from 1 --to 1` in a shell",
            server_root.display()
        )) && cut[0].contains("from=2 to continue"),
        "{}",
        &cut[0][32_768..]
    );
    // A replay that fits is returned exactly. stderr has no line 19,999.
    assert_eq!(page(&lines, 6), ["row 19999\nrow 20000\n"]);
}

#[test]
fn a_log_page_counts_the_bytes_it_returned_not_the_whole_replay() {
    let fixture = mixed_fixture();
    let root = fixture.path();
    let rows = captured(root, ROWS);
    let lines = exchange(
        root,
        &[
            legacy_initialize(),
            call(1, "log", json!({"run_id": rows})),
            call(2, "log", json!({"run_id": rows, "from": 3277, "to": 3286})),
        ],
    );
    let returned = |id| {
        page(&lines, id)
            .iter()
            .map(|text| text.len() as u64)
            .sum::<u64>()
    };
    let (page, range) = (returned(1), returned(2));
    assert!((32_768..33_000).contains(&page), "{page}");
    assert_eq!(range, 100);
    let output = Command::new(BIN)
        .args(["--root"])
        .arg(root)
        .args(["stats", "--json"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert_eq!(text(&output.stderr), "");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["raw_bytes"], 200_000);
    assert_eq!(report["replayed_bytes"], page + range);
    assert_eq!(report["estimated_replay_bytes"], 0);
    assert_eq!(report["unmeasured_retrievals"], 0);
    assert_eq!(report["commands"][0]["reopened_runs"], 1);
    assert_eq!(report["commands"][0]["targeted_lookups"], 1);
    let preview = report["preview_bytes"].as_i64().unwrap();
    let saved = 200_000 - preview - (page + range) as i64;
    assert_eq!(report["net_saved_bytes"], saved);
}

#[test]
fn find_tool_narrows_by_path_and_glob_and_pages_with_a_cursor() {
    let fixture = mixed_fixture();
    let root = fixture.path();
    for i in 0..4 {
        fs::write(
            root.join(format!("db/extra_{i}.sql")),
            "-- purchase_orders\n",
        )
        .unwrap();
    }
    let session = |calls: Value| {
        let mut lines = vec![
            legacy_initialize(),
            request("list", "tools/list", json!({})),
        ];
        for row in calls.as_array().unwrap() {
            lines.push(call(row[0].clone(), "find", row[1].clone()));
        }
        exchange(root, &lines)
    };
    // [id, find arguments]
    let responses = session(json!([
        ["scoped", {"text": "purchase_orders", "path": ["db", "backend"], "glob": ["!extra_*"]}],
        ["one", {"text": "purchase_orders", "path": "db", "limit": 2}],
        ["missing", {"text": "purchase_orders", "path": ["nowhere"]}],
        ["outside", {"text": "purchase_orders", "path": ["../elsewhere"]}],
        ["not-list", {"text": "purchase_orders", "glob": 3}]
    ]));
    let tools = by_id(&responses, "list")["result"]["tools"]
        .as_array()
        .unwrap();
    let find = find_tool(tools, "find");
    let properties = &find["inputSchema"]["properties"];
    assert_eq!(properties["path"]["type"], "array", "{find:#}");
    assert_eq!(properties["glob"]["items"]["type"], "string", "{find:#}");
    assert_eq!(properties["after"]["type"], "string", "{find:#}");
    assert_eq!(find["inputSchema"]["required"], json!(["text"]));

    let scoped = succeeded(by_id(&responses, "scoped"));
    starts(&scoped, "[scope: db/, backend/ · glob !extra_* · 3 of ");
    has(&scoped, "backend/orders.py:8: ");
    has(&scoped, "db/schema.sql:1: ");
    assert!(!scoped.contains("db/extra_"), "{scoped}");
    let one = succeeded(by_id(&responses, "one"));
    has(
        &one,
        "[--limit 2 reached after 2 of 5 matches in 5 files]\n",
    );
    let cursor = one
        .split_whitespace()
        .find_map(|word| word.strip_prefix("--after="))
        .unwrap()
        .to_owned();
    has(
        &failed(by_id(&responses, "missing")),
        "--path nowhere: no such file",
    );
    has(
        &failed(by_id(&responses, "outside")),
        "`path` must be a workspace-relative",
    );
    has(&failed(by_id(&responses, "not-list")), "`glob` must be");

    let next = json!({"text": "purchase_orders", "path": ["db"], "limit": 2, "after": cursor});
    let responses = session(json!([["next", next]]));
    let next = succeeded(by_id(&responses, "next"));
    starts(&next, "[scope: db/ · 5 of ");
    assert_eq!(next.matches(".sql:1: ").count(), 2, "{next}");
    has(
        &next,
        "[--limit 2 reached after 4 of 5 matches in 5 files]\n",
    );
}

#[test]
fn mcp_install_agy_updates_global_mcp_config_and_doctor_checks_it() {
    let repo = mixed_fixture();
    let root = repo.path();
    let agy_dir = TempDir::new().unwrap();
    let config = agy_dir.path().join("mcp_config.json");
    fs::write(
        &config,
        r#"{"mcpServers":{"other":{"command":"other-mcp"}}}"#,
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(BIN)
            .args(args)
            .current_dir(root)
            .env("JUSTLESS_TEST_AGY_CONFIG_DIR", agy_dir.path())
            .output()
            .unwrap()
    };
    let out = run(&["mcp", "--install", "agy"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    has(&text(&out.stdout), "Antigravity CLI: added justless to ");
    assert!(!root.join(".justless").exists());

    let installed: Value = serde_json::from_str(&fs::read_to_string(&config).unwrap()).unwrap();
    assert_eq!(installed["mcpServers"]["other"]["command"], "other-mcp");
    assert_eq!(
        installed["mcpServers"]["justless"],
        json!({"command": "justless", "args": ["mcp"]})
    );

    let again = run(&["mcp", "--install", "agy"]);
    assert!(again.status.success(), "{}", text(&again.stderr));
    has(&text(&again.stdout), "already lists justless");

    let doctor = run(&["doctor"]);
    has(&text(&doctor.stdout), "Antigravity CLI:");
    has(&text(&doctor.stdout), "mcp_config.json");
}

#[test]
fn context_tool_accepts_run_id_for_captured_diagnostics() {
    let fixture = mixed_fixture();
    let root = fixture.path();
    let captured = Command::new(BIN)
        .args([
            "--root",
            root.to_str().unwrap(),
            "run",
            "--",
            "sh",
            "-c",
            "echo 'backend/orders.py:8: failed query' >&2; exit 1",
        ])
        .current_dir(root)
        .output()
        .unwrap();
    assert_eq!(captured.status.code(), Some(1));
    let id = crate::common::run_id(&captured);

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            call("ctx", "context", json!({"run_id": id})),
        ],
    );
    let shown = succeeded(by_id(&responses, "ctx"));
    starts(&shown, &format!("Run {id}"));
    has(&shown, "backend/orders.py:8");
    has(&shown, "list_orders");

    let stats = Command::new(BIN)
        .args(["--root", root.to_str().unwrap(), "stats", "--json"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(stats.status.success(), "{}", text(&stats.stderr));
    let report: Value = serde_json::from_slice(&stats.stdout).unwrap();
    assert_eq!(report["commands"][0]["targeted_lookups"], 1, "{report}");
}

/// Archives a text result with `justless mask` and returns its 64-char recall ID.
fn archive_observation(root: &Path, content: &str) -> String {
    use std::io::Write;
    let payload = json!({
        "messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "call_1", "name": "Bash", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": content}]}
        ]
    });
    let mut child = Command::new(BIN)
        .args(["--root"])
        .arg(root)
        .args(["mask", "--keep", "0", "--min-bytes", "1"])
        .current_dir(root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let masked: Value = serde_json::from_slice(&out.stdout).unwrap();
    let stub = masked["messages"][1]["content"][0]["content"]
        .as_str()
        .unwrap();
    stub.strip_prefix("[justless recall ")
        .and_then(|s| s.strip_suffix(']'))
        .unwrap()
        .to_owned()
}

#[test]
fn recall_tool_supports_ranges_grep_list_and_pages_large_observations() {
    let fixture = mixed_fixture();
    let root = fixture.path();
    let mut big = String::new();
    for i in 1..=6000 {
        big.push_str(&format!("row {i:05}\n"));
    }
    let big_id = archive_observation(root, &big);
    let long_line = format!("{}Z\nsecond line\n", "x".repeat(40_000));
    let long_id = archive_observation(root, &long_line);

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            call("p1", "recall", json!({"id": big_id})),
            call("p2", "recall", json!({"id": big_id, "from": 3277})),
            call(
                "range",
                "recall",
                json!({"id": big_id, "from": 10, "to": 12}),
            ),
            call(
                "grep",
                "recall",
                json!({"id": big_id, "grep": "row 0500", "limit": 3}),
            ),
            call("long", "recall", json!({"id": long_id})),
            call("long-2", "recall", json!({"id": long_id, "from": 2})),
            call("list", "recall", json!({"list": true, "limit": 5})),
            call("empty", "recall", json!({})),
            call("both", "recall", json!({"id": big_id, "list": true})),
            call("list-from", "recall", json!({"list": true, "from": 1})),
            call(
                "bad-range",
                "recall",
                json!({"id": big_id, "from": 20, "to": 10}),
            ),
        ],
    );

    let p1 = succeeded(by_id(&responses, "p1"));
    starts(&p1, "row 00001\n");
    has(
        &p1,
        &format!(
            "row 03276\n[justless: recall page ends at line 3276 after 32768 bytes. Call recall with id=\"{big_id}\", from=3277 for more, or grep=\"TEXT\" to filter.]"
        ),
    );
    let p2 = succeeded(by_id(&responses, "p2"));
    starts(&p2, "row 03277\n");
    assert!(p2.ends_with("row 06000\n"), "{}", &p2[p2.len() - 80..]);

    assert_eq!(
        succeeded(by_id(&responses, "range")),
        "row 00010\nrow 00011\nrow 00012\n"
    );
    let grep = succeeded(by_id(&responses, "grep"));
    has(&grep, "5000: row 05000\n");
    has(&grep, "5001: row 05001\n");
    has(&grep, "5002: row 05002\n");
    has(&grep, "[3 of 10 matching lines shown");

    let long = succeeded(by_id(&responses, "long"));
    starts(&long, &"x".repeat(32_768));
    has(
        &long,
        "recall line 1 is longer than 32768 bytes and was cut",
    );
    has(&long, "from=2 to continue");
    assert_eq!(succeeded(by_id(&responses, "long-2")), "second line\n");

    has(
        &succeeded(by_id(&responses, "list")),
        "No archived tool results yet",
    );
    for (id, msg) in [
        ("empty", "exactly one of `id` or `list: true`"),
        ("both", "exactly one of `id` or `list: true`"),
        ("list-from", "not `list: true`"),
        ("bad-range", "`from` must not be after `to`"),
    ] {
        has(&failed(by_id(&responses, id)), msg);
    }
}

#[test]
fn read_multi_file_and_lookup_logs_work_over_mcp() {
    let fixture = mixed_fixture();
    let root = fixture.path();
    let token = format!("{}{}Ab3Cd4Ef5Gh6Ij7Kl8Mn9Op0Qr1St2Uv3Wx4", "gh", "p_");
    let _ = captured(root, &format!("echo 'unique_mcp_log_needle token={token}'"));

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            call(
                "multi",
                "read",
                json!({"files": ["frontend/orders.ts", "db/schema.sql"]}),
            ),
            call(
                "multi-outline",
                "read",
                json!({"files": ["frontend/orders.ts", "backend/orders.py"], "outline": true}),
            ),
            call("read-none", "read", json!({})),
            call(
                "read-both",
                "read",
                json!({"file": "db/schema.sql", "files": ["db/schema.sql"]}),
            ),
            call("read-empty", "read", json!({"files": []})),
            call("read-escape", "read", json!({"files": ["../outside.txt"]})),
            call(
                "lookup-logs",
                "lookup",
                json!({"question": "unique_mcp_log_needle", "logs": true}),
            ),
        ],
    );

    let multi = succeeded(by_id(&responses, "multi"));
    has(&multi, "=== frontend/orders.ts ===");
    has(&multi, "=== db/schema.sql ===");
    has(&multi, "purchase_orders");

    let multi_outline = succeeded(by_id(&responses, "multi-outline"));
    has(&multi_outline, "=== frontend/orders.ts ===");
    has(&multi_outline, "=== backend/orders.py ===");
    has(&multi_outline, "fetchOrders");
    has(&multi_outline, "list_orders");

    for (id, msg) in [
        ("read-none", "missing required argument `file` or `files`"),
        ("read-both", "not both"),
        ("read-empty", "must not be empty"),
        ("read-escape", "workspace-relative"),
    ] {
        has(&failed(by_id(&responses, id)), msg);
    }

    let logs = succeeded(by_id(&responses, "lookup-logs"));
    has(&logs, "unique_mcp_log_needle");
    assert!(
        !logs.contains(&token),
        "secret leaked in lookup logs: {logs}"
    );
}

#[test]
fn mcp_session_dedups_repeated_context_and_pack_calls_until_fresh() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn compute_invoice(subtotal_cents: i64, tax_rate_bps: i64, discount_cents: i64) -> i64 {\n\
         \x20   let step1 = subtotal_cents + 10;\n\
         \x20   let step2 = step1 * 2;\n\
         \x20   let step3 = step2 + tax_rate_bps;\n\
         \x20   let step4 = step3 - discount_cents;\n\
         \x20   let step5 = step4 + 1;\n\
         \x20   let step6 = step5 * 3;\n\
         \x20   let step7 = step6 - 7;\n\
         \x20   let step8 = step7 + 2;\n\
         \x20   let step9 = step8 + 4;\n\
         \x20   let step10 = step9 - 1;\n\
         \x20   step10\n\
         }\n",
    )
    .unwrap();

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            call("sym-1", "context", json!({"symbol": "compute_invoice"})),
            call("sym-2", "context", json!({"symbol": "compute_invoice"})),
            call(
                "sym-fresh",
                "context",
                json!({"symbol": "compute_invoice", "fresh": true}),
            ),
            call("pack-1", "pack", json!({"question": "compute_invoice"})),
            call("pack-2", "pack", json!({"question": "compute_invoice"})),
            call(
                "pack-fresh",
                "pack",
                json!({"question": "compute_invoice", "fresh": true}),
            ),
        ],
    );

    let sym1 = succeeded(by_id(&responses, "sym-1"));
    has(&sym1, "let step1 = subtotal_cents + 10;");
    has(&sym1, "let step10 = step9 - 1;");

    let sym2 = succeeded(by_id(&responses, "sym-2"));
    has(&sym2, "unchanged since you read it");
    assert!(!sym2.contains("let step5 = step4 + 1;"), "{sym2}");

    let sym_fresh = succeeded(by_id(&responses, "sym-fresh"));
    has(&sym_fresh, "let step5 = step4 + 1;");
    assert!(
        !sym_fresh.contains("unchanged since you read it"),
        "{sym_fresh}"
    );

    let pack1 = succeeded(by_id(&responses, "pack-1"));
    has(&pack1, "pub fn compute_invoice");
    let pack2 = succeeded(by_id(&responses, "pack-2"));
    has(&pack2, "unchanged since you read");
    let pack_fresh = succeeded(by_id(&responses, "pack-fresh"));
    has(&pack_fresh, "pub fn compute_invoice");
    assert!(
        !pack_fresh.contains("unchanged since you read"),
        "{pack_fresh}"
    );

    // A separate MCP server process starts a fresh session and prints the whole body.
    let separate = exchange(
        root,
        &[
            legacy_initialize(),
            call("sym-new", "context", json!({"symbol": "compute_invoice"})),
        ],
    );
    let sym_new = succeeded(by_id(&separate, "sym-new"));
    has(&sym_new, "let step5 = step4 + 1;");
    assert!(
        !sym_new.contains("unchanged since you read it"),
        "{sym_new}"
    );
}

#[test]
fn map_cycles_over_mcp_and_cycles_with_explain_is_invalid() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    for (file, content) in [
        (
            "app/a.py",
            "from app.b import fb\n\ndef fa():\n    return fb()\n",
        ),
        (
            "app/b.py",
            "from app.a import fa\n\ndef fb():\n    return 1\n",
        ),
    ] {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let lines = [
        legacy_initialize(),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        request("list", "tools/list", json!({})),
        call("cycles", "map", json!({"cycles": true, "budget": 600})),
        call("both", "map", json!({"cycles": true, "explain": "fa"})),
        call(
            "explain",
            "map",
            json!({"cycles": false, "explain": "fa", "budget": 600}),
        ),
    ];
    let responses = exchange(root, &lines);

    let tools = by_id(&responses, "list")["result"]["tools"]
        .as_array()
        .unwrap();
    let bytes = serde_json::to_string(tools).unwrap().len();
    assert!(bytes < 6_200, "tools/list is {bytes} bytes");
    let map = &find_tool(tools, "map")["inputSchema"]["properties"];
    let names: Vec<&String> = map.as_object().unwrap().keys().collect();
    assert_eq!(names, ["explain", "cycles", "unused", "budget", "json"]);
    assert_eq!(map["cycles"]["type"], "boolean");
    assert_eq!(map["unused"]["type"], "boolean");
    assert_eq!(map["json"]["type"], "boolean");

    let cycles = succeeded(by_id(&responses, "cycles"));
    starts(&cycles, "Import cycles: 1 cycle across 1 SCC (2 files)\n");
    has(&cycles, "  app/a.py:1 → app/b.py:1 → app/a.py\n");

    let both = by_id(&responses, "both");
    assert_eq!(both["error"]["code"], -32602, "{both}");
    has(
        both["error"]["message"].as_str().unwrap(),
        "`cycles` cannot be combined with `explain`",
    );
    starts(&succeeded(by_id(&responses, "explain")), "Explain · ");
}

#[test]
fn map_unused_over_mcp_and_exclusions_are_invalid() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    let path = root.join("app/util.py");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        "def _dead_private():\n    return 1\n\ndef dead_public():\n    return 2\n",
    )
    .unwrap();
    let lines = [
        legacy_initialize(),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        call("unused", "map", json!({"unused": true, "budget": 900})),
        call(
            "with_explain",
            "map",
            json!({"unused": true, "explain": "_dead_private"}),
        ),
        call(
            "with_cycles",
            "map",
            json!({"unused": true, "cycles": true}),
        ),
    ];
    let responses = exchange(root, &lines);

    let unused = succeeded(by_id(&responses, "unused"));
    starts(
        &unused,
        "Unused symbols: 2 unreferenced (1 private/internal, 1 exported) across 1 file\n",
    );
    has(&unused, "Private / internal · 1\n");
    has(&unused, "    _dead_private [function] :L1-2\n");
    has(&unused, "Exported · 1 (may be external API)\n");
    has(&unused, "    dead_public [function] :L4-5\n");

    let with_explain = by_id(&responses, "with_explain");
    assert_eq!(with_explain["error"]["code"], -32602, "{with_explain}");
    has(
        with_explain["error"]["message"].as_str().unwrap(),
        "`unused` cannot be combined with `explain`",
    );
    let with_cycles = by_id(&responses, "with_cycles");
    assert_eq!(with_cycles["error"]["code"], -32602, "{with_cycles}");
    has(
        with_cycles["error"]["message"].as_str().unwrap(),
        "`unused` cannot be combined with `cycles`",
    );
}

#[test]
fn context_and_affected_accept_bare_base_and_staged_in_git_repo_over_mcp() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    };
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn price(x: i32) -> i32 {\n    x * 2\n}\n\npub fn total(x: i32) -> i32 {\n    price(x) + 1\n}\n",
    )
    .unwrap();
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "initial"]);

    // Commit a change to `price` so `HEAD~1` diff finds `price` and its dependent `total`.
    fs::write(
        root.join("src/lib.rs"),
        "pub fn price(x: i32) -> i32 {\n    x * 3\n}\n\npub fn total(x: i32) -> i32 {\n    price(x) + 1\n}\n",
    )
    .unwrap();
    git(&["add", "src/lib.rs"]);
    git(&["commit", "-q", "-m", "triple price"]);

    // Stage a separate edit to `total` so `--staged` sees `total`.
    fs::write(
        root.join("src/lib.rs"),
        "pub fn price(x: i32) -> i32 {\n    x * 3\n}\n\npub fn total(x: i32) -> i32 {\n    price(x) + 2\n}\n",
    )
    .unwrap();
    git(&["add", "src/lib.rs"]);

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            call("ctx-base", "context", json!({"base": "HEAD~1"})),
            call("ctx-staged", "context", json!({"staged": true})),
            call("aff-base", "affected", json!({"base": "HEAD~1"})),
            call("aff-staged", "affected", json!({"staged": true})),
            call(
                "aff-conflict",
                "affected",
                json!({"base": "HEAD~1", "staged": true}),
            ),
            call(
                "ctx-conflict",
                "context",
                json!({"at": "src/lib.rs:1", "base": "HEAD~1"}),
            ),
        ],
    );

    has(&succeeded(by_id(&responses, "ctx-base")), "price");
    has(&succeeded(by_id(&responses, "ctx-staged")), "total");
    let aff_base = succeeded(by_id(&responses, "aff-base"));
    has(&aff_base, "price");
    has(&aff_base, "total");
    has(&succeeded(by_id(&responses, "aff-staged")), "total");
    has(
        &failed(by_id(&responses, "aff-conflict")),
        "`staged` or `base`, not both",
    );
    has(&failed(by_id(&responses, "ctx-conflict")), "exactly one");
}

#[test]
fn json_mode_parity_across_readonly_mcp_tools() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    };
    fs::create_dir_all(root.join("app")).unwrap();
    fs::write(
        root.join("app/a.py"),
        "from app.b import compute_tax\n\ndef checkout(amount):\n    return compute_tax(amount)\n\ndef _orphan():\n    return 0\n",
    )
    .unwrap();
    fs::write(
        root.join("app/b.py"),
        "from app.a import checkout\n\ndef compute_tax(amount):\n    return amount * 2\n",
    )
    .unwrap();
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "initial"]);

    // Modify `compute_tax` and stage it so `review --staged --json` and `affected --staged --json`
    // both observe real changed symbols.
    fs::write(
        root.join("app/b.py"),
        "from app.a import checkout\n\ndef compute_tax(amount):\n    return amount * 3\n",
    )
    .unwrap();
    git(&["add", "app/b.py"]);

    let _ = captured(root, "echo 'mcp-json-stats-check'");

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            call("map-json", "map", json!({"budget": 1200, "json": true})),
            call(
                "map-explain-json",
                "map",
                json!({"explain": "compute_tax", "budget": 1200, "json": true}),
            ),
            call(
                "map-cycles-json",
                "map",
                json!({"cycles": true, "budget": 1200, "json": true}),
            ),
            call(
                "map-unused-json",
                "map",
                json!({"unused": true, "budget": 1200, "json": true}),
            ),
            call(
                "review-json",
                "review",
                json!({"staged": true, "depth": 2, "budget": 2048, "json": true}),
            ),
            call(
                "lookup-json",
                "lookup",
                json!({"question": "compute_tax checkout", "graph": true, "budget": 1200, "json": true}),
            ),
            call(
                "affected-json",
                "affected",
                json!({"staged": true, "depth": 2, "budget": 1200, "json": true}),
            ),
            call(
                "find-json",
                "find",
                json!({"text": "compute_tax", "path": ["app"], "json": true}),
            ),
            call(
                "read-json",
                "read",
                json!({"file": "app/a.py", "json": true}),
            ),
            call(
                "read-multi-json",
                "read",
                json!({"files": ["app/a.py", "app/b.py"], "json": true}),
            ),
            call(
                "expand-json",
                "expand",
                json!({"file": "app/b.py", "selector": "compute_tax", "json": true}),
            ),
            call(
                "expand-batch-json",
                "expand",
                json!({"targets": ["app/a.py:checkout", "app/b.py:compute_tax"], "json": true}),
            ),
            call("stats-json", "stats", json!({"days": 7, "json": true})),
            call(
                "path-ok",
                "path",
                json!({"from": "checkout", "to": "compute_tax", "budget": 800}),
            ),
            // `path` has no `--json` CLI flag; MCP must reject unknown `json`.
            call(
                "path-bad-json",
                "path",
                json!({"from": "checkout", "to": "compute_tax", "json": true}),
            ),
        ],
    );

    let parse_json = |id: &str| -> Value {
        let raw = succeeded(by_id(&responses, id));
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{id}: invalid JSON ({e}): {raw}"))
    };

    let map_val = parse_json("map-json");
    assert_eq!(map_val["files"], 2, "{map_val}");
    let explain_val = parse_json("map-explain-json");
    assert!(explain_val.is_object(), "{explain_val}");
    let cycles_val = parse_json("map-cycles-json");
    assert!(
        cycles_val["sccs"].is_number() || cycles_val["cycles"].is_array(),
        "{cycles_val}"
    );
    let unused_val = parse_json("map-unused-json");
    assert!(unused_val.is_object(), "{unused_val}");

    let review_val = parse_json("review-json");
    assert!(review_val.is_object(), "{review_val}");
    let review_str = review_val.to_string();
    assert!(review_str.contains("compute_tax"), "{review_val}");

    let lookup_val = parse_json("lookup-json");
    assert!(lookup_val["results"].is_array(), "{lookup_val}");
    assert!(lookup_val.get("graph_paths").is_some(), "{lookup_val}");

    let affected_val = parse_json("affected-json");
    assert!(
        affected_val.to_string().contains("checkout"),
        "{affected_val}"
    );

    let find_val = parse_json("find-json");
    assert!(find_val["total"].as_u64().unwrap() >= 2, "{find_val}");
    assert!(find_val["matches"].is_array(), "{find_val}");

    let read_val = parse_json("read-json");
    assert!(read_val["revision"].is_string(), "{read_val}");
    assert!(read_val["entries"].is_array(), "{read_val}");

    let read_multi_val = parse_json("read-multi-json");
    assert_eq!(
        read_multi_val["files"].as_array().unwrap().len(),
        2,
        "{read_multi_val}"
    );

    let expand_val = parse_json("expand-json");
    assert_eq!(expand_val["file"], "app/b.py", "{expand_val}");
    assert!(
        expand_val["content"]
            .as_str()
            .unwrap()
            .contains("return amount * 3"),
        "{expand_val}"
    );

    let expand_batch_val = parse_json("expand-batch-json");
    assert_eq!(
        expand_batch_val["files"].as_array().unwrap().len(),
        2,
        "{expand_batch_val}"
    );

    let stats_val = parse_json("stats-json");
    assert!(stats_val["raw_bytes"].is_u64(), "{stats_val}");
    assert!(stats_val["commands"].is_array(), "{stats_val}");

    has(&succeeded(by_id(&responses, "path-ok")), "compute_tax");
    has(
        &failed(by_id(&responses, "path-bad-json")),
        "unknown argument `json`",
    );
}

#[test]
fn filters_tool_lists_shows_checks_and_rejects_malformed_inputs() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    fs::write(
        root.join(".justless.toml"),
        "[[filters]]\ncommand = [\"mytool\"]\nomit = \"^DEBUG:\"\n",
    )
    .unwrap();

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            call("list", "filters", json!({})),
            call("list-json", "filters", json!({"json": true})),
            call(
                "show-cargo",
                "filters",
                json!({"command": ["cargo", "test", "--release"]}),
            ),
            call(
                "show-cargo-json",
                "filters",
                json!({"command": ["cargo", "test"], "json": true}),
            ),
            call("show-custom", "filters", json!({"command": "mytool"})),
            call(
                "check-json",
                "filters",
                json!({"check": true, "json": true}),
            ),
            // Option-like command words stay positional after `--`.
            call(
                "flag-inject",
                "filters",
                json!({"command": ["--json", "--help"]}),
            ),
            // Invalid / mutually exclusive / non-exposed arguments.
            call(
                "both",
                "filters",
                json!({"command": ["cargo"], "check": true}),
            ),
            call("empty", "filters", json!({"command": []})),
            call("eject", "filters", json!({"eject": true})),
            call("input-file", "filters", json!({"input": "/etc/passwd"})),
        ],
    );

    // Strictly read-only: `filters` must never create `.justless/`.
    assert!(!root.join(".justless").exists());

    has(&succeeded(by_id(&responses, "list")), "Custom filters:");
    let list_json: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "list-json"))).unwrap();
    assert_eq!(list_json["project_rule_count"], 1, "{list_json}");
    assert!(
        list_json["builtin_progress_count"].as_u64().unwrap() > 0,
        "{list_json}"
    );

    let show_cargo = succeeded(by_id(&responses, "show-cargo"));
    has(&show_cargo, "test summary (cargo)");
    has(&show_cargo, "Routed by hooks: yes");

    let show_cargo_json: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "show-cargo-json"))).unwrap();
    assert_eq!(
        show_cargo_json["routed_by_hooks"], true,
        "{show_cargo_json}"
    );
    assert_eq!(
        show_cargo_json["profile"], "test summary (cargo)",
        "{show_cargo_json}"
    );

    let show_custom = succeeded(by_id(&responses, "show-custom"));
    has(&show_custom, "custom project rule");

    let check_json: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "check-json"))).unwrap();
    assert_eq!(check_json["valid"], true, "{check_json}");

    let injected = succeeded(by_id(&responses, "flag-inject"));
    has(&injected, "Command:         --json --help");
    has(&injected, "Match:           none");

    let both = by_id(&responses, "both");
    assert_eq!(both["error"]["code"], -32602, "{both}");
    has(
        both["error"]["message"].as_str().unwrap(),
        "`command` cannot be combined with `check`",
    );
    has(&failed(by_id(&responses, "empty")), "must not be empty");
    has(&failed(by_id(&responses, "eject")), "unknown argument");
    has(&failed(by_id(&responses, "input-file")), "unknown argument");
}

#[test]
fn mcp_strict_readonly_and_malformed_input_hardening() {
    let fixture = mixed_fixture();
    let root = fixture.path();

    let mut lines = vec![legacy_initialize()];
    for forbidden in [
        "edit", "rename", "move", "run", "exec", "init", "mask", "doctor", "test",
    ] {
        lines.push(call(format!("forbid-{forbidden}"), forbidden, json!({})));
    }
    lines.extend([
        call(
            "review-space-ref",
            "review",
            json!({"base": "main --upload-pack=x"}),
        ),
        call("review-blank-ref", "review", json!({"base": "   "})),
        call(
            "affected-space-ref",
            "affected",
            json!({"base": "main -c core.sshCommand=id"}),
        ),
        call("map-html", "map", json!({"html": true})),
        call("map-changed", "map", json!({"changed": true})),
        call("map-base", "map", json!({"base": "main"})),
        call("map-staged", "map", json!({"staged": true})),
        call("stats-all", "stats", json!({"all": true})),
        call(
            "log-unredacted",
            "log",
            json!({"run_id": "run-abc", "unredacted": true}),
        ),
        call(
            "search-unredacted",
            "search",
            json!({"run_id": "run-abc", "text": "x", "unredacted": true}),
        ),
    ]);

    let responses = exchange(root, &lines);
    for forbidden in [
        "edit", "rename", "move", "run", "exec", "init", "mask", "doctor", "test",
    ] {
        let reply = by_id(&responses, format!("forbid-{forbidden}"));
        assert_eq!(reply["error"]["code"], -32602, "{forbidden}: {reply}");
        has(
            reply["error"]["message"].as_str().unwrap(),
            &format!("Unknown tool: {forbidden}"),
        );
    }
    for (id, expected) in [
        ("review-space-ref", "Git ref"),
        ("review-blank-ref", "Git ref"),
        ("affected-space-ref", "Git ref"),
        ("map-html", "unknown argument"),
        ("map-changed", "unknown argument"),
        ("map-base", "unknown argument"),
        ("map-staged", "unknown argument"),
        ("stats-all", "unknown argument"),
        ("log-unredacted", "unknown argument"),
        ("search-unredacted", "unknown argument"),
    ] {
        has(&failed(by_id(&responses, id)), expected);
    }
}

#[cfg(unix)]
#[test]
fn opencode_plugin_hardening_secrets_surrogates_and_fail_open() {
    if Command::new("node").arg("--version").output().is_err() {
        eprintln!("skipped: node is not on PATH");
        return;
    }

    let project = TempDir::new().unwrap();
    let root = project.path().canonicalize().unwrap();
    let plugin_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("integrations/opencode.js");
    let plugin_url = format!("file://{}", plugin_path.display());

    // 1. Secret paths (.env*, .ssh/*, *.pem), tiny bash outputs, binary NUL reads,
    //    already-compacted footers, v2 exitCode:null, and JUSTLESS_DISABLE=1 MUST NOT
    //    spawn `justless hook-opencode`.
    let call_log = root.join("calls.log");
    let fake_bin = root.join("fake-justless");
    let fake_script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ncat > /dev/null\nprintf '{{\"output\":\"shrunk\"}}'\n",
        call_log.display()
    );
    crate::common::executable(&fake_bin, &fake_script);

    let guard_js = r#"
        const plugin = (await import(process.env.PLUGIN)).default;
        const v1 = await plugin.server({ directory: process.env.PROJECT });
        let v2After;
        let v2Context;
        let v2Tool;
        await plugin.setup({
          location: { directory: process.env.PROJECT },
          tool: {
            hook: async (name, cb) => { if (name === "execute.after") v2After = cb; },
            transform: async (cb) => { cb({ add: (t) => { v2Tool = t; } }); },
          },
          session: { hook: async (name, cb) => { if (name === "context") v2Context = cb; } },
        });

        const big = "SECRET_KEY=supersecretvalue1234567890\n".repeat(40);
        // Secret files in v1 & v2 read hooks AND mask hooks must stay raw without invoking binary.
        const secretPaths = [
          ".env",
          ".env.production",
          ".env-prod",
          ".env_staging",
          "config/.env-local",
          "secrets/.env_prod",
          "deploy/prod.env",
          ".ssh",
          ".aws",
          ".kube",
          ".gnupg",
          ".docker",
          ".git",
          "/home/alice/.aws",
          "/home/alice/.kube",
          ".ssh/id_rsa",
          "certs/tls.pem",
          "C:\\Users\\alice\\.aws\\credentials",
          "C:\\Users\\alice\\.kube\\config",
          "C:\\Users\\alice\\.ssh",
          "secrets\\.env-prod",
          "secrets\\.env_staging",
          "terraform.tfvars",
          "infra/prod.tfvars",
          "infra/prod.auto.tfvars",
          "infra/prod.auto.tfvars.json",
          "C:\\infra\\secrets.auto.tfvars",
        ];
        for (const p of secretPaths) {
          const out1 = { output: big, metadata: {} };
          await v1["tool.execute.after"]({ tool: "read", args: { filePath: p } }, out1);
          if (out1.output !== big) throw new Error(`v1 compacted secret ${p}`);
          const ev2 = {
            status: "completed",
            tool: "read",
            input: { path: p },
            result: { content: big, metadata: {}, output: { type: "text", content: big } },
          };
          await v2After(ev2);
          if (ev2.result.content !== big) throw new Error(`v2 compacted secret ${p}`);
        }
        // Duplicate secret reads in v1 & v2 context masking must never spawn `hook-opencode mask`.
        const v1SecretMsgs = [
          { info: { role: "user", model: { providerID: "anthropic", id: "claude-sonnet-4-6" } }, parts: [] },
          { info: { role: "assistant" }, parts: [
            { type: "tool", callID: "sec1", tool: "read", state: { status: "completed", input: { filePath: "infra/prod.auto.tfvars" }, output: big } },
            { type: "tool", callID: "sec2", tool: "read", state: { status: "completed", input: { filePath: "C:\\Users\\alice\\.aws\\credentials" }, output: big } },
            { type: "tool", callID: "sec3", tool: "read", state: { status: "completed", input: { filePath: ".env-prod" }, output: big } },
            { type: "tool", callID: "sec4", tool: "read", state: { status: "completed", input: { filePath: ".ssh" }, output: big } },
          ] },
        ];
        await v1["experimental.chat.messages.transform"]({}, { messages: v1SecretMsgs });
        const v2SecretMsgs = [
          { role: "assistant", content: [
            { type: "tool-call", id: "sc1", name: "read", input: { path: "infra/prod.tfvars" } },
            { type: "tool-call", id: "sc2", name: "read", input: { path: "secrets\\.env_staging" } },
            { type: "tool-call", id: "sc3", name: "read", input: { path: ".kube" } },
            { type: "tool-call", id: "sc4", name: "read", input: { path: "infra/prod.auto.tfvars.json" } },
          ] },
          { role: "tool", content: [
            { type: "tool-result", id: "sc1", name: "read", result: { type: "text", value: big } },
            { type: "tool-result", id: "sc2", name: "read", result: { type: "text", value: big } },
            { type: "tool-result", id: "sc3", name: "read", result: { type: "text", value: big } },
            { type: "tool-result", id: "sc4", name: "read", result: { type: "text", value: big } },
          ] },
        ];
        await v2Context({ model: { providerID: "anthropic", id: "claude-sonnet-4-6" }, messages: v2SecretMsgs });

        // Tiny bash output (<128B), binary NUL read, already-compacted footer, and v2 exitCode:null.
        const tiny = { output: "ok\n", metadata: { exit: 0 } };
        await v1["tool.execute.after"]({ tool: "bash", args: { command: "echo ok" } }, tiny);
        const binRead = { output: "abc\0" + "x".repeat(1000), metadata: {} };
        await v1["tool.execute.after"]({ tool: "read", args: { filePath: "a.bin" } }, binRead);
        const routed = { output: "x".repeat(600) + "\n[justless run-abc123 · exit 0]\n", metadata: { exit: 0 } };
        await v1["tool.execute.after"]({ tool: "bash", args: { command: "cargo test" } }, routed);
        const killedV2 = {
          status: "completed",
          tool: "shell",
          input: { command: "cargo test" },
          result: { content: "x".repeat(5000), metadata: { exit: 0 }, output: { exitCode: null } },
        };
        await v2After(killedV2);
        if (killedV2.result.content.length !== 5000) throw new Error("v2 exitCode:null compacted");

        // JUSTLESS_DISABLE=1 disables compaction even on large normal bash output.
        process.env.JUSTLESS_DISABLE = "1";
        const disabledOut = { output: "line\n".repeat(400), metadata: { exit: 0 } };
        await v1["tool.execute.after"]({ tool: "bash", args: { command: "rg foo src" } }, disabledOut);
        if (disabledOut.output.length !== 2000) throw new Error("JUSTLESS_DISABLE did not skip");
        delete process.env.JUSTLESS_DISABLE;

        // runReadonly blocks map --html/--out/--serve, filters test/eject, non-string args, --unredacted.
        const rejected = [];
        for (const [cmd, args] of [
          ["map", ["--html"]],
          ["map", ["--out=/tmp/x.html"]],
          ["map", ["--serve"]],
          ["filters", ["test", "--input", "/etc/passwd"]],
          ["filters", ["eject", "cargo"]],
          ["log", ["run-1", "--unredacted"]],
          ["read", [123]],
          ["edit", ["a.rs", "L1"]],
        ]) {
          try {
            await v2Tool.execute({ command: cmd, args }, {});
            rejected.push(`${cmd}:ALLOWED`);
          } catch {
            rejected.push(`${cmd}:blocked`);
          }
        }
        console.log(JSON.stringify({ rejected }));
    "#;

    let guard_out = Command::new("node")
        .args(["--input-type=module", "-e", guard_js])
        .env("PLUGIN", &plugin_url)
        .env("PROJECT", &root)
        .env("JUSTLESS_BIN", &fake_bin)
        .env_remove("JUSTLESS_DISABLE")
        .output()
        .unwrap();
    assert!(guard_out.status.success(), "{}", text(&guard_out.stderr));
    assert!(
        !call_log.exists(),
        "fake binary should never have been called, got: {:?}",
        fs::read_to_string(&call_log)
    );
    let guard_val: Value = serde_json::from_slice(&guard_out.stdout).unwrap();
    assert_eq!(
        guard_val["rejected"],
        json!([
            "map:blocked",
            "map:blocked",
            "map:blocked",
            "filters:blocked",
            "filters:blocked",
            "log:blocked",
            "read:blocked",
            "edit:blocked",
        ])
    );

    // 2. Real binary checks: lone UTF-16 surrogates never break sibling masking,
    //    Gemini / Claude / OpenAI model routing, cache_control protection,
    //    `filters` readonly tool execution, and missing-binary fail-open.
    let real_js = r#"
        const plugin = (await import(process.env.PLUGIN)).default;
        const body = "gemini and openai retirement verification line\n".repeat(40);
        const badSurrogate = "broken\uD83D" + "z".repeat(1500);

        // v1 with Gemini model + a lone-surrogate sibling part: good duplicates still retire.
        const v1 = await plugin.server({ directory: process.env.PROJECT });
        const secretBody = "DB_PASSWORD=never_cache_this_secret_payload_12345\n".repeat(30);
        const v1Msgs = [
          { info: { role: "user", model: { providerID: "google", id: "gemini-2.5-pro" } }, parts: [] },
          { info: { role: "assistant" }, parts: [
            { type: "tool", callID: "s0", tool: "read", state: { status: "completed", input: { filePath: "infra/prod.auto.tfvars" }, output: secretBody } },
            { type: "tool", callID: "s1", tool: "read", state: { status: "completed", input: { filePath: "infra/main.tf" }, output: body } },
            { type: "tool", callID: "s2", tool: "read", state: { status: "completed", output: badSurrogate } },
            { type: "tool", callID: "s3", tool: "read", state: { status: "completed", input: { filePath: "infra/main.tf" }, output: body } },
          ] },
        ];
        await v1["experimental.chat.messages.transform"]({}, { messages: v1Msgs });

        // v2 with Gemini model + cache_control protection + secret path protection + lone surrogate sibling + `filters` tool.
        let v2Context;
        let v2Tool;
        await plugin.setup({
          location: { directory: process.env.PROJECT },
          tool: {
            hook: async () => {},
            transform: async (cb) => { cb({ add: (t) => { v2Tool = t; } }); },
          },
          session: { hook: async (name, cb) => { if (name === "context") v2Context = cb; } },
        });
        const v2Msgs = [
          { role: "assistant", content: [
            { type: "tool-call", id: "c0", name: "read", input: { path: "C:\\Users\\alice\\.aws\\credentials" } },
            { type: "tool-call", id: "c1", name: "run_shell_command", input: { command: "cargo test" } },
            { type: "tool-call", id: "c2", name: "read", input: { path: "cached.rs" } },
            { type: "tool-call", id: "c3", name: "read", input: { path: "bad.bin" } },
            { type: "tool-call", id: "c4", name: "run_shell_command", input: { command: "cargo test" } },
          ] },
          { role: "tool", content: [
            { type: "tool-result", id: "c0", name: "read", result: { type: "text", value: secretBody } },
            { type: "tool-result", id: "c1", name: "run_shell_command", result: { type: "text", value: body } },
            { type: "tool-result", id: "c2", name: "read", cache_control: { type: "ephemeral" }, result: { type: "text", value: body } },
            { type: "tool-result", id: "c3", name: "read", result: { type: "text", value: badSurrogate } },
            { type: "tool-result", id: "c4", name: "run_shell_command", result: { type: "text", value: body } },
          ] },
        ];
        await v2Context({ model: { providerID: "google", id: "gemini-2.5-pro" }, messages: v2Msgs });

        // `filters show -- cargo test` via OpenCode v2 tool succeeds.
        const filtersRes = await v2Tool.execute({ command: "filters", args: ["show", "--json", "--", "cargo", "test"] }, {});
        const filtersJson = JSON.parse(filtersRes.content);

        // Missing binary fails open cleanly without throwing.
        process.env.JUSTLESS_BIN = "/nonexistent/justless-missing-bin";
        const failOpenOut = { output: "line\n".repeat(400), metadata: { exit: 0 } };
        await v1["tool.execute.after"]({ tool: "bash", args: { command: "rg foo src" } }, failOpenOut);
        const failOpenMsgs = [
          { info: { role: "user", model: { providerID: "openai", modelID: "gpt-5.5" } }, parts: [] },
          { info: { role: "assistant" }, parts: [
            { type: "tool", callID: "f1", tool: "read", state: { status: "completed", output: body } },
            { type: "tool", callID: "f2", tool: "read", state: { status: "completed", output: body } },
          ] },
        ];
        await v1["experimental.chat.messages.transform"]({}, { messages: failOpenMsgs });

        console.log(JSON.stringify({
          v1SecretKept: v1Msgs[1].parts[0].state.output === secretBody,
          v1First: v1Msgs[1].parts[1].state.output,
          v1Surrogate: v1Msgs[1].parts[2].state.output === badSurrogate,
          v1Latest: v1Msgs[1].parts[3].state.output === body,
          v2SecretKept: v2Msgs[1].content[0].result.value === secretBody,
          v2First: v2Msgs[1].content[1].result.value,
          v2CachedKept: v2Msgs[1].content[2].result.value === body,
          v2SurrogateKept: v2Msgs[1].content[3].result.value === badSurrogate,
          v2LatestKept: v2Msgs[1].content[4].result.value === body,
          filtersProfile: filtersJson.profile,
          failOpenAfter: failOpenOut.output.length === 2000,
          failOpenMask: failOpenMsgs[1].parts[0].state.output === body,
        }));
    "#;

    let real_out = Command::new("node")
        .args(["--input-type=module", "-e", real_js])
        .env("PLUGIN", &plugin_url)
        .env("PROJECT", &root)
        .env("JUSTLESS_BIN", BIN)
        .env_remove("JUSTLESS_DISABLE")
        .output()
        .unwrap();
    assert!(real_out.status.success(), "{}", text(&real_out.stderr));
    let real_val: Value = serde_json::from_slice(&real_out.stdout).unwrap();
    assert_eq!(real_val["v1SecretKept"], true, "{real_val}");
    starts(real_val["v1First"].as_str().unwrap(), "[justless recall ");
    assert_eq!(real_val["v1Surrogate"], true, "{real_val}");
    assert_eq!(real_val["v1Latest"], true, "{real_val}");
    assert_eq!(real_val["v2SecretKept"], true, "{real_val}");
    starts(real_val["v2First"].as_str().unwrap(), "[justless recall ");
    assert_eq!(real_val["v2CachedKept"], true, "{real_val}");
    assert_eq!(real_val["v2SurrogateKept"], true, "{real_val}");
    assert_eq!(real_val["v2LatestKept"], true, "{real_val}");
    // Confirm the secret payload was NEVER written into `.justless/observations/`.
    let obs_dir = root.join(".justless/observations");
    if obs_dir.is_dir() {
        for entry in fs::read_dir(&obs_dir).unwrap().flatten() {
            if entry.path().is_file() {
                let raw = fs::read_to_string(entry.path()).unwrap_or_default();
                assert!(
                    !raw.contains("never_cache_this_secret_payload_12345"),
                    "secret file content leaked into {}",
                    entry.path().display()
                );
            }
        }
    }
    assert_eq!(
        real_val["filtersProfile"], "test summary (cargo)",
        "{real_val}"
    );
    assert_eq!(real_val["failOpenAfter"], true, "{real_val}");
    assert_eq!(real_val["failOpenMask"], true, "{real_val}");
}

#[test]
fn mcp_read_kind_filter_openapi_and_rejects_flag_injection() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    let openapi = concat!(
        "openapi: 3.0.3\n",
        "info:\n",
        "  title: Orders API\n",
        "  version: '1.0'\n",
        "servers:\n",
        "  - url: /api\n",
        "paths:\n",
        "  /orders/{id}:\n",
        "    get:\n",
        "      operationId: getOrder\n",
        "      summary: Load an order by id\n",
        "      responses:\n",
        "        '200':\n",
        "          description: ok\n",
        "          content:\n",
        "            application/json:\n",
        "              schema:\n",
        "                $ref: '#/components/schemas/Order'\n",
        "  /orders:\n",
        "    post:\n",
        "      operationId: createOrder\n",
        "      summary: Create an order\n",
        "      responses:\n",
        "        '201':\n",
        "          description: created\n",
        "components:\n",
        "  schemas:\n",
        "    Order:\n",
        "      type: object\n",
        "      properties:\n",
        "        id:\n",
        "          type: string\n",
        "        total_cents:\n",
        "          type: integer\n",
        "    Invoice:\n",
        "      type: object\n",
        "      properties:\n",
        "        number:\n",
        "          type: string\n",
    );
    fs::write(root.join("openapi.yaml"), openapi).unwrap();

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            request("list", "tools/list", json!({})),
            call(
                "read-pipe",
                "read",
                json!({"file": "openapi.yaml", "kind": "operation|schema"}),
            ),
            call(
                "read-comma-json",
                "read",
                json!({"file": "openapi.yaml", "kind": "operation,schema", "json": true}),
            ),
            call(
                "read-ops-json",
                "read",
                json!({"file": "openapi.yaml", "kind": "operation", "json": true}),
            ),
            call(
                "bad-flag",
                "read",
                json!({"file": "openapi.yaml", "kind": "--unredacted"}),
            ),
            call(
                "bad-short-flag",
                "read",
                json!({"file": "openapi.yaml", "kind": "-x"}),
            ),
            call(
                "bad-second-flag",
                "read",
                json!({"file": "openapi.yaml", "kind": "operation|--unredacted"}),
            ),
            call(
                "bad-ws",
                "read",
                json!({"file": "openapi.yaml", "kind": "   "}),
            ),
            call(
                "bad-ctrl",
                "read",
                json!({"file": "openapi.yaml", "kind": "operation\n--json"}),
            ),
        ],
    );

    let tools = by_id(&responses, "list")["result"]["tools"]
        .as_array()
        .unwrap();
    let schema_bytes = serde_json::to_string(tools).unwrap().len();
    assert!(
        schema_bytes < 6_400,
        "tools/list schema must stay < 6,400 bytes, got {schema_bytes}"
    );
    let read_props = &find_tool(tools, "read")["inputSchema"]["properties"];
    assert_eq!(read_props["kind"]["type"], "string");

    let text_out = succeeded(by_id(&responses, "read-pipe"));
    has(&text_out, "getOrder");
    has(&text_out, "createOrder");
    has(&text_out, "Order");
    has(&text_out, "Invoice");
    assert!(!text_out.contains("section |"), "{text_out}");

    let comma_json: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "read-comma-json"))).unwrap();
    let comma_entries = comma_json["entries"].as_array().unwrap();
    assert!(comma_entries.len() >= 4, "{comma_json}");
    assert!(
        comma_entries
            .iter()
            .all(|e| matches!(e["kind"].as_str(), Some("operation" | "schema"))),
        "{comma_json}"
    );

    let ops_json: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "read-ops-json"))).unwrap();
    let ops_entries = ops_json["entries"].as_array().unwrap();
    assert_eq!(ops_entries.len(), 2, "{ops_json}");
    assert!(
        ops_entries
            .iter()
            .all(|e| e["kind"].as_str() == Some("operation")),
        "{ops_json}"
    );

    for id in [
        "bad-flag",
        "bad-short-flag",
        "bad-second-flag",
        "bad-ws",
        "bad-ctrl",
    ] {
        has(&failed(by_id(&responses, id)), "`kind` must be");
    }
}

#[test]
fn mcp_map_review_and_lookup_on_asyncapi_openapi_and_rust_trait_repo() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    };

    fs::create_dir_all(root.join("spec")).unwrap();
    fs::create_dir_all(root.join("events")).unwrap();
    fs::create_dir_all(root.join("backend")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();

    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"poly_mcp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("spec/openapi.yaml"),
        concat!(
            "openapi: 3.0.3\n",
            "info:\n",
            "  title: Orders API\n",
            "  version: '1.0'\n",
            "servers:\n",
            "  - url: /api\n",
            "paths:\n",
            "  /orders/{id}:\n",
            "    get:\n",
            "      operationId: getOrder\n",
            "      responses:\n",
            "        '200':\n",
            "          description: ok\n",
            "          content:\n",
            "            application/json:\n",
            "              schema:\n",
            "                $ref: '#/components/schemas/Order'\n",
            "components:\n",
            "  schemas:\n",
            "    Order:\n",
            "      type: object\n",
            "      properties:\n",
            "        id:\n",
            "          type: string\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("events/orders.yaml"),
        concat!(
            "asyncapi: 2.6.0\n",
            "info:\n",
            "  title: Orders Events\n",
            "  version: '1.0'\n",
            "channels:\n",
            "  orders.created:\n",
            "    publish:\n",
            "      operationId: publishOrderCreated\n",
            "      message:\n",
            "        $ref: '#/components/messages/OrderCreated'\n",
            "components:\n",
            "  messages:\n",
            "    OrderCreated:\n",
            "      payload:\n",
            "        $ref: '#/components/schemas/OrderPayload'\n",
            "  schemas:\n",
            "    OrderPayload:\n",
            "      type: object\n",
            "      properties:\n",
            "        order_id:\n",
            "          type: string\n",
        ),
    )
    .unwrap();
    fs::write(
        root.join("backend/orders.py"),
        concat!(
            "from fastapi import APIRouter\n\n",
            "router = APIRouter(prefix=\"/api\")\n\n",
            "@router.get(\"/orders/{id}\")\n",
            "def get_order_handler(id: str):\n",
            "    return {\"id\": id}\n",
        ),
    )
    .unwrap();
    let lib_v1 = concat!(
        "pub mod runner;\n\n",
        "pub trait Processor {\n",
        "    fn process(&self) -> u32;\n",
        "}\n\n",
        "pub struct Worker {\n",
        "    pub id: u32,\n",
        "}\n\n",
        "impl Worker {\n",
        "    fn inner_step(&self) -> u32 {\n",
        "        self.id + 1\n",
        "    }\n",
        "}\n\n",
        "impl Processor for Worker {\n",
        "    fn process(&self) -> u32 {\n",
        "        self.inner_step()\n",
        "    }\n",
        "}\n",
    );
    fs::write(root.join("src/lib.rs"), lib_v1).unwrap();
    fs::write(
        root.join("src/runner.rs"),
        concat!(
            "use crate::{Processor, Worker};\n\n",
            "pub fn run_dyn(p: &dyn Processor) -> u32 {\n",
            "    p.process()\n",
            "}\n\n",
            "pub fn run_generic<T: Processor>(p: &T) -> u32 {\n",
            "    p.process()\n",
            "}\n\n",
            "pub fn build_worker(id: u32) -> Worker {\n",
            "    Worker { id }\n",
            "}\n",
        ),
    )
    .unwrap();

    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "initial"]);

    // Stage a change to `Worker::inner_step` so `review --staged` exercises
    // Rust trait-dispatch blast radius (`inner_step` -> `Worker::process` -> `run_dyn`/`run_generic`).
    fs::write(
        root.join("src/lib.rs"),
        lib_v1.replace("self.id + 1", "self.id + 2"),
    )
    .unwrap();
    git(&["add", "src/lib.rs"]);

    let responses = exchange(
        root,
        &[
            legacy_initialize(),
            call("map-text", "map", json!({"budget": 2400})),
            call("map-json", "map", json!({"budget": 2400, "json": true})),
            call(
                "review-text",
                "review",
                json!({"staged": true, "depth": 3, "budget": 3000}),
            ),
            call(
                "review-json",
                "review",
                json!({"staged": true, "depth": 3, "budget": 3000, "json": true}),
            ),
            call(
                "lookup-asyncapi",
                "lookup",
                json!({"question": "publishOrderCreated OrderPayload", "json": true}),
            ),
            call(
                "lookup-openapi",
                "lookup",
                json!({"question": "GET /api/orders getOrder", "graph": true, "json": true}),
            ),
            call(
                "lookup-trait",
                "lookup",
                json!({"question": "Processor Worker run_dyn", "graph": true, "json": true}),
            ),
            call("query-asyncapi", "query", json!({"symbol": "OrderPayload"})),
            call(
                "read-rust-kind",
                "read",
                json!({"file": "src/lib.rs", "kind": "trait|struct", "json": true}),
            ),
            call(
                "read-openapi-kind",
                "read",
                json!({"file": "spec/openapi.yaml", "kind": "operation|schema", "json": true}),
            ),
        ],
    );

    let map_text = succeeded(by_id(&responses, "map-text"));
    has(&map_text, "src/");
    let map_json: Value = serde_json::from_str(&succeeded(by_id(&responses, "map-json"))).unwrap();
    assert!(map_json["files"].as_u64().unwrap() >= 5, "{map_json}");

    let review_text = succeeded(by_id(&responses, "review-text"));
    has(&review_text, "inner_step");
    has(&review_text, "run_dyn");
    let review_json: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "review-json"))).unwrap();
    let review_s = review_json.to_string();
    assert!(
        review_s.contains("inner_step") && review_s.contains("run_dyn"),
        "{review_json}"
    );

    let lookup_async: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "lookup-asyncapi"))).unwrap();
    assert!(
        lookup_async["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["file"].as_str() == Some("events/orders.yaml")),
        "{lookup_async}"
    );

    let lookup_open: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "lookup-openapi"))).unwrap();
    assert!(
        lookup_open["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| {
                matches!(
                    hit["file"].as_str(),
                    Some("spec/openapi.yaml" | "backend/orders.py")
                )
            }),
        "{lookup_open}"
    );
    assert!(lookup_open.get("graph_paths").is_some(), "{lookup_open}");

    let lookup_trait: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "lookup-trait"))).unwrap();
    assert!(
        lookup_trait["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| { matches!(hit["file"].as_str(), Some("src/lib.rs" | "src/runner.rs")) }),
        "{lookup_trait}"
    );

    let query_async = succeeded(by_id(&responses, "query-asyncapi"));
    has(&query_async, "events/orders.yaml");
    has(&query_async, "OrderPayload");

    let rust_outline: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "read-rust-kind"))).unwrap();
    let rust_entries = rust_outline["entries"].as_array().unwrap();
    assert_eq!(rust_entries.len(), 2, "{rust_outline}");
    assert!(
        rust_entries
            .iter()
            .all(|e| matches!(e["kind"].as_str(), Some("trait" | "struct"))),
        "{rust_outline}"
    );

    let openapi_outline: Value =
        serde_json::from_str(&succeeded(by_id(&responses, "read-openapi-kind"))).unwrap();
    let openapi_entries = openapi_outline["entries"].as_array().unwrap();
    assert_eq!(openapi_entries.len(), 2, "{openapi_outline}");
    assert!(
        openapi_entries
            .iter()
            .all(|e| matches!(e["kind"].as_str(), Some("operation" | "schema"))),
        "{openapi_outline}"
    );
}

#[test]
fn doctor_json_exposes_rules_version_and_read_only_lookup_diagnostics() {
    let project = TempDir::new().unwrap();
    let root = project.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"doc_lookup\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn billing_invoice_total(x: u64) -> u64 { x * 2 }\n",
    )
    .unwrap();

    let run_doctor_json = || -> Value {
        let out = Command::new(BIN)
            .args(["--root"])
            .arg(root)
            .args(["doctor", "--json"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            matches!(out.status.code(), Some(0 | 1)),
            "doctor --json unexpected exit {:?}: {}",
            out.status.code(),
            text(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. Fresh workspace: `rules_version` present, lookup absent, ZERO `.justless/` created.
    let fresh = run_doctor_json();
    let rules_ver = fresh["rules_version"]
        .as_str()
        .expect("doctor --json must expose string rules_version");
    assert!(!rules_ver.is_empty(), "{fresh:#}");
    assert_eq!(fresh["state"]["lookup_bytes"], Value::Null);
    assert_eq!(fresh["state"]["lookup_stale"], json!(false));
    assert_eq!(fresh["state"]["lookup_corrupt"], json!(false));
    assert!(!root.join(".justless").exists());

    // 2. Verify `rules_version` matches what a real captured run records in `redaction.rules`.
    let run_id = captured(root, "echo 'clean-run-for-rules-version'");
    let record: Value = serde_json::from_slice(
        &fs::read(root.join(format!(".justless/runs/{run_id}/record.json"))).unwrap(),
    )
    .unwrap();
    let recorded_rules = record["redaction"]["rules"].as_str().unwrap_or("");
    assert!(
        recorded_rules.starts_with(&format!("r{rules_ver}-")),
        "doctor rules_version {rules_ver:?} must match run record redaction.rules {recorded_rules:?}"
    );

    // 3. Build `.justless/lookup/` via `justless lookup`, then inspect read-only via `doctor --json`.
    let lkp = Command::new(BIN)
        .args(["--root"])
        .arg(root)
        .args(["lookup", "billing_invoice_total"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(lkp.status.success(), "{}", text(&lkp.stderr));

    let manifest_path = root.join(".justless/lookup/manifest.bin");
    assert!(manifest_path.is_file());
    let healthy = run_doctor_json();
    assert!(healthy["state"]["lookup_bytes"].as_u64().unwrap() > 0);
    assert_eq!(
        healthy["state"]["lookup_version"],
        healthy["state"]["expected_lookup_version"]
    );
    assert_eq!(healthy["state"]["lookup_stale"], json!(false));
    assert_eq!(healthy["state"]["lookup_corrupt"], json!(false));

    // 4. Stale lookup format version warns without mutating `manifest.bin`.
    let mut stale_bytes = fs::read(&manifest_path).unwrap();
    let cur_ver = u32::from_le_bytes(stale_bytes[4..8].try_into().unwrap());
    stale_bytes[4..8].copy_from_slice(&cur_ver.wrapping_sub(1).to_le_bytes());
    fs::write(&manifest_path, &stale_bytes).unwrap();
    let stale = run_doctor_json();
    assert_eq!(stale["state"]["lookup_stale"], json!(true), "{stale:#}");
    assert_eq!(stale["state"]["lookup_corrupt"], json!(false), "{stale:#}");
    assert_eq!(fs::read(&manifest_path).unwrap(), stale_bytes);

    // 5. Corrupt `manifest.bin` warns without mutating it.
    let corrupt_bytes = b"CORRUPT_MANIFEST".to_vec();
    fs::write(&manifest_path, &corrupt_bytes).unwrap();
    let corrupt = run_doctor_json();
    assert_eq!(
        corrupt["state"]["lookup_corrupt"],
        json!(true),
        "{corrupt:#}"
    );
    assert_eq!(fs::read(&manifest_path).unwrap(), corrupt_bytes);
}
