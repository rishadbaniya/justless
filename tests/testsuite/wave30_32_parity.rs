//! End-to-end black-box binary integration tests covering Waves 30–32 cross-crate
//! capabilities through the compiled `justless` CLI:
//!
//! 1. AsyncAPI 2.x/3.x + Protobuf `import public`/`oneof`/`stream` + GraphQL
//!    Federation cross-layer graph (`query`, `path`, `review --json`, `affected`,
//!    `pack`, `map --unused`, offline `map --html --out -`).
//! 2. C/C++ `.hpp` <-> `.cpp` and C `.h` <-> `.c` header/implementation bridging,
//!    Zig cross-file `@import`, and Rust macros (`tokio::select!`, `tracing::info!`,
//!    `tokio::spawn(async move { ... })`) + Axum/Actix/Rocket web routes linked
//!    to `openapi.yaml`.
//! 3. Sound Bazel `BUILD.bazel` affected-test selection (`justless test --affected
//!    --dry-run --json -- bazel test ...`), strict scope enforcement, and honest
//!    fallbacks on `MODULE.bazel`, `*.bzl`, and `glob(...)`.
//! 4. Polyglot `move` (C/C++ `#include`, Zig `@import`, Rust cross-crate workspace
//!    `use`) and named-arg-safe polyglot `rename` (Kotlin, Swift, Dart) with
//!    fail-closed cross-file protection.
//! 5. Failure-first reports (`cargo test` `pretty_assertions`, `go test` `DATA RACE`,
//!    `terraform plan` destroy-first pinning), `justless exec` structured log
//!    folding (`tracing`, `uvicorn`) & stacktrace collapsing (Swift, ASan),
//!    `postroute` (`hook-claude after-bash`), `read_gate` secret-path guard
//!    (`hook-agy before-read`), MCP `read` `--kind` filter, `stats --json`
//!    refined view buckets, `discover --plan` privacy, `doctor --json`
//!    `rules_version: "8"` & read-only `.justless/lookup/` diagnostics, and
//!    `map --cycles` DAG verification.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

#[cfg(unix)]
use sha2::{Digest, Sha256};

use crate::common::{BIN, git, has, lacks, mcp_session, piped, starts, text};
#[cfg(unix)]
use crate::common::{executable, run_id};

/// Isolated project workspace + fake `HOME` and optional local `PATH` shims so
/// black-box binary runs never touch host agent configs or the network.
struct Sandbox {
    _temp: TempDir,
    base: PathBuf,
    root: PathBuf,
    bin: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("repo");
        let bin = base.join("bin");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(base.join("home")).unwrap();
        fs::create_dir_all(&bin).unwrap();
        Self {
            _temp: temp,
            base,
            root,
            bin,
        }
    }

    fn write(&self, files: &[(&str, &str)]) {
        for (rel, content) in files {
            let path = self.root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.root.join(rel)).unwrap()
    }

    fn init_git(&self) {
        git(&self.root, &["init", "-q", "-b", "main"]);
        git(&self.root, &["add", "."]);
        git(&self.root, &["commit", "-qm", "initial"]);
    }

    fn path_env(&self) -> String {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let bin_dir = PathBuf::from(BIN).parent().unwrap().to_path_buf();
        format!(
            "{}{sep}{}{sep}{}",
            self.bin.display(),
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let home = self.base.join("home");
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(&self.root)
            .env("PATH", self.path_env())
            .env("HOME", &home)
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("JUSTLESS_TEST_CLAUDE_MANAGED_DIR", home.join("managed"))
            .env_remove("CLAUDE_PROJECT_DIR")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("JUSTLESS_SESSION")
            .env_remove("JUSTLESS_DISABLE");
        command
    }

    fn run_cli(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> (String, String) {
        let out = self.run_cli(args);
        assert!(
            out.status.success(),
            "justless {args:?} failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            text(&out.stdout),
            text(&out.stderr)
        );
        (text(&out.stdout), text(&out.stderr))
    }

    fn ok_json(&self, args: &[&str]) -> Value {
        let (stdout, stderr) = self.ok(args);
        serde_json::from_str(&stdout).unwrap_or_else(|err| {
            panic!("invalid JSON from {args:?}: {err}\nstdout:\n{stdout}\nstderr:\n{stderr}")
        })
    }

    fn hook_json(&self, args: &[&str], input: &Value) -> Value {
        let mut command = self.cmd(args);
        let out = piped(&mut command, input.to_string().as_bytes());
        assert!(
            out.status.success(),
            "hook {args:?} failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status.code(),
            text(&out.stdout),
            text(&out.stderr)
        );
        let stdout = text(&out.stdout);
        if stdout.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&stdout)
                .unwrap_or_else(|err| panic!("invalid hook JSON for {args:?}: {err}\n{stdout}"))
        }
    }

    #[cfg(unix)]
    fn write_shim(&self, name: &str, script_body: &str) {
        let path = self.bin.join(name);
        executable(&path, &format!("#!/bin/sh\n{script_body}\n"));
    }

    #[cfg(unix)]
    fn write_fixture_shim(&self, name: &str, fixture_name: &str, body: &str, exit_code: i32) {
        let fixture = self.base.join(fixture_name);
        fs::write(&fixture, body).unwrap();
        let script = format!("cat '{}'\nexit {exit_code}", fixture.display());
        self.write_shim(name, &script);
    }

    #[cfg(unix)]
    fn write_split_shim(
        &self,
        name: &str,
        prefix: &str,
        stdout_body: &str,
        stderr_body: &str,
        exit_code: i32,
    ) {
        let out_file = self.base.join(format!("{prefix}.stdout"));
        let err_file = self.base.join(format!("{prefix}.stderr"));
        fs::write(&out_file, stdout_body).unwrap();
        fs::write(&err_file, stderr_body).unwrap();
        let script = format!(
            "cat '{}'\ncat '{}' >&2\nexit {exit_code}",
            out_file.display(),
            err_file.display()
        );
        self.write_shim(name, &script);
    }
}

/// Extracts the embedded JSON payload from a `justless map --html` page.
fn html_graph_payload(page: &str) -> Value {
    let marker = r#"<script id="justless-graph" type="application/json">"#;
    let start = page.find(marker).expect("embedded graph JSON") + marker.len();
    let end = page[start..].find("</script>").expect("closing script tag") + start;
    serde_json::from_str(&page[start..end]).unwrap()
}

fn single_runner(plan: &Value) -> &Value {
    let runners = plan["runners"].as_array().expect("runners array");
    assert_eq!(runners.len(), 1, "expected 1 runner in plan:\n{plan:#}");
    &runners[0]
}

fn step_argv(runner: &Value) -> Vec<&str> {
    runner["steps"][0]["argv"]
        .as_array()
        .expect("step argv")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

fn has_reason_code(runner: &Value, code: &str) -> bool {
    runner["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["code"] == code)
}

#[cfg(unix)]
fn base62(seed: &str, length: usize) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = String::with_capacity(length);
    let mut block = Sha256::digest(seed.as_bytes());
    while out.len() < length {
        for byte in block {
            if out.len() < length {
                out.push(ALPHABET[usize::from(byte) % ALPHABET.len()] as char);
            }
        }
        block = Sha256::digest(block);
    }
    out
}

#[cfg(unix)]
#[track_caller]
fn assert_secret_hidden(haystack: &str, secret: &str, label: &str) {
    for piece in secret.as_bytes().windows(8) {
        let needle = std::str::from_utf8(piece).unwrap();
        assert!(
            !haystack.contains(needle),
            "{label}: leaked secret fragment {needle:?} in:\n{haystack}"
        );
    }
}

// ============================================================================
// 1. AsyncAPI 2.x/3.x + Protobuf import public/oneof/stream + GraphQL Federation
// ============================================================================

#[test]
fn asyncapi_protobuf_import_public_and_graphql_federation_e2e() {
    let sb = Sandbox::new();
    let common_v1 = concat!(
        "asyncapi: 2.6.0\n",
        "components:\n",
        "  schemas:\n",
        "    OrderPayload:\n",
        "      type: object\n",
        "      properties:\n",
        "        id:\n",
        "          type: string\n",
        "        total_cents:\n",
        "          type: integer\n",
    );
    let asyncapi_v1 = concat!(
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
        "    subscribe:\n",
        "      operationId: onOrderCreated\n",
        "      message:\n",
        "        $ref: '#/components/messages/OrderCreated'\n",
        "  orders.legacy:\n",
        "    subscribe:\n",
        "      operationId: onLegacyOrder\n",
        "      message:\n",
        "        $ref: '#/components/messages/LegacyOrder'\n",
        "components:\n",
        "  messages:\n",
        "    OrderCreated:\n",
        "      payload:\n",
        "        $ref: './common.yaml#/components/schemas/OrderPayload'\n",
        "    LegacyOrder:\n",
        "      payload:\n",
        "        type: object\n",
        "  schemas:\n",
        "    UnusedAsyncSchema:\n",
        "      type: object\n",
        "      properties:\n",
        "        note:\n",
        "          type: string\n",
    );
    let asyncapi_v3 = concat!(
        "asyncapi: 3.0.0\n",
        "info:\n",
        "  title: User Events\n",
        "  version: '1.0'\n",
        "channels:\n",
        "  userSignedUp:\n",
        "    address: user.signedup\n",
        "    messages:\n",
        "      signedUp:\n",
        "        $ref: '#/components/messages/UserSignedUp'\n",
        "operations:\n",
        "  sendUserSignedUp:\n",
        "    action: send\n",
        "    channel:\n",
        "      $ref: '#/channels/userSignedUp'\n",
        "components:\n",
        "  messages:\n",
        "    UserSignedUp:\n",
        "      payload:\n",
        "        $ref: './common.yaml#/components/schemas/OrderPayload'\n",
    );

    sb.write(&[
        (
            "Cargo.toml",
            "[package]\nname = \"idl_parity\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("spec/common.yaml", common_v1),
        ("spec/asyncapi.yaml", asyncapi_v1),
        ("spec/users_v3.yaml", asyncapi_v3),
        (
            "proto/leaf.proto",
            "syntax = \"proto3\";\nmessage CardPayload {\n  string last4 = 1;\n}\n",
        ),
        (
            "proto/reexport.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import public \"leaf.proto\";\n",
                "message WatchReq {\n  string filter = 1;\n}\n",
            ),
        ),
        (
            "proto/orders.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "import \"reexport.proto\";\n",
                "service BillingStream {\n",
                "  rpc Watch(stream WatchReq) returns (stream PaymentEvent);\n",
                "}\n",
                "message PaymentEvent {\n",
                "  oneof method {\n",
                "    CardPayload card = 1;\n",
                "  }\n",
                "}\n",
            ),
        ),
        (
            "schema/users.graphql",
            concat!(
                "type User @key(fields: \"id\") {\n",
                "  id: ID!\n",
                "}\n",
                "type Query {\n",
                "  user(id: ID!): User\n",
                "}\n",
            ),
        ),
        (
            "schema/orders.graphql",
            concat!(
                "extend schema @link(url: \"https://specs.apollo.dev/federation/v2.0\", import: [\"@key\", \"@external\"])\n",
                "type Money {\n  amount: Int!\n}\n",
                "type Order @key(fields: \"id\") {\n",
                "  id: ID!\n",
                "  total: Money!\n",
                "}\n",
                "extend type User @key(fields: \"id\") {\n",
                "  id: ID! @external\n",
                "  orders: [Order!]!\n",
                "}\n",
            ),
        ),
        (
            "schema/shipping.graphql",
            concat!(
                "type Shipment {\n  code: String!\n}\n",
                "extend type Order @key(fields: \"id\") {\n",
                "  id: ID! @external\n",
                "  shipment: Shipment!\n",
                "}\n",
            ),
        ),
        (
            "src/lib.rs",
            concat!(
                "pub fn publish_order_created() -> &'static str {\n",
                "    let topic = \"orders.created\";\n",
                "    topic\n",
                "}\n\n",
                "pub fn fetch_user() {\n",
                "    QueryResolvers::user();\n",
                "}\n\n",
                "fn truly_unused_rust_helper() -> u32 {\n",
                "    0\n",
                "}\n\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n",
                "    #[test]\n",
                "    fn test_publish_order_created() {\n",
                "        assert_eq!(publish_order_created(), \"orders.created\");\n",
                "    }\n",
                "    #[test]\n",
                "    fn test_fetch_user() {\n",
                "        fetch_user();\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "worker/consumer.py",
            concat!(
                "def on_order_created(event):\n",
                "    channel = \"orders.created\"\n",
                "    return (channel, event)\n\n",
                "def on_legacy_order(event):\n",
                "    channel = \"orders.legacy\"\n",
                "    return (channel, event)\n",
            ),
        ),
        (
            "worker/test_consumer.py",
            concat!(
                "from worker.consumer import on_order_created\n\n",
                "def test_on_order_created():\n",
                "    assert on_order_created({\"id\": \"1\"})[0] == \"orders.created\"\n",
            ),
        ),
        (
            "web/events.ts",
            concat!(
                "export function sendUserSignedup(userId: string) {\n",
                "  const topic = 'user.signedup';\n",
                "  return { topic, userId };\n",
                "}\n",
            ),
        ),
        (
            "web/events.test.ts",
            concat!(
                "import { sendUserSignedup } from './events';\n",
                "it('sends signup event', () => {\n",
                "  sendUserSignedup('u1');\n",
                "});\n",
            ),
        ),
    ]);
    sb.init_git();

    // 1. `query`: AsyncAPI 2.x/3.x, external `$ref` schema, Protobuf `import public` +
    //    `oneof` + `stream`, and GraphQL Federation extensions.
    let (q_pub, _) = sb.ok(&["query", "publishOrderCreated"]);
    has(&q_pub, "spec/asyncapi.yaml");
    has(&q_pub, "OrderCreated");

    let (q_payload, _) = sb.ok(&["query", "OrderPayload"]);
    has(&q_payload, "spec/common.yaml");
    has(&q_payload, "OrderCreated");
    has(&q_payload, "UserSignedUp");

    let (q_v3, _) = sb.ok(&["query", "sendUserSignedUp"]);
    has(&q_v3, "spec/users_v3.yaml");
    has(&q_v3, "userSignedUp");

    let (q_proto, _) = sb.ok(&["query", "BillingStream::Watch"]);
    has(&q_proto, "proto/orders.proto");
    has(&q_proto, "WatchReq");
    has(&q_proto, "PaymentEvent");

    let (q_card, _) = sb.ok(&["query", "CardPayload"]);
    has(&q_card, "proto/leaf.proto");
    has(&q_card, "PaymentEvent");

    let (q_order, _) = sb.ok(&["query", "Order"]);
    has(&q_order, "schema/orders.graphql");
    has(&q_order, "Money");
    has(&q_order, "Shipment");
    has(&q_order, "User");

    // 2. `path`: AsyncAPI external `$ref`, Protobuf `import public` + `oneof` + `stream`,
    //    and GraphQL Federation reverse/forward traversal.
    let (p_async, _) = sb.ok(&["path", "publish_order_created", "OrderPayload"]);
    has(&p_async, "idl_parity::publish_order_created");
    has(&p_async, "spec/asyncapi.yaml");
    has(&p_async, "spec/common.yaml::OrderPayload");

    let (p_proto, _) = sb.ok(&["path", "BillingStream::Watch", "CardPayload"]);
    has(&p_proto, "proto/orders.proto::BillingStream::Watch");
    has(&p_proto, "proto/orders.proto::PaymentEvent");
    has(&p_proto, "proto/leaf.proto::CardPayload");

    let (p_gql, _) = sb.ok(&["path", "Query::user", "Money"]);
    has(&p_gql, "schema/users.graphql::Query::user");
    has(&p_gql, "schema/users.graphql::User");
    has(&p_gql, "schema/orders.graphql::Order");
    has(&p_gql, "schema/orders.graphql::Money");

    // 3. `affected`: changing shared AsyncAPI `OrderPayload` (4 hops across AsyncAPI 3.0)
    //    and federated `Money` reaches polyglot consumers and tests!
    let (aff_async, _) = sb.ok(&["affected", "OrderPayload", "--depth", "4"]);
    has(&aff_async, "publish_order_created");
    has(&aff_async, "on_order_created");
    has(&aff_async, "sendUserSignedup");
    has(&aff_async, "test_publish_order_created");
    has(&aff_async, "test_on_order_created");
    has(&aff_async, "\"sends signup event\"");

    let (aff_gql, _) = sb.ok(&["affected", "Money"]);
    has(&aff_gql, "Order");
    has(&aff_gql, "User");
    has(&aff_gql, "test_fetch_user");

    // 4. `pack`: gathers AsyncAPI spec, external `$ref` `common.yaml`, and handlers.
    let (pack, _) = sb.ok(&[
        "pack",
        "update orders.created AsyncAPI OrderCreated event and OrderPayload schema",
        "--budget",
        "12000",
    ]);
    has(&pack, "spec/asyncapi.yaml");
    has(&pack, "spec/common.yaml");
    has(&pack, "src/lib.rs");

    // 5. `map --unused`: catches real unused Rust fn, ZERO false positives on
    //    AsyncAPI, Protobuf, or GraphQL declarative IDL symbols.
    let (unused, _) = sb.ok(&["map", "--unused"]);
    has(&unused, "truly_unused_rust_helper");
    for declarative in [
        "orders.created",
        "orders.legacy",
        "publishOrderCreated",
        "OrderCreated",
        "UnusedAsyncSchema",
        "OrderPayload",
        "userSignedUp",
        "sendUserSignedUp",
        "UserSignedUp",
        "BillingStream",
        "PaymentEvent",
        "CardPayload",
        "WatchReq",
        "Order",
        "Money",
        "Shipment",
    ] {
        lacks(&unused, declarative);
    }

    // 6. `map --html --out -`: strictly offline (zero external CDN URLs) with
    //    API layer badges for AsyncAPI, Protobuf, and GraphQL.
    let (html, _) = sb.ok(&["map", "--html", "--out", "-"]);
    starts(&html, "<!DOCTYPE html>");
    lacks(&html, "http://");
    lacks(&html, "https://");
    has(&html, "layer-api");
    let graph = html_graph_payload(&html);
    let schema_layers = graph["summary"]["schema_layers"].as_array().unwrap();
    for expected_lang in ["AsyncAPI", "Protobuf", "GraphQL"] {
        assert!(
            schema_layers
                .iter()
                .any(|l| l["lang"] == expected_lang && l["layer"] == "api"),
            "missing {expected_lang} api layer badge in:\n{schema_layers:#?}"
        );
    }

    // 7. `review` / `review --json` after editing AsyncAPI 2.x/3.x operations + external `$ref`
    //    schema: Source category, ZERO false coverage gaps, `[bridge:AsyncAPI↔...]`, and
    //    polyglot blast radius.
    let common_v2 = format!("{common_v1}        currency:\n          type: string\n");
    let asyncapi_v2 = asyncapi_v1
        .replace(
            "      operationId: publishOrderCreated\n",
            "      operationId: publishOrderCreated\n      summary: Emit order created event\n",
        )
        .replace(
            "      operationId: onOrderCreated\n",
            "      operationId: onOrderCreated\n      summary: Consume order created event\n",
        );
    let asyncapi_v3_v2 = asyncapi_v3.replace(
        "    action: send\n",
        "    action: send\n    summary: Emit user signed up event\n",
    );
    sb.write(&[
        ("spec/common.yaml", &common_v2),
        ("spec/asyncapi.yaml", &asyncapi_v2),
        ("spec/users_v3.yaml", &asyncapi_v3_v2),
    ]);

    let (rev_text, _) = sb.ok(&["review"]);
    let rev_json = sb.ok_json(&["review", "--json"]);
    assert_eq!(rev_json["files"]["source"], json!(3), "{rev_text}");
    lacks(&rev_text, "Coverage gap");
    assert!(
        rev_json["untested_symbols"].as_array().unwrap().is_empty(),
        "declarative AsyncAPI specs must emit 0 coverage gaps:\n{rev_text}\n{rev_json:#}"
    );
    for badge in [
        "[bridge:AsyncAPI↔Rust]",
        "[bridge:AsyncAPI↔Python]",
        "[bridge:AsyncAPI↔TypeScript]",
    ] {
        has(&rev_text, badge);
    }
    let blast = rev_json["blast_radius"].as_array().unwrap();
    for dep in [
        "publish_order_created",
        "on_order_created",
        "sendUserSignedup",
    ] {
        assert!(
            blast.iter().any(|b| b["dependent"]["name"] == dep),
            "AsyncAPI blast radius missed {dep}:\n{rev_text}\n{blast:#?}"
        );
    }

    // 8. Deleting `orders.legacy` channel detects deletion and surfaces Python consumer.
    sb.write(&[
        ("spec/common.yaml", common_v1),
        ("spec/users_v3.yaml", asyncapi_v3),
        (
            "spec/asyncapi.yaml",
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
                "    subscribe:\n",
                "      operationId: onOrderCreated\n",
                "      message:\n",
                "        $ref: '#/components/messages/OrderCreated'\n",
                "components:\n",
                "  messages:\n",
                "    OrderCreated:\n",
                "      payload:\n",
                "        $ref: './common.yaml#/components/schemas/OrderPayload'\n",
            ),
        ),
    ]);
    let del_json = sb.ok_json(&["review", "--json"]);
    assert!(
        del_json["changed_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "orders.legacy" && c["status"] == "deleted"),
        "expected deleted orders.legacy channel in:\n{del_json:#}"
    );
    assert!(
        del_json["blast_radius"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["dependent"]["name"] == "on_legacy_order"),
        "blast radius missed Python consumer of deleted channel:\n{del_json:#}"
    );
}

// ============================================================================
// 2. C/C++ Header<->Impl Bridge, Zig Cross-File @import & Rust Macros/Routes
// ============================================================================

#[test]
fn cpp_c_header_impl_bridge_and_zig_cross_file_import_e2e() {
    let sb = Sandbox::new();
    sb.write(&[
        // C++ `.hpp` <-> `.cpp` bridge
        (
            "cpp/order.hpp",
            concat!(
                "#pragma once\n",
                "class OrderService {\n",
                "public:\n",
                "  void create();\n",
                "  void validate();\n",
                "};\n",
            ),
        ),
        (
            "cpp/order.cpp",
            concat!(
                "#include \"order.hpp\"\n\n",
                "void OrderService::validate() {}\n",
                "void OrderService::create() {\n",
                "  this->validate();\n",
                "}\n",
            ),
        ),
        (
            "cpp/main.cpp",
            concat!(
                "#include <memory>\n",
                "#include \"order.hpp\"\n\n",
                "void dispatch_cpp_order() {\n",
                "  std::unique_ptr<OrderService> svc = std::make_unique<OrderService>();\n",
                "  svc->create();\n",
                "}\n",
            ),
        ),
        // C `.h` <-> `.c` bridge + `static` internal-linkage guard
        (
            "c/api.h",
            concat!(
                "#pragma once\n",
                "int compute_tax(int cents);\n",
                "int internal_helper(void);\n",
            ),
        ),
        (
            "c/api.c",
            concat!(
                "#include \"api.h\"\n\n",
                "static int internal_helper(void) { return 7; }\n",
                "int compute_tax(int cents) { return cents + internal_helper(); }\n",
            ),
        ),
        (
            "c/main.c",
            concat!(
                "#include \"api.h\"\n\n",
                "int run_c_billing(void) { return compute_tax(100); }\n",
            ),
        ),
        // Zig cross-file `@import("./orders.zig")`
        (
            "zig/orders.zig",
            concat!(
                "pub const ZigOrder = struct {\n",
                "    pub fn compute_total(self: *const ZigOrder) i32 {\n",
                "        _ = self;\n",
                "        return 42;\n",
                "    }\n",
                "};\n\n",
                "pub fn create_zig_order() i32 {\n",
                "    const o = ZigOrder{};\n",
                "    return o.compute_total();\n",
                "}\n\n",
                "test \"creates order\" {\n",
                "    _ = create_zig_order();\n",
                "}\n",
            ),
        ),
        (
            "zig/main.zig",
            concat!(
                "const orders = @import(\"./orders.zig\");\n\n",
                "pub fn run_zig_orders() i32 {\n",
                "    return orders.create_zig_order();\n",
                "}\n",
            ),
        ),
    ]);

    // 1. C++ seamless path: main.cpp -> order.hpp::OrderService::create ->
    //    order.cpp::OrderService::create -> OrderService::validate.
    let (p_cpp, _) = sb.ok(&["path", "dispatch_cpp_order", "OrderService::validate"]);
    has(&p_cpp, "cpp/main.cpp::dispatch_cpp_order");
    has(&p_cpp, "cpp/order.hpp::OrderService::create");
    has(&p_cpp, "cpp/order.cpp::OrderService::create");
    has(&p_cpp, "OrderService::validate");

    let (q_cpp, _) = sb.ok(&["query", "OrderService::create"]);
    has(&q_cpp, "cpp/order.cpp");
    has(&q_cpp, "dispatch_cpp_order");
    has(&q_cpp, "OrderService::validate");

    // 2. C `.h` <-> `.c` bridge traverses `run_c_billing` -> `api.h::compute_tax` ->
    //    `api.c::compute_tax` -> `api.c::internal_helper`, while `static internal_helper`
    //    never bridges to `c/api.h::internal_helper`.
    let (p_c, _) = sb.ok(&["path", "run_c_billing", "c/api.c::internal_helper"]);
    has(&p_c, "c/main.c::run_c_billing");
    has(&p_c, "c/api.h::compute_tax");
    has(&p_c, "c/api.c::compute_tax");
    has(&p_c, "c/api.c::internal_helper");

    let (q_c_tax, _) = sb.ok(&["query", "compute_tax"]);
    has(&q_c_tax, "c/api.c");
    has(&q_c_tax, "run_c_billing");
    has(&q_c_tax, "internal_helper");

    let (q_static_hdr, _) = sb.ok(&["query", "c/api.h::internal_helper"]);
    lacks(&q_static_hdr, "c/api.c::internal_helper");

    // 3. Zig cross-file `@import("./orders.zig")` resolves `main.zig::run_zig_orders` ->
    //    `orders.zig::create_zig_order` -> `orders.zig::ZigOrder::compute_total`.
    let (q_zig, _) = sb.ok(&["query", "create_zig_order"]);
    has(&q_zig, "zig/orders.zig");
    has(&q_zig, "run_zig_orders");
    has(&q_zig, "ZigOrder::compute_total");
    has(&q_zig, "creates order");

    let (p_zig, _) = sb.ok(&["path", "run_zig_orders", "ZigOrder::compute_total"]);
    has(&p_zig, "zig/main.zig::run_zig_orders");
    has(&p_zig, "zig/orders.zig::create_zig_order");
    has(&p_zig, "zig/orders.zig::ZigOrder::compute_total");
}

#[test]
fn rust_macros_async_spawn_and_axum_actix_rocket_routes_e2e() {
    let sb = Sandbox::new();
    sb.write(&[
        (
            "Cargo.toml",
            "[package]\nname = \"rust_web_macros\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "spec/openapi.yaml",
            concat!(
                "openapi: 3.0.3\n",
                "info:\n",
                "  title: Rust Services API\n",
                "  version: '1.0'\n",
                "paths:\n",
                "  /api/v1/orders/{id}:\n",
                "    get:\n",
                "      operationId: getOrderV1\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
                "  /api/actix/orders:\n",
                "    post:\n",
                "      operationId: createOrderActix\n",
                "      responses:\n",
                "        '201':\n",
                "          description: created\n",
                "  /api/v3/items/{id}:\n",
                "    get:\n",
                "      operationId: getRocketItem\n",
                "      responses:\n",
                "        '200':\n",
                "          description: ok\n",
            ),
        ),
        (
            "src/lib.rs",
            concat!(
                "use std::sync::Arc;\n\n",
                "pub struct Order;\n",
                "pub struct OrderService;\n\n",
                "impl Order {\n",
                "    pub fn process(&self) {}\n",
                "    pub fn audit_id(&self) -> u64 { 42 }\n",
                "}\n\n",
                "impl OrderService {\n",
                "    pub async fn fetch(&self) -> Order { Order }\n",
                "    pub async fn run(&self) {}\n",
                "}\n\n",
                "pub fn count_items() -> usize { 3 }\n\n",
                "pub async fn orchestrate(svc: &OrderService, other: &OrderService) {\n",
                "    let order = tokio::select! {\n",
                "        biased;\n",
                "        res = svc.fetch() => {\n",
                "            res.process();\n",
                "            res\n",
                "        }\n",
                "        _ = other.run() => return,\n",
                "    };\n",
                "    tracing::info!(order_id = %order.audit_id(), count = count_items(), \"processed\");\n",
                "}\n\n",
                "pub fn spawn_worker(svc: Arc<OrderService>) {\n",
                "    let _handle = tokio::spawn(async move {\n",
                "        svc.run().await;\n",
                "    });\n",
                "}\n\n",
                "pub async fn axum_get_order() {}\n",
                "pub fn build_axum_router() {\n",
                "    let orders = Router::new().route(\"/orders/{id}\", get(axum_get_order));\n",
                "    let _app = Router::new().nest(\"/api/v1\", orders);\n",
                "}\n\n",
                "#[post(\"/api/actix/orders\")]\n",
                "pub async fn actix_create_order() {}\n\n",
                "#[get(\"/items/<id>\")]\n",
                "pub fn rocket_get_item() {}\n",
                "pub fn build_rocket_app() {\n",
                "    let _r = rocket::build().mount(\"/api/v3\", routes![rocket_get_item]);\n",
                "}\n",
            ),
        ),
    ]);

    // 1. `tokio::select!` branch & local receiver inference -> `Order::process`.
    let (q_proc, _) = sb.ok(&["query", "Order::process"]);
    has(&q_proc, "orchestrate");
    let (p_select, _) = sb.ok(&["path", "orchestrate", "Order::process"]);
    has(&p_select, "rust_web_macros::orchestrate");
    has(&p_select, "rust_web_macros::Order::process");

    // 2. `tracing::info!` structured fields -> `Order::audit_id` & `count_items`.
    let (q_audit, _) = sb.ok(&["query", "Order::audit_id"]);
    has(&q_audit, "orchestrate");
    let (q_count, _) = sb.ok(&["query", "count_items"]);
    has(&q_count, "orchestrate");

    // 3. `tokio::spawn(async move { svc.run().await })` preserves `Arc<OrderService>` receiver.
    let (q_run, _) = sb.ok(&["query", "OrderService::run"]);
    has(&q_run, "spawn_worker");
    let (p_spawn, _) = sb.ok(&["path", "spawn_worker", "OrderService::run"]);
    has(&p_spawn, "rust_web_macros::spawn_worker");
    has(&p_spawn, "rust_web_macros::OrderService::run");

    // 4. Axum `.nest("/api/v1", ...)`, Actix `#[post(...)]`, and Rocket `.mount("/api/v3", ...)`
    //    all link cleanly to `spec/openapi.yaml`!
    let (q_axum, _) = sb.ok(&["query", "getOrderV1"]);
    has(&q_axum, "spec/openapi.yaml");
    has(&q_axum, "axum_get_order");

    let (p_axum, _) = sb.ok(&["path", "getOrderV1", "axum_get_order"]);
    has(&p_axum, "spec/openapi.yaml::getOrderV1");
    has(&p_axum, "HTTP route");
    has(&p_axum, "rust_web_macros::axum_get_order");

    let (q_actix, _) = sb.ok(&["query", "createOrderActix"]);
    has(&q_actix, "spec/openapi.yaml");
    has(&q_actix, "actix_create_order");

    let (q_rocket, _) = sb.ok(&["query", "getRocketItem"]);
    has(&q_rocket, "spec/openapi.yaml");
    has(&q_rocket, "rocket_get_item");
}

// ============================================================================
// 3. Bazel `BUILD.bazel` Affected Test Selection & Sound Fallbacks E2E
// ============================================================================

#[test]
fn bazel_affected_test_selection_scope_and_sound_fallbacks_e2e() {
    let sb = Sandbox::new();
    let module_bazel = "module(name = \"acme_bazel\", version = \"0.1.0\")\n";
    let helpers_bzl = "def helper_flag():\n    return \"-O2\"\n";
    let lib_build = concat!(
        "cc_library(\n",
        "    name = \"math\",\n",
        "    srcs = [\"math.cc\"],\n",
        "    hdrs = [\"math.h\"],\n",
        "    visibility = [\"//visibility:public\"],\n",
        ")\n\n",
        "cc_test(\n",
        "    name = \"math_test\",\n",
        "    srcs = [\"math_test.cc\"],\n",
        "    deps = [\":math\"],\n",
        ")\n\n",
        "cc_test(\n",
        "    name = \"manual_stress_test\",\n",
        "    srcs = [\"stress_test.cc\"],\n",
        "    deps = [\":math\"],\n",
        "    tags = [\"manual\"],\n",
        ")\n",
    );
    let app_build = concat!(
        "cc_library(\n",
        "    name = \"app\",\n",
        "    srcs = [\"app.cc\"],\n",
        "    deps = [\"//lib:math\"],\n",
        ")\n\n",
        "cc_test(\n",
        "    name = \"app_test\",\n",
        "    srcs = [\"app_test.cc\"],\n",
        "    deps = [\":app\"],\n",
        ")\n\n",
        "cc_test(\n",
        "    name = \"app_other_test\",\n",
        "    srcs = [\"other_test.cc\"],\n",
        ")\n\n",
        "cc_test(\n",
        "    name = \"app_cli_test\",\n",
        "    srcs = [\"cli_test.cc\"],\n",
        ")\n",
    );
    let docs_build = concat!(
        "sh_test(name = \"lint_test\", srcs = [\"lint_test.sh\"])\n",
        "sh_test(name = \"links_test\", srcs = [\"links_test.sh\"])\n",
        "sh_test(name = \"spell_test\", srcs = [\"spell_test.sh\"])\n",
    );
    let math_cc = "int add(int a, int b) { return a + b; }\n";

    sb.write(&[
        ("MODULE.bazel", module_bazel),
        ("tools/BUILD.bazel", ""),
        ("tools/helpers.bzl", helpers_bzl),
        ("lib/BUILD.bazel", lib_build),
        ("lib/math.h", "int add(int a, int b);\n"),
        ("lib/math.cc", math_cc),
        ("lib/math_test.cc", "int main() { return 0; }\n"),
        ("lib/stress_test.cc", "int main() { return 0; }\n"),
        ("app/BUILD.bazel", app_build),
        ("app/app.cc", "int run_app() { return 1; }\n"),
        ("app/app_test.cc", "int main() { return 0; }\n"),
        ("app/other_test.cc", "int main() { return 0; }\n"),
        ("app/cli_test.cc", "int main() { return 0; }\n"),
        ("docs/BUILD.bazel", docs_build),
        ("docs/lint_test.sh", "#!/bin/sh\nexit 0\n"),
        ("docs/links_test.sh", "#!/bin/sh\nexit 0\n"),
        ("docs/spell_test.sh", "#!/bin/sh\nexit 0\n"),
    ]);
    sb.init_git();

    // 1. Edit `lib/math.cc` -> `bazel test //...` selects exact transitive
    //    `//app:app_test` + `//lib:math_test` (2 of 7 = 28%), skipping `//docs:*`,
    //    unrelated `//app:*`, and `tags = ["manual"]`!
    sb.write(&[(
        "lib/math.cc",
        "int add(int a, int b) { return a + b + 1; }\n",
    )]);

    let all_json = sb.ok_json(&[
        "test",
        "--affected",
        "--dry-run",
        "--json",
        "--",
        "bazel",
        "test",
        "//...",
    ]);
    let r = single_runner(&all_json);
    assert_eq!(r["runner"], json!("bazel-test"), "{all_json:#}");
    assert_eq!(r["mode"], json!("subset"), "{all_json:#}");
    assert_eq!(r["selected"], json!(2), "{all_json:#}");
    assert_eq!(
        step_argv(r),
        ["bazel", "test", "//app:app_test", "//lib:math_test"]
    );

    let (all_text, _) = sb.ok(&[
        "test",
        "--affected",
        "--dry-run",
        "--",
        "bazel",
        "test",
        "//...",
    ]);
    has(&all_text, "subset");
    has(&all_text, "//lib:math_test");
    has(&all_text, "//app:app_test");
    lacks(&all_text, "//docs:lint_test");
    lacks(&all_text, "manual_stress_test");

    // 2. Scope `//app/...` strictly excludes `//lib:math_test`!
    let app_json = sb.ok_json(&[
        "test",
        "--affected",
        "--dry-run",
        "--json",
        "--",
        "bazel",
        "test",
        "//app/...",
    ]);
    let r = single_runner(&app_json);
    assert_eq!(r["runner"], json!("bazel-test"), "{app_json:#}");
    assert_eq!(r["mode"], json!("subset"), "{app_json:#}");
    assert_eq!(step_argv(r), ["bazel", "test", "//app:app_test"]);

    // 3. Disjoint scope `//docs/...` reports `nothing` (0 targets to run).
    let docs_json = sb.ok_json(&[
        "test",
        "--affected",
        "--dry-run",
        "--json",
        "--",
        "bazel",
        "test",
        "//docs/...",
    ]);
    let r = single_runner(&docs_json);
    assert_eq!(r["mode"], json!("nothing"), "{docs_json:#}");
    assert!(r["steps"].as_array().unwrap().is_empty(), "{docs_json:#}");

    // 4. Editing `MODULE.bazel` forces honest full-suite fallback with stated reason.
    sb.write(&[
        ("lib/math.cc", math_cc),
        (
            "MODULE.bazel",
            "module(name = \"acme_bazel\", version = \"0.2.0\")\n",
        ),
    ]);
    let mod_fb = sb.ok_json(&[
        "test",
        "--affected",
        "--dry-run",
        "--json",
        "--",
        "bazel",
        "test",
        "//...",
    ]);
    let r = single_runner(&mod_fb);
    assert_eq!(r["mode"], json!("full"), "{mod_fb:#}");
    assert_eq!(step_argv(r), ["bazel", "test", "//..."]);
    assert!(
        !r["reasons"].as_array().unwrap().is_empty(),
        "expected stated fallback reason on MODULE.bazel:\n{mod_fb:#}"
    );

    // 5. Editing `tools/helpers.bzl` (`*.bzl`) forces honest full-suite fallback.
    sb.write(&[
        ("MODULE.bazel", module_bazel),
        (
            "tools/helpers.bzl",
            "def helper_flag():\n    return \"-O3\"\n",
        ),
    ]);
    let bzl_fb = sb.ok_json(&[
        "test",
        "--affected",
        "--dry-run",
        "--json",
        "--",
        "bazel",
        "test",
        "//...",
    ]);
    let r = single_runner(&bzl_fb);
    assert_eq!(r["mode"], json!("full"), "{bzl_fb:#}");
    assert_eq!(step_argv(r), ["bazel", "test", "//..."]);
    assert!(
        !r["reasons"].as_array().unwrap().is_empty(),
        "expected stated fallback reason on *.bzl:\n{bzl_fb:#}"
    );

    // 6. Dynamic `glob(["*.cc"])` in `lib/BUILD.bazel` forces `bazel-dynamic` fallback.
    sb.write(&[
        ("tools/helpers.bzl", helpers_bzl),
        (
            "lib/BUILD.bazel",
            concat!(
                "cc_library(\n",
                "    name = \"math\",\n",
                "    srcs = glob([\"*.cc\"]),\n",
                "    hdrs = [\"math.h\"],\n",
                "    visibility = [\"//visibility:public\"],\n",
                ")\n\n",
                "cc_test(\n",
                "    name = \"math_test\",\n",
                "    srcs = [\"math_test.cc\"],\n",
                "    deps = [\":math\"],\n",
                ")\n",
            ),
        ),
    ]);
    git(&sb.root, &["add", "."]);
    git(&sb.root, &["commit", "-qm", "switch lib to glob"]);
    sb.write(&[(
        "lib/math.cc",
        "int add(int a, int b) { return a + b + 2; }\n",
    )]);

    let glob_fb = sb.ok_json(&[
        "test",
        "--affected",
        "--dry-run",
        "--json",
        "--",
        "bazel",
        "test",
        "//...",
    ]);
    let r = single_runner(&glob_fb);
    assert_eq!(r["mode"], json!("full"), "{glob_fb:#}");
    assert!(
        has_reason_code(r, "bazel-dynamic"),
        "expected bazel-dynamic fallback reason on glob(...):\n{glob_fb:#}"
    );
}

// ============================================================================
// 4. Polyglot `move` (C/C++, Zig, Rust Cross-Crate) & Named-Arg-Safe `rename`
// ============================================================================

#[test]
fn polyglot_move_cpp_zig_and_rust_cross_crate_e2e() {
    // ------------------------------------------------------------------------
    // A. C/C++ `#include` rewriting (preserving `<vector>`, `<string>`, comments)
    // ------------------------------------------------------------------------
    let cpp = Sandbox::new();
    cpp.write(&[
        ("include/types.hpp", "#pragma once\nusing OrderId = int;\n"),
        (
            "include/order.hpp",
            concat!(
                "#pragma once\n",
                "#include <string>\n",
                "#include \"types.hpp\"\n",
                "struct Order { OrderId id; std::string name; };\n",
            ),
        ),
        (
            "include/api.hpp",
            concat!(
                "#pragma once\n",
                "#include \"order.hpp\"\n",
                "// #include \"order.hpp\"\n",
                "inline const char* note() { return \"#include \\\"order.hpp\\\"\"; }\n",
            ),
        ),
        (
            "src/app.cpp",
            concat!(
                "#include <vector>\n",
                "#include <order.hpp>\n",
                "#include \"order.hpp\"\n",
                "#include \"../include/order.hpp\"\n",
                "int main() { return 0; }\n",
            ),
        ),
    ]);

    let cpp_plan = cpp.ok_json(&[
        "move",
        "include/order.hpp",
        "include/billing/order.hpp",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(cpp_plan["dry_run"], json!(true));
    assert_eq!(cpp_plan["import_rewriting"], json!(true));
    let cpp_review = cpp_plan["needs_manual_review"].as_array().unwrap();
    assert!(
        cpp_review
            .iter()
            .any(|r| r["file"] == "src/app.cpp" && r["specifier"] == "<order.hpp>"),
        "expected angle-bracket <order.hpp> in needs_manual_review:\n{cpp_plan:#}"
    );
    assert!(
        !cpp_review
            .iter()
            .any(|r| r["specifier"].as_str().unwrap_or("").contains("vector")),
        "system <vector> must not appear in needs_manual_review:\n{cpp_plan:#}"
    );

    let _ = cpp.ok(&["move", "include/order.hpp", "include/billing/order.hpp"]);
    assert!(!cpp.root.join("include/order.hpp").exists());
    assert_eq!(
        cpp.read("include/billing/order.hpp"),
        concat!(
            "#pragma once\n",
            "#include <string>\n",
            "#include \"../types.hpp\"\n",
            "struct Order { OrderId id; std::string name; };\n",
        )
    );
    assert_eq!(
        cpp.read("include/api.hpp"),
        concat!(
            "#pragma once\n",
            "#include \"billing/order.hpp\"\n",
            "// #include \"order.hpp\"\n",
            "inline const char* note() { return \"#include \\\"order.hpp\\\"\"; }\n",
        )
    );
    assert_eq!(
        cpp.read("src/app.cpp"),
        concat!(
            "#include <vector>\n",
            "#include <order.hpp>\n",
            "#include \"order.hpp\"\n",
            "#include \"../include/billing/order.hpp\"\n",
            "int main() { return 0; }\n",
        )
    );

    // ------------------------------------------------------------------------
    // B. Zig `@import("./math.zig")` rewriting (preserving `@import("std")`)
    // ------------------------------------------------------------------------
    let zig = Sandbox::new();
    zig.write(&[
        ("src/helper.zig", "pub fn one() i32 { return 1; }\n"),
        (
            "src/math.zig",
            concat!(
                "const std = @import(\"std\");\n",
                "const helper = @import(\"./helper.zig\");\n",
                "pub fn add(a: i32) i32 { _ = std; return a + helper.one(); }\n",
            ),
        ),
        (
            "src/main.zig",
            concat!(
                "const std = @import(\"std\");\n",
                "const builtin = @import(\"builtin\");\n",
                "const math = @import(\"./math.zig\");\n",
                "// @import(\"./math.zig\")\n",
                "pub fn run() i32 { _ = std; _ = builtin; return math.add(2); }\n",
            ),
        ),
        (
            "src/sub/worker.zig",
            concat!(
                "const math = @import(\"../math.zig\");\n",
                "pub fn work() i32 { return math.add(3); }\n",
            ),
        ),
        (
            "build.zig",
            concat!(
                "const std = @import(\"std\");\n",
                "pub fn build(b: *std.Build) void {\n",
                "    _ = b.path(\"src/math.zig\");\n",
                "}\n",
            ),
        ),
    ]);

    let zig_plan = zig.ok_json(&[
        "move",
        "src/math.zig",
        "src/core/math.zig",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(zig_plan["import_rewriting"], json!(true));
    let zig_review = zig_plan["needs_manual_review"].as_array().unwrap();
    assert!(
        zig_review
            .iter()
            .any(|r| r["file"] == "build.zig" && r["specifier"] == "src/math.zig"),
        "expected build.zig mention under needs_manual_review:\n{zig_plan:#}"
    );
    assert!(
        !zig_review
            .iter()
            .any(|r| matches!(r["specifier"].as_str(), Some("std" | "builtin"))),
        "std/builtin must never be flagged:\n{zig_plan:#}"
    );

    let _ = zig.ok(&["move", "src/math.zig", "src/core/math.zig"]);
    assert!(!zig.root.join("src/math.zig").exists());
    assert_eq!(
        zig.read("src/core/math.zig"),
        concat!(
            "const std = @import(\"std\");\n",
            "const helper = @import(\"../helper.zig\");\n",
            "pub fn add(a: i32) i32 { _ = std; return a + helper.one(); }\n",
        )
    );
    assert_eq!(
        zig.read("src/main.zig"),
        concat!(
            "const std = @import(\"std\");\n",
            "const builtin = @import(\"builtin\");\n",
            "const math = @import(\"./core/math.zig\");\n",
            "// @import(\"./math.zig\")\n",
            "pub fn run() i32 { _ = std; _ = builtin; return math.add(2); }\n",
        )
    );
    assert_eq!(
        zig.read("src/sub/worker.zig"),
        concat!(
            "const math = @import(\"../core/math.zig\");\n",
            "pub fn work() i32 { return math.add(3); }\n",
        )
    );

    // ------------------------------------------------------------------------
    // C. Rust cross-crate workspace move (`crates/core_lib/src/billing.rs`)
    // ------------------------------------------------------------------------
    let rust = Sandbox::new();
    rust.write(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/core_lib\", \"crates/app\"]\nresolver = \"2\"\n",
        ),
        (
            "crates/core_lib/Cargo.toml",
            "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("crates/core_lib/src/lib.rs", "pub mod billing;\n"),
        (
            "crates/core_lib/src/billing.rs",
            "pub fn total() -> u64 { 100 }\n",
        ),
        (
            "crates/app/Cargo.toml",
            concat!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "[dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
            ),
        ),
        (
            "crates/app/src/main.rs",
            concat!(
                "use core_lib::billing;\n",
                "use core_lib::billing::total;\n",
                "fn main() {\n",
                "    let _ = core_lib::billing::total() + billing::total() + total();\n",
                "}\n",
            ),
        ),
    ]);

    let _ = rust.ok(&[
        "move",
        "crates/core_lib/src/billing.rs",
        "crates/core_lib/src/invoicing.rs",
    ]);
    assert!(!rust.root.join("crates/core_lib/src/billing.rs").exists());
    assert_eq!(
        rust.read("crates/core_lib/src/lib.rs"),
        "pub mod invoicing;\n"
    );
    assert_eq!(
        rust.read("crates/app/src/main.rs"),
        concat!(
            "use core_lib::invoicing;\n",
            "use core_lib::invoicing::total;\n",
            "fn main() {\n",
            "    let _ = core_lib::invoicing::total() + invoicing::total() + total();\n",
            "}\n",
        )
    );
}

#[test]
fn rename_polyglot_named_arg_protection_kotlin_swift_dart_e2e() {
    let sb = Sandbox::new();
    sb.write(&[
        (
            "app.kt",
            concat!(
                "// foo comment\n",
                "val foo = 10\n",
                "class Holder(val foo: Int)\n",
                "fun greet(foo: Int): Int {\n",
                "    return foo * 2\n",
                "}\n",
                "fun run(h: Holder): Int {\n",
                "    val a = greet(foo = foo)\n",
                "    val tag = \"foo\"\n",
                "    val foo = foo + 1\n",
                "    return a + foo + h.foo + tag.length\n",
                "}\n",
            ),
        ),
        (
            "app.swift",
            concat!(
                "// foo comment\n",
                "let foo = 10\n",
                "func greet(foo: Int) -> Int {\n",
                "    return foo * 2\n",
                "}\n",
                "func run() -> Int {\n",
                "    let a = greet(foo: foo)\n",
                "    let pair = (foo: foo, other: 1)\n",
                "    let tag = \"foo\"\n",
                "    let foo = foo + 1\n",
                "    return a + pair.foo + foo + tag.count\n",
                "}\n",
            ),
        ),
        (
            "app.dart",
            concat!(
                "// foo comment\n",
                "final foo = 10;\n",
                "int greet({required int foo}) => foo * 2;\n",
                "int run() {\n",
                "  final a = greet(foo: foo);\n",
                "  final tag = 'foo';\n",
                "  final foo = 99;\n",
                "  return a + foo + tag.length;\n",
                "}\n",
            ),
        ),
    ]);

    // 1. Kotlin `--dry-run` text preview shows exact `before → after` protecting named arg label!
    let (kt_preview, _) = sb.ok(&["rename", "app.kt::foo", "bar", "--dry-run"]);
    has(&kt_preview, "greet(foo = foo)");
    has(&kt_preview, "→");
    has(&kt_preview, "greet(foo = bar)");

    // 2. `--dry-run --json` uses `rename_plan_json` and returns structured `old`/`new`/
    //    `before`/`after` previews and `needs_manual_review` for Kotlin, Swift, and Dart.
    let kt_json = sb.ok_json(&["rename", "app.kt::foo", "bar", "--dry-run", "--json"]);
    assert_eq!(kt_json["dry_run"], json!(true));
    assert_eq!(kt_json["old_name"], json!("foo"));
    assert_eq!(kt_json["new_name"], json!("bar"));
    assert_eq!(kt_json["total_replacements"], json!(3), "{kt_json:#}");
    assert_eq!(kt_json["needs_manual_review"], json!([]), "{kt_json:#}");
    let kt_occs = kt_json["files"][0]["occurrences"].as_array().unwrap();
    assert!(
        kt_occs.iter().any(|o| {
            o["old"] == json!("foo")
                && o["new"] == json!("bar")
                && o["before"]
                    .as_str()
                    .unwrap_or("")
                    .contains("greet(foo = foo)")
                && o["after"]
                    .as_str()
                    .unwrap_or("")
                    .contains("greet(foo = bar)")
        }),
        "expected before/after named-arg preview in rename --dry-run --json:\n{kt_json:#}"
    );

    let swift_json = sb.ok_json(&["rename", "app.swift::foo", "bar", "--dry-run", "--json"]);
    assert_eq!(swift_json["dry_run"], json!(true));
    assert_eq!(swift_json["total_replacements"], json!(4), "{swift_json:#}");

    let dart_json = sb.ok_json(&["rename", "app.dart::foo", "bar", "--dry-run", "--json"]);
    assert_eq!(dart_json["dry_run"], json!(true));
    assert_eq!(dart_json["total_replacements"], json!(2), "{dart_json:#}");

    // 3. Apply `justless rename` for Kotlin, Swift, and Dart and verify named-arg labels,
    //    tuple labels, member fields, parameter/local shadows, comments, and strings stay intact!
    let _ = sb.ok(&["rename", "app.kt::foo", "bar"]);
    assert_eq!(
        sb.read("app.kt"),
        concat!(
            "// foo comment\n",
            "val bar = 10\n",
            "class Holder(val foo: Int)\n",
            "fun greet(foo: Int): Int {\n",
            "    return foo * 2\n",
            "}\n",
            "fun run(h: Holder): Int {\n",
            "    val a = greet(foo = bar)\n",
            "    val tag = \"foo\"\n",
            "    val foo = bar + 1\n",
            "    return a + foo + h.foo + tag.length\n",
            "}\n",
        )
    );

    let _ = sb.ok(&["rename", "app.swift::foo", "bar"]);
    assert_eq!(
        sb.read("app.swift"),
        concat!(
            "// foo comment\n",
            "let bar = 10\n",
            "func greet(foo: Int) -> Int {\n",
            "    return foo * 2\n",
            "}\n",
            "func run() -> Int {\n",
            "    let a = greet(foo: bar)\n",
            "    let pair = (foo: bar, other: 1)\n",
            "    let tag = \"foo\"\n",
            "    let foo = bar + 1\n",
            "    return a + pair.foo + foo + tag.count\n",
            "}\n",
        )
    );

    let _ = sb.ok(&["rename", "app.dart::foo", "bar"]);
    assert_eq!(
        sb.read("app.dart"),
        concat!(
            "// foo comment\n",
            "final bar = 10;\n",
            "int greet({required int foo}) => foo * 2;\n",
            "int run() {\n",
            "  final a = greet(foo: bar);\n",
            "  final tag = 'foo';\n",
            "  final foo = 99;\n",
            "  return a + foo + tag.length;\n",
            "}\n",
        )
    );

    // 4. Cross-file Kotlin rename fails closed cleanly without modifying files;
    //    explicit `--file A.kt --dry-run` permits single-file rename and emits
    //    `needs_manual_review (1):` naming `B.kt`.
    let cross = Sandbox::new();
    let a_orig = "fun helper(x: Int): Int = x + 1\nfun local(): Int = helper(2)\n";
    let b_orig = "fun caller(): Int = helper(3)\n";
    cross.write(&[("A.kt", a_orig), ("B.kt", b_orig)]);
    let fail = cross.run_cli(&["rename", "A.kt::helper", "assist"]);
    assert!(
        !fail.status.success(),
        "cross-file Kotlin rename must fail closed"
    );
    has(&text(&fail.stderr), "cross-file rename");
    has(&text(&fail.stderr), "B.kt");
    assert_eq!(cross.read("A.kt"), a_orig);
    assert_eq!(cross.read("B.kt"), b_orig);

    let (scoped_preview, _) = cross.ok(&[
        "rename",
        "A.kt::helper",
        "assist",
        "--file",
        "A.kt",
        "--dry-run",
    ]);
    has(&scoped_preview, "needs_manual_review (1):");
    has(&scoped_preview, "B.kt");
    let scoped_json = cross.ok_json(&[
        "rename",
        "A.kt::helper",
        "assist",
        "--file",
        "A.kt",
        "--dry-run",
        "--json",
    ]);
    let scoped_review = scoped_json["needs_manual_review"].as_array().unwrap();
    assert_eq!(scoped_review.len(), 1, "{scoped_json:#}");
    assert!(
        scoped_review[0].as_str().unwrap_or("").contains("B.kt"),
        "expected B.kt in rename --dry-run --json needs_manual_review:\n{scoped_json:#}"
    );
    assert_eq!(cross.read("A.kt"), a_orig);
}

// ============================================================================
// 5. Wave 29–31 Failure-First Reports, `exec`, `postroute`, `read_gate`,
//    MCP `--kind`, `stats`/`discover`, `doctor` Lookup & `map --cycles` E2E
// ============================================================================

#[cfg(unix)]
#[test]
fn failure_first_reports_cargo_pretty_go_race_terraform_and_exec_logs_traces_e2e() {
    let sb = Sandbox::new();
    sb.write(&[(".justless.toml", "")]);

    // 1. `justless run -- cargo test` preserves `pretty_assertions` diff and exit 101.
    let mut cargo_out = String::from("\nrunning 20 tests\n");
    for i in 1..=19 {
        cargo_out.push_str(&format!("test suite::case_{i:02} ... ok\n"));
    }
    cargo_out.push_str(concat!(
        "test config::tests::loads_defaults ... FAILED\n\n",
        "failures:\n\n",
        "---- config::tests::loads_defaults stdout ----\n",
        "thread 'config::tests::loads_defaults' panicked at src/config.rs:42:5:\n",
        "assertion failed: `(left == right)`\n\n",
        "Diff < left / right > :\n",
        " Config {\n",
        "     host: \"localhost\",\n",
        "     tls: true,\n",
        "     retries: 3,\n",
        "     pool_size: 16,\n",
        "     region: \"us-east-1\",\n",
        "<    port: 8080,\n",
        ">    port: 9090,\n",
        "     timeout_ms: 5000,\n",
        " }\n\n",
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n\n\n",
        "failures:\n",
        "    config::tests::loads_defaults\n\n",
        "test result: FAILED. 19 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s\n",
    ));
    let cargo_err = "     Running unittests src/lib.rs (target/debug/deps/app-11223344)\n";
    sb.write_split_shim("cargo", "cargo_pretty", &cargo_out, cargo_err, 101);

    let c_run = sb.run_cli(&["run", "--", "cargo", "test"]);
    assert_eq!(c_run.status.code(), Some(101), "{}", text(&c_run.stderr));
    let c_preview = text(&c_run.stdout);
    has(&c_preview, "Diff < left / right > :");
    has(&c_preview, "<    port: 8080,");
    has(&c_preview, ">    port: 9090,");
    has(&c_preview, "[stdout:");
    let c_id = run_id(&c_run);
    let (c_replay, _) = sb.ok(&["log", &c_id, "--stream", "stdout"]);
    assert_eq!(c_replay, cargo_out);

    // 2. `justless run -- go test -race ./...` pins BOTH goroutine locations in DATA RACE.
    let mut go_out = String::new();
    for i in 1..=20 {
        go_out.push_str(&format!("ok  \tgithub.com/acme/svc/pkg{i:02}\t0.015s\n"));
    }
    let go_err = concat!(
        "==================\n",
        "WARNING: DATA RACE\n",
        "Write at 0x00c00018a040 by goroutine 11:\n",
        "  runtime.mapassign_faststr()\n",
        "      /usr/local/go/src/runtime/map_faststr.go:203 +0x0\n",
        "  github.com/acme/svc/cache.(*Store).Put()\n",
        "      /repo/cache/store.go:48 +0x92\n\n",
        "Previous read at 0x00c00018a040 by goroutine 9:\n",
        "  github.com/acme/svc/cache.(*Store).Get()\n",
        "      /repo/cache/store.go:31 +0x54\n",
        "==================\n",
        "Found 1 data race(s)\n",
    );
    sb.write_split_shim("go", "go_race", &go_out, go_err, 66);

    let g_run = sb.run_cli(&["run", "--", "go", "test", "-race", "./..."]);
    assert_eq!(g_run.status.code(), Some(66), "{}", text(&g_run.stderr));
    let g_preview = text(&g_run.stdout);
    has(&g_preview, "WARNING: DATA RACE");
    has(&g_preview, "/repo/cache/store.go:48");
    has(&g_preview, "/repo/cache/store.go:31");
    has(&g_preview, "[stderr:");
    let g_id = run_id(&g_run);
    let (_, g_replay_err) = sb.ok(&["log", &g_id, "--stream", "stderr"]);
    assert_eq!(g_replay_err, go_err);

    // 3. `justless run -- terraform plan` pins destroys (`-`) and replacements (`-/+`)
    //    strictly ahead of updates (`~`) and creates (`+`) and folds refreshes when the
    //    plan exceeds the preview budget.
    let mut tf_out = String::new();
    for i in 0..18 {
        tf_out.push_str(&format!(
            "aws_subnet.priv[{i}]: Refreshing state... [id=subnet-{i:04}]\n"
        ));
    }
    tf_out.push_str("\nTerraform will perform the following actions:\n\n");
    // Emit verbose creates & updates FIRST (pushing total well over 4 KB), then replaces & destroys LAST.
    for i in 0..8 {
        tf_out.push_str(&format!(
            "  # aws_iam_role.worker_{i} will be created\n\
               + resource \"aws_iam_role\" \"worker_{i}\" {{\n\
                   + arn                 = (known after apply)\n\
                   + assume_role_policy  = \"{{\\\"Version\\\":\\\"2012-10-17\\\",\\\"Statement\\\":[{{\\\"Action\\\":\\\"sts:AssumeRole\\\"}}]}}\"\n\
                   + create_date         = (known after apply)\n\
                   + force_detach_policies = false\n\
                   + id                  = (known after apply)\n\
                   + max_session_duration = 3600\n\
                   + name                = \"worker-{i}\"\n\
                   + path                = \"/\"\n\
                   + unique_id           = (known after apply)\n\
                 }}\n\n"
        ));
    }
    tf_out.push_str(concat!(
        "  # aws_security_group.api will be updated in-place\n",
        "  ~ resource \"aws_security_group\" \"api\" {\n",
        "      ~ description = \"old\" -> \"new\"\n",
        "    }\n\n",
        "  # aws_instance.web must be replaced\n",
        "-/+ resource \"aws_instance\" \"web\" {\n",
        "      ~ ami = \"ami-1\" -> \"ami-2\" # forces replacement\n",
        "    }\n\n",
        "  # aws_iam_policy.rules[\"read only\"] will be destroyed\n",
        "  - resource \"aws_iam_policy\" \"rules\" {\n",
        "      - name = \"read only\" -> null\n",
        "    }\n\n",
        "Plan: 9 to add, 1 to change, 2 to destroy.\n",
    ));
    sb.write_fixture_shim("terraform", "tf_plan.out", &tf_out, 0);

    let tf_run = sb.run_cli(&["run", "--", "terraform", "plan"]);
    assert!(tf_run.status.success(), "{}", text(&tf_run.stderr));
    let tf_preview = text(&tf_run.stdout);
    has(&tf_preview, "Refreshed/read 18 resource(s)");
    let pos_destroy = tf_preview
        .find("- aws_iam_policy.rules[\"read only\"] will be destroyed")
        .unwrap_or_else(|| panic!("missing destroy:\n{tf_preview}"));
    let pos_replace = tf_preview
        .find("-/+ aws_instance.web must be replaced")
        .unwrap_or_else(|| panic!("missing replace:\n{tf_preview}"));
    let pos_update = tf_preview
        .find("~ aws_security_group.api will be updated in-place")
        .unwrap_or_else(|| panic!("missing update:\n{tf_preview}"));
    let pos_create = tf_preview
        .find("+ aws_iam_role.worker_0 will be created")
        .unwrap_or_else(|| panic!("missing create:\n{tf_preview}"));
    assert!(
        pos_destroy < pos_replace && pos_replace < pos_update && pos_update < pos_create,
        "terraform plan must pin destroys & replacements ahead of updates & creates:\n{tf_preview}"
    );
    let tf_id = run_id(&tf_run);
    let (tf_replay, _) = sb.ok(&["log", &tf_id, "--stream", "stdout"]);
    assert_eq!(tf_replay, tf_out);

    // 4. `justless exec` folds Rust `tracing` + Python `uvicorn` logs & collapses Swift/ASan traces!
    let secret = format!("{}{}", "ghp_", base62("w30-exec-secret", 36));
    let mut rust_logs = String::new();
    for i in 1..=60 {
        let ss = i % 60;
        rust_logs.push_str(&format!(
            "2026-12-27T10:00:{ss:02}.{i:06}Z  INFO request{{req_id=req-{i:04}}}: orders_svc::http: handled GET /api/orders/{} status=200 latency_ms=1.{i}\n",
            1000 + i
        ));
    }
    rust_logs.push_str(&format!(
        "[2026-12-27T10:01:23Z ERROR orders_svc::db] pool exhausted auth={secret}\n"
    ));
    let rust_log_file = sb.base.join("rust_tracing.log");
    fs::write(&rust_log_file, &rust_logs).unwrap();

    let ex_rust = sb.run_cli(&[
        "exec",
        "--lang",
        "sh",
        "--max-bytes",
        "2048",
        &format!("cat '{}'", rust_log_file.display()),
    ]);
    assert!(ex_rust.status.success(), "{}", text(&ex_rust.stderr));
    let ex_rust_out = text(&ex_rust.stdout);
    assert!(ex_rust_out.len() * 3 < rust_logs.len(), "{ex_rust_out}");
    has(&ex_rust_out, "pool exhausted");
    has(&ex_rust_out, "[stdout:61]");
    has(&ex_rust_out, "[redacted:");
    assert_secret_hidden(&ex_rust_out, &secret, "exec tracing stdout");
    let ex_rust_id = run_id(&ex_rust);
    let (ex_rust_raw, _) = sb.ok(&["log", &ex_rust_id, "--stream", "stdout", "--unredacted"]);
    assert_eq!(ex_rust_raw, rust_logs);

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
    let py_log_file = sb.base.join("uvicorn.log");
    fs::write(&py_log_file, &py_logs).unwrap();

    let ex_py = sb.run_cli(&[
        "exec",
        "--lang",
        "sh",
        "--max-bytes",
        "2048",
        &format!("cat '{}'", py_log_file.display()),
    ]);
    assert!(ex_py.status.success(), "{}", text(&ex_py.stderr));
    let ex_py_out = text(&ex_py.stdout);
    has(&ex_py_out, "500 Internal Server Error");
    has(&ex_py_out, "WORKER TIMEOUT");
    has(&ex_py_out, "×50");
    let ex_py_id = run_id(&ex_py);
    let (ex_py_raw, _) = sb.ok(&["log", &ex_py_id, "--stream", "stdout"]);
    assert_eq!(ex_py_raw, py_logs);

    // Swift crash stacktrace via `justless exec`
    let mut swift_trace = String::new();
    for i in 1..=70 {
        swift_trace.push_str(&format!(
            "boot step {i:03} padding_0123456789abcdef_0123456789\n"
        ));
    }
    swift_trace.push_str(&format!(
        "Fatal error: Unexpectedly found nil while unwrapping an Optional value token={secret}\n\
         Thread 0 Crashed:\n\
         0   libswiftCore.dylib              0x0000000190011223 _assertionFailure(_:_:file:line:flags:) + 264\n\
         1   MyApp                           0x0000000104a2b3c4 OrderService.create(_:) + 124 (OrderService.swift:42)\n"
    ));
    for i in 2..=12 {
        swift_trace.push_str(&format!(
            "{i:<3} SwiftUI                         0x00000001a23456{i:02} ViewGraph.step{i}() + 44\n"
        ));
    }
    swift_trace.push_str("13  MyApp                           0x0000000104a10004 main + 32\n");
    let swift_file = sb.base.join("swift_crash.log");
    fs::write(&swift_file, &swift_trace).unwrap();

    let ex_swift = sb.run_cli(&[
        "exec",
        "--lang",
        "sh",
        "--max-bytes",
        "2048",
        &format!("cat '{}' >&2; exit 1", swift_file.display()),
    ]);
    assert_eq!(ex_swift.status.code(), Some(1));
    let ex_swift_err = text(&ex_swift.stderr);
    has(&ex_swift_err, "Fatal error: Unexpectedly found nil");
    has(&ex_swift_err, "OrderService.swift:42");
    has(&ex_swift_err, "runtime/dependency frames (SwiftUI)");
    assert_secret_hidden(&ex_swift_err, &secret, "exec swift stderr");

    // C/C++ AddressSanitizer stacktrace via `justless exec` (using workspace paths so
    // `orders.cpp` and `main.cpp` are recognized as user frames while `libstdc++` collapses).
    let root_str = sb.root.display().to_string();
    let mut asan_trace = String::new();
    for i in 1..=70 {
        asan_trace.push_str(&format!(
            "warmup step {i:03} padding_0123456789abcdef_0123456789\n"
        ));
    }
    asan_trace.push_str(&format!(
        "==12345==ERROR: AddressSanitizer: heap-use-after-free on address 0x602000000010\n\
         READ of size 8 at 0x602000000010 thread T0\n\
             #0 0x55a123456789 in OrderService::create() {root_str}/src/orders.cpp:42:5\n"
    ));
    for i in 1..=10 {
        asan_trace.push_str(&format!(
            "    #{i} 0x7f8a123450{i:02} in std::__invoke_impl<void> (/usr/lib/x86_64-linux-gnu/libstdc++.so.6+0x123{i:02})\n"
        ));
    }
    asan_trace.push_str(&format!(
        "    #11 0x55a123450001 in main {root_str}/src/main.cpp:18:3\n\
         SUMMARY: AddressSanitizer: heap-use-after-free {root_str}/src/orders.cpp:42:5 in OrderService::create()\n"
    ));
    let asan_file = sb.base.join("asan_crash.log");
    fs::write(&asan_file, &asan_trace).unwrap();

    let ex_asan = sb.run_cli(&[
        "exec",
        "--lang",
        "sh",
        "--max-bytes",
        "2048",
        &format!("cat '{}' >&2; exit 1", asan_file.display()),
    ]);
    assert_eq!(ex_asan.status.code(), Some(1));
    let ex_asan_err = text(&ex_asan.stderr);
    has(
        &ex_asan_err,
        "==12345==ERROR: AddressSanitizer: heap-use-after-free",
    );
    has(&ex_asan_err, &format!("{root_str}/src/orders.cpp:42:5"));
    has(&ex_asan_err, "runtime/dependency frames (libstdc++)");
    has(&ex_asan_err, &format!("{root_str}/src/main.cpp:18:3"));
}

#[test]
fn postroute_read_gate_secret_guard_and_mcp_read_kind_filter_e2e() {
    let sb = Sandbox::new();
    let big_rs: String = (0..320)
        .map(|i| format!("pub fn compute_{i:03}(x: u64) -> u64 {{\n    x + {i}\n}}\n"))
        .collect();
    let openapi = concat!(
        "openapi: 3.0.3\n",
        "info:\n",
        "  title: Orders API\n",
        "  version: '1.0'\n",
        "paths:\n",
        "  /orders/{id}:\n",
        "    get:\n",
        "      operationId: getOrder\n",
        "      responses:\n",
        "        '200':\n",
        "          description: ok\n",
        "components:\n",
        "  schemas:\n",
        "    Order:\n",
        "      type: object\n",
        "      properties:\n",
        "        id:\n",
        "          type: string\n",
    );
    sb.write(&[
        (
            "Cargo.toml",
            "[package]\nname = \"hooks_mcp_parity\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (".justless.toml", "read_outline_lines = 50\n"),
        ("src/big.rs", &big_rs),
        (
            ".env",
            &format!(
                "DATABASE_URL=postgres://user:pass@localhost/db\n{}",
                "LINE=value\n".repeat(120)
            ),
        ),
        ("spec/openapi.yaml", openapi),
    ]);

    // 1. `postroute` (`hook-claude after-bash`): compacts Wave 27 `trivy fs .` output
    //    and leaves machine-readable `trivy fs -f json .` untouched!
    let mut trivy_table = String::from(concat!(
        "2026-12-27T09:00:00Z\tINFO\t[vuln] Vulnerability scanning is enabled\n\n",
        "web/package-lock.json (npm)\n",
        "===========================\n",
        "Total: 14 (UNKNOWN: 0, LOW: 4, MEDIUM: 4, HIGH: 5, CRITICAL: 1)\n\n",
        "┌──────────────────┬────────────────┬──────────┬────────┬───────────────────┬───────────────┬──────────────────────────────────────────────┐\n",
        "│     Library      │ Vulnerability  │ Severity │ Status │ Installed Version │ Fixed Version │                    Title                     │\n",
        "├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤\n",
        "│ axios            │ CVE-2023-45857 │ CRITICAL │ fixed  │ 0.27.2            │ 1.6.0         │ axios: CSRF vulnerability exposing XSRF      │\n",
        "│                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2023-45857   │\n",
    ));
    for i in 0..13 {
        let sev = match i % 3 {
            0 => "HIGH    ",
            1 => "MEDIUM  ",
            _ => "LOW     ",
        };
        trivy_table.push_str(&format!(
            "├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤\n\
             │ pkg-lib-{i:02}       │ CVE-2024-{:05} │ {sev} │ fixed  │ 1.0.{i:<13} │ 1.1.0         │ pkg-lib-{i:02}: vulnerability detail text    │\n\
             │                  │                │          │        │                   │               │ https://avd.aquasec.com/nvd/cve-2024-{:05}   │\n",
            10000 + i,
            10000 + i
        ));
    }
    trivy_table.push_str(
        "└──────────────────┴────────────────┴──────────┴────────┴───────────────────┴───────────────┴──────────────────────────────────────────────┘\n",
    );

    let post_reply = sb.hook_json(
        &["hook-claude", "after-bash"],
        &json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "session_id": "e2e-postroute",
            "cwd": sb.root,
            "tool_input": { "command": "trivy fs ." },
            "tool_response": {
                "stdout": trivy_table,
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "exitCode": 1
            }
        }),
    );
    let compacted = post_reply["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .unwrap_or_else(|| panic!("expected postroute compaction for trivy fs:\n{post_reply:#}"));
    has(compacted, "trivy fs: 14 finding(s)");
    has(compacted, "CVE-2023-45857");
    has(compacted, "[CRITICAL]");
    lacks(compacted, "https://avd.aquasec.com");

    // Machine-readable JSON flag must NOT be replaced by postroute's lint compactor
    // (it keeps the ordinary preview path instead of `trivy fs: N finding(s)`).
    let json_reply = sb.hook_json(
        &["hook-claude", "after-bash"],
        &json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "session_id": "e2e-postroute",
            "cwd": sb.root,
            "tool_input": { "command": "trivy fs -f json ." },
            "tool_response": {
                "stdout": trivy_table,
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "exitCode": 1
            }
        }),
    );
    if let Some(out) = json_reply["hookSpecificOutput"]["updatedToolOutput"]["stdout"].as_str() {
        lacks(out, "trivy fs: 14 finding(s)");
    }

    // Cloud view compaction in `postroute`: `aws s3 ls --recursive` groups shard files.
    let mut s3_out = String::from("                           PRE archive/\n");
    for i in 1..=120 {
        s3_out.push_str(&format!(
            "2026-01-15 10:22:{:02}    {:>9} warehouse/events/part-{i:05}.parquet\n",
            i % 60,
            262_144 + i * 512
        ));
    }
    let s3_reply = sb.hook_json(
        &["hook-claude", "after-bash"],
        &json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "session_id": "e2e-postroute",
            "cwd": sb.root,
            "tool_input": { "command": "aws s3 ls s3://acme-data/ --recursive" },
            "tool_response": {
                "stdout": s3_out,
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "exitCode": 0
            }
        }),
    );
    let s3_compacted = s3_reply["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .unwrap_or_else(|| panic!("expected postroute cloud view for aws s3 ls:\n{s3_reply:#}"));
    has(s3_compacted, "PRE archive/ [stdout:1]");
    has(s3_compacted, "warehouse/events/");
    has(s3_compacted, ".parquet ×120");

    // 2. `read_gate` (`hook-agy before-read` & `hook-cursor before-read`): outlines large
    //    normal source file, allows 1-shot retry, and fails open cleanly on secret path `.env`!
    let agy_big = sb.hook_json(
        &["hook-agy", "before-read"],
        &json!({
            "cwd": sb.root,
            "workspacePaths": [sb.root],
            "conversationId": "conv-w30-gate",
            "stepIdx": 1,
            "toolCall": { "name": "read_file", "args": { "Path": sb.root.join("src/big.rs") } }
        }),
    );
    assert_eq!(agy_big["decision"], json!("deny"), "{agy_big:#}");
    has(
        agy_big["reason"].as_str().unwrap(),
        "Justless outline of src/big.rs",
    );

    let agy_big_retry = sb.hook_json(
        &["hook-agy", "before-read"],
        &json!({
            "cwd": sb.root,
            "workspacePaths": [sb.root],
            "conversationId": "conv-w30-gate",
            "stepIdx": 2,
            "toolCall": { "name": "read_file", "args": { "Path": sb.root.join("src/big.rs") } }
        }),
    );
    assert_eq!(
        agy_big_retry["decision"],
        json!("allow"),
        "{agy_big_retry:#}"
    );

    let agy_env = sb.hook_json(
        &["hook-agy", "before-read"],
        &json!({
            "cwd": sb.root,
            "workspacePaths": [sb.root],
            "conversationId": "conv-w30-env",
            "stepIdx": 1,
            "toolCall": { "name": "read_file", "args": { "Path": sb.root.join(".env") } }
        }),
    );
    assert_eq!(
        agy_env["decision"],
        json!("allow"),
        "agy read_gate must fail open on secret path .env:\n{agy_env:#}"
    );

    let cursor_env = sb.hook_json(
        &["hook-cursor", "before-read"],
        &json!({
            "hook_event_name": "beforeReadFile",
            "conversation_id": "cur-w30-env",
            "workspace_roots": [sb.root],
            "file_path": sb.root.join(".env")
        }),
    );
    assert_ne!(
        cursor_env["permission"],
        json!("deny"),
        "cursor read_gate must fail open on secret path .env:\n{cursor_env:#}"
    );

    // 3. MCP server: `read` tool advertises `kind`, filters OpenAPI by `operation|schema`,
    //    and rejects flag injection cleanly!
    let mut mcp_cmd = sb.cmd(&["mcp"]);
    let (_, replies) = mcp_session(
        &mut mcp_cmd,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"e2e","version":"1"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read","arguments":{"file":"spec/openapi.yaml","outline":true,"kind":"operation|schema"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read","arguments":{"file":"spec/openapi.yaml","kind":"--unredacted"}}}).to_string(),
        ],
    );
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let read_tool = tools.iter().find(|t| t["name"] == "read").unwrap();
    assert_eq!(
        read_tool["inputSchema"]["properties"]["kind"]["type"],
        json!("string")
    );
    let read_text = replies[2]["result"]["content"][0]["text"].as_str().unwrap();
    has(read_text, "getOrder");
    has(read_text, "Order");
    assert_eq!(
        replies[3]["result"]["isError"],
        json!(true),
        "MCP read must reject flag injection in kind:\n{:#}",
        replies[3]
    );
}

#[cfg(unix)]
#[test]
fn stats_view_buckets_discover_plan_privacy_doctor_lookup_and_cycles_e2e() {
    let sb = Sandbox::new();
    sb.write(&[
        (
            "Cargo.toml",
            concat!(
                "[workspace]\n",
                "members = [\"crates/core_pkg\", \"crates/proxy_pkg\"]\n",
                "resolver = \"2\"\n",
            ),
        ),
        (
            "crates/core_pkg/Cargo.toml",
            "[package]\nname = \"core_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/core_pkg/src/lib.rs",
            "pub fn billing_invoice_total(cents: u64) -> u64 { cents * 2 }\n",
        ),
        (
            "crates/proxy_pkg/Cargo.toml",
            concat!(
                "[package]\nname = \"proxy_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "[dependencies]\ncore_pkg = { path = \"../core_pkg\" }\n",
            ),
        ),
        (
            "crates/proxy_pkg/src/lib.rs",
            "pub fn proxy_charge(c: u64) -> u64 { core_pkg::billing_invoice_total(c) }\n",
        ),
    ]);

    let doctor_json = || -> Value {
        let out = sb.run_cli(&["doctor", "--json"]);
        assert!(
            matches!(out.status.code(), Some(0 | 1)),
            "doctor --json unexpected exit {:?}: {}",
            out.status.code(),
            text(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. Fresh `doctor --json`: `rules_version: "8"`, lookup absent, strictly read-only!
    let fresh = doctor_json();
    assert_eq!(fresh["rules_version"], json!("8"), "{fresh:#}");
    assert_eq!(fresh["state"]["lookup_bytes"], Value::Null);
    assert_eq!(fresh["state"]["lookup_stale"], json!(false));
    assert_eq!(fresh["state"]["lookup_corrupt"], json!(false));
    assert!(
        !sb.root.join(".justless").exists(),
        "doctor --json must stay strictly read-only on a fresh workspace"
    );

    // 2. Build `.justless/lookup/` via `justless lookup`, then inspect healthy/stale/corrupt
    //    strictly read-only through `doctor --json`.
    let (lkp, _) = sb.ok(&["lookup", "billing_invoice_total"]);
    has(&lkp, "crates/core_pkg/src/lib.rs");
    let manifest_path = sb.root.join(".justless/lookup/manifest.bin");
    assert!(
        manifest_path.is_file(),
        "expected .justless/lookup/manifest.bin"
    );

    let healthy = doctor_json();
    assert!(healthy["state"]["lookup_bytes"].as_u64().unwrap() > 0);
    assert_eq!(
        healthy["state"]["lookup_version"],
        healthy["state"]["expected_lookup_version"]
    );
    assert_eq!(healthy["state"]["lookup_stale"], json!(false));
    assert_eq!(healthy["state"]["lookup_corrupt"], json!(false));

    let original_manifest = fs::read(&manifest_path).unwrap();
    let mut stale_manifest = original_manifest.clone();
    let cur_ver = u32::from_le_bytes(stale_manifest[4..8].try_into().unwrap());
    stale_manifest[4..8].copy_from_slice(&cur_ver.wrapping_sub(1).to_le_bytes());
    fs::write(&manifest_path, &stale_manifest).unwrap();
    let stale = doctor_json();
    assert_eq!(stale["state"]["lookup_stale"], json!(true), "{stale:#}");
    assert_eq!(stale["state"]["lookup_corrupt"], json!(false), "{stale:#}");
    assert_eq!(
        fs::read(&manifest_path).unwrap(),
        stale_manifest,
        "doctor must not mutate stale lookup manifest"
    );

    let corrupt_manifest = b"BAD_LOOKUP_MANIFEST".to_vec();
    fs::write(&manifest_path, &corrupt_manifest).unwrap();
    let corrupt = doctor_json();
    assert_eq!(
        corrupt["state"]["lookup_corrupt"],
        json!(true),
        "{corrupt:#}"
    );
    assert_eq!(
        fs::read(&manifest_path).unwrap(),
        corrupt_manifest,
        "doctor must not mutate corrupt lookup manifest"
    );
    fs::write(&manifest_path, &original_manifest).unwrap();

    // 3. `map --cycles`: proxy-like multi-crate workspace stays `Import cycles: none`.
    let (cycles, _) = sb.ok(&["map", "--cycles"]);
    assert_eq!(cycles, "Import cycles: none\n");
    let cycles_json = sb.ok_json(&["map", "--cycles", "--json"]);
    assert_eq!(cycles_json["scc_count"], json!(0));

    // 4. `stats --json` reports refined view buckets (`tests`, `plan`, `lint`, `exec`).
    let mut cargo_pass = String::from("\nrunning 40 tests\n");
    for i in 1..=40 {
        cargo_pass.push_str(&format!("test mod_a::case_{i:02} ... ok\n"));
    }
    cargo_pass.push_str("\ntest result: ok. 40 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.12s\n");
    sb.write_fixture_shim("cargo", "stats_cargo.out", &cargo_pass, 0);
    let _ = sb.ok(&["run", "--", "cargo", "test"]);

    let mut tf_plan = String::new();
    for i in 0..25 {
        tf_plan.push_str(&format!(
            "aws_subnet.priv[{i}]: Refreshing state... [id=subnet-{i:04}]\n"
        ));
    }
    tf_plan.push_str("\nTerraform will perform the following actions:\n\n");
    for i in 0..10 {
        tf_plan.push_str(&format!(
            "  # aws_iam_role.worker_{i} will be created\n\
               + resource \"aws_iam_role\" \"worker_{i}\" {{\n\
                   + arn                 = (known after apply)\n\
                   + assume_role_policy  = \"{{\\\"Version\\\":\\\"2012-10-17\\\",\\\"Statement\\\":[{{\\\"Action\\\":\\\"sts:AssumeRole\\\"}}]}}\"\n\
                   + create_date         = (known after apply)\n\
                   + max_session_duration = 3600\n\
                   + name                = \"worker-{i}\"\n\
                   + path                = \"/\"\n\
                   + unique_id           = (known after apply)\n\
                 }}\n\n"
        ));
    }
    tf_plan.push_str("Plan: 10 to add, 0 to change, 0 to destroy.\n");
    sb.write_fixture_shim("terraform", "stats_tf.out", &tf_plan, 0);
    let _ = sb.ok(&["run", "--", "terraform", "plan"]);

    let mut oxlint_out = String::new();
    for i in 1..=12 {
        oxlint_out.push_str(&format!(
            "  × typescript-eslint(no-explicit-any): Unexpected `any`.\n\
                ╭─[src/f{i}.ts:10:5]\n\
             10 │ export const x{i}: any = {i};\n\
                ╰────\n\n"
        ));
    }
    oxlint_out.push_str("Found 0 warnings and 12 errors.\n");
    sb.write_fixture_shim("oxlint", "stats_oxlint.out", &oxlint_out, 1);
    let ox = sb.run_cli(&["run", "--", "oxlint", "src"]);
    assert_eq!(ox.status.code(), Some(1));

    let _ = sb.ok(&["exec", "--lang", "sh", "echo hello-from-exec"]);

    let stats = sb.ok_json(&["stats", "--json"]);
    let view_kinds: Vec<&str> = stats["views"]
        .as_array()
        .expect("stats --json views array")
        .iter()
        .filter_map(|v| v["kind"].as_str())
        .collect();
    for expected in ["tests", "plan", "lint", "exec"] {
        assert!(
            view_kinds.contains(&expected),
            "expected refined view bucket {expected:?} in stats --json:\n{stats:#}"
        );
    }

    // 5. `discover --plan` & `--plan --json`: actionable suggestions with token estimates
    //    and ZERO leakage of arguments, secrets, or command output!
    let secret_tok = format!("{}{}", "ghp_", base62("discover-secret", 36));
    let slug: String = sb
        .root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let claude_dir = sb.base.join("home/.claude/projects").join(slug);
    fs::create_dir_all(&claude_dir).unwrap();
    let big_output = format!("SECRET_OUTPUT_DO_NOT_LEAK {secret_tok}\n").repeat(200);
    // Under Claude's 4 KB post-run clip threshold so `syft` lands in `NotSupported`
    // (`unsupported_opportunities`) and receives actionable `filters eject` / `route_commands` hints.
    let mid_output = format!("SECRET_OUTPUT_DO_NOT_LEAK {secret_tok}\n").repeat(30);
    let entries = [
        (
            "c1",
            format!("bazel test //private/billing/... --token-secret={secret_tok}"),
            &big_output,
        ),
        (
            "c2",
            format!("syft /private/client/app --auth={secret_tok}"),
            &mid_output,
        ),
        (
            "c3",
            format!("ssh prod-host cat /etc/secret {secret_tok}"),
            &big_output,
        ),
    ];
    let mut lines = Vec::new();
    for (id, cmd, out) in &entries {
        lines.push(
            json!({
                "type": "assistant",
                "cwd": sb.root,
                "timestamp": "2099-01-01T00:00:00Z",
                "message": {"content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {"command": cmd}}]}
            })
            .to_string(),
        );
        lines.push(
            json!({
                "type": "user",
                "cwd": sb.root,
                "timestamp": "2099-01-01T00:00:01Z",
                "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": out}]}
            })
            .to_string(),
        );
    }
    fs::write(claude_dir.join("session1.jsonl"), lines.join("\n")).unwrap();

    let (plan_text, _) = sb.ok(&["discover", "--plan"]);
    let plan_json = sb.ok_json(&["discover", "--plan", "--json"]);
    let plan_json_str = serde_json::to_string_pretty(&plan_json).unwrap();

    has(&plan_text, "bazel test");
    has(&plan_text, "tokens est.");
    has(&plan_text, "filters eject -- syft");
    lacks(&plan_text, "filters eject -- ssh");
    lacks(&plan_text, "add \"ssh\" to route_commands");

    for forbidden in [
        secret_tok.as_str(),
        "private/billing",
        "private/client/app",
        "prod-host",
        "/etc/secret",
        "--token-secret",
        "SECRET_OUTPUT_DO_NOT_LEAK",
    ] {
        lacks(&plan_text, forbidden);
        lacks(&plan_json_str, forbidden);
    }
}
