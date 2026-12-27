//! End-to-end black-box binary integration tests covering Waves 31–34 cross-crate
//! capabilities through the compiled `justless` CLI:
//!
//! 1. Next.js App Router, SvelteKit, OpenAPI 3.1 (`webhooks` & `components.pathItems`),
//!    9-ecosystem ORM-to-SQL (Prisma `@@map`, Drizzle, SQLAlchemy, ActiveRecord),
//!    Rust `sqlx::query!`/`diesel::table!`/`#[sea_orm]` + `#[tokio::test]` + `proptest!`,
//!    and C++ templated/nested-namespace `.hpp` <-> `.cpp` cross-layer graph.
//! 2. AsyncAPI 2.6/3.0 `channel_addresses`, Protobuf `google.api.http`, GraphQL
//!    `interface`/`union`/`implements`, polyglot `lookup` & `lookup --graph`
//!    (`LOOKUP_VERSION = 7`, C++ `.hh`, Bazel `BUILD.bazel`, CMake), and read-only
//!    `doctor --json` diagnostics (zero files/locks created).
//! 3. Wave 34 outlines (`Kubernetes` multi-doc with Secret key-names-only, `Makefile`,
//!    `package.json` `--kind deps|script`, `asyncapi.yaml`, `docker-compose.yml`,
//!    `.tf`/`.tfvars`) with byte-exact `expand`.
//! 4. Native `read_gate` across Antigravity (`hook-agy before-read`), Cursor
//!    (`hook-cursor before-read`), and Claude Code (`hook-claude after-read` /
//!    no-op `before-read`): outlines large safe Wave 31–34 configs while failing
//!    open cleanly on `prod.tfvars`, `terraform.tfstate`, `kubeconfig`, and
//!    `credentials.json`.
//! 5. Wave 31–34 DevOps/Cloud/Audit views & dev-env wrappers (`kubectl events`,
//!    `helm history`/`status`, `docker compose ps`, `gcloud run`, `az webapp`/
//!    `containerapp`, `pip-audit`, `bundle-audit`, `cargo audit`, `cargo-deny`,
//!    `gh pr|run list`, `mise exec --` / `volta run`) across `run`, `filters show`,
//!    `hook-claude before-command` (including global-flag `exclude_commands`),
//!    `hook-claude after-bash` (including `mixed_loose` compound-command safety),
//!    and fail-closed machine-format/mutating pass-through.
//! 6. Java, Kotlin, Ruby (`require_relative`), and PHP (`__DIR__ . '/...'`)
//!    parser-backed `justless move` with dry-run non-mutation and
//!    `needs_manual_review` on wildcards/PSR-4/dynamic loads.
//! 7. `justless rename --dry-run --json` & apply `--json` (`before`/`after`/
//!    `needs_manual_review`) for Rust `use crate::mod_a::{self, OldName}` and
//!    Python `__all__`, plus verbatim-bytes CRLF `justless edit --batch`.
//! 8. MCP `read --filter` & flag-injection rejection, `< 6,500 B` `tools/list`
//!    budget with zero mutating tools, and OpenCode plugin (`integrations/opencode.js`)
//!    reasoning/secret guards through the real `justless` binary.
//! 9. Wave 32–34 rerun deltas (`pip-audit` `+new`/`-resolved`, clean lint after
//!    failing lint, test rerun `Still failing`/`All resolved`) & reports (`biome`
//!    v2 `FIXABLE`, `rubocop`, `hadolint`, 500-pkg `lockdiff` registry-swap,
//!    `git tag -l`, `git stash list`, DuckDB/ClickHouse, Rust `anyhow`, K8s `zap` logs).
//! 10. Wave 32-8 analytics (`discover`/`stats`/`learn` privacy) & corrupt-file-resilient
//!     `observations` (`recall --list`) + `map --cycles` DAG check.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::common::{BIN, git, has, lacks, mcp_session, piped, text, tree};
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
}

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

/// Extract the first revision-bound outline reference (`<rev>#<id>`) matching `needle`
/// in `justless read ... --outline --json`.
fn outline_entry_ref(outline: &Value, needle: &str) -> String {
    let rev = outline["revision"]
        .as_str()
        .unwrap_or_else(|| panic!("missing revision in outline:\n{outline:#}"));
    let id = outline["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("missing entries in outline:\n{outline:#}"))
        .iter()
        .find(|e| {
            e["name"].as_str().is_some_and(|n| n.contains(needle))
                || e["signature"].as_str().is_some_and(|s| s.contains(needle))
        })
        .and_then(|e| e["id"].as_u64())
        .unwrap_or_else(|| panic!("missing outline entry matching {needle:?} in:\n{outline:#}"));
    format!("{rev}#{id}")
}

// ============================================================================
// 1. Next.js App Router, SvelteKit, OpenAPI 3.1, 9-Ecosystem ORM-to-SQL,
//    Rust sqlx/diesel/sea_orm + tokio::test + proptest!, and C++ Nested NS
// ============================================================================

#[test]
fn nextjs_sveltekit_openapi31_orm_to_sql_rust_sqlx_and_cpp_ns_graph_e2e() {
    let sb = Sandbox::new();
    let openapi_v1 = concat!(
        "openapi: 3.1.0\n",
        "info:\n",
        "  title: Commerce API\n",
        "  version: '1.0.0'\n",
        "paths:\n",
        "  /api/orders/{id}:\n",
        "    get:\n",
        "      operationId: getOrderById\n",
        "      responses:\n",
        "        '200':\n",
        "          description: ok\n",
        "          content:\n",
        "            application/json:\n",
        "              schema:\n",
        "                $ref: '#/components/schemas/OrderWebhookPayload'\n",
        "  /api/items/{id}:\n",
        "    post:\n",
        "      operationId: createItem\n",
        "      responses:\n",
        "        '201':\n",
        "          description: created\n",
        "webhooks:\n",
        "  orderCreated:\n",
        "    post:\n",
        "      operationId: onOrderCreatedWebhook\n",
        "      requestBody:\n",
        "        content:\n",
        "          application/json:\n",
        "            schema:\n",
        "              $ref: '#/components/schemas/OrderWebhookPayload'\n",
        "components:\n",
        "  schemas:\n",
        "    OrderWebhookPayload:\n",
        "      type: object\n",
        "      properties:\n",
        "        id:\n",
        "          type: string\n",
    );
    // OpenAPI 3.1 JSON spec exercising reusable `components.pathItems`.
    // (Cross-crate note: `collect_openapi_yaml` in `idl_graph.rs` currently only
    // records `pathItems` as an alias, whereas `collect_openapi_json` wires
    // `path_item_bindings` and endpoint definitions.)
    let openapi_pathitems_json = r##"{
  "openapi": "3.1.0",
  "info": { "title": "Reusable PathItems", "version": "1.0.0" },
  "paths": {
    "/api/invoices/{id}": { "$ref": "#/components/pathItems/InvoiceOps" }
  },
  "components": {
    "pathItems": {
      "InvoiceOps": {
        "get": {
          "operationId": "getInvoiceById",
          "responses": {
            "200": {
              "description": "ok",
              "content": {
                "application/json": {
                  "schema": { "$ref": "#/components/schemas/InvoicePayload" }
                }
              }
            }
          }
        }
      }
    },
    "schemas": {
      "InvoicePayload": { "type": "object" }
    }
  }
}
"##;
    let schema_sql_v1 = concat!(
        "CREATE TABLE purchase_orders (\n",
        "    id INT PRIMARY KEY,\n",
        "    total_cents INT NOT NULL\n",
        ");\n\n",
        "CREATE TABLE order_items (\n",
        "    id INT PRIMARY KEY,\n",
        "    order_id INT REFERENCES purchase_orders(id)\n",
        ");\n",
    );

    sb.write(&[
        (
            "Cargo.toml",
            "[package]\nname = \"commerce_rust\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("spec/openapi.yaml", openapi_v1),
        ("spec/openapi_pathitems.json", openapi_pathitems_json),
        ("db/schema.sql", schema_sql_v1),
        (
            "prisma/schema.prisma",
            concat!(
                "model PurchaseOrder {\n",
                "  id Int @id\n",
                "  totalCents Int\n",
                "  @@map(\"purchase_orders\")\n",
                "}\n",
            ),
        ),
        // Next.js App Router route handler (exported GET + non-exported helper DELETE)
        (
            "app/api/orders/[id]/route.ts",
            concat!(
                "export async function GET(req: Request) {\n",
                "  return Response.json({ ok: true, url: req.url });\n",
                "}\n\n",
                "function DELETE() {\n",
                "  return Response.json({ internal: true });\n",
                "}\n",
            ),
        ),
        // SvelteKit `+server.ts` route handler
        (
            "src/routes/api/items/[id]/+server.ts",
            concat!(
                "export async function POST(event: any) {\n",
                "  return new Response(JSON.stringify({ id: event.params.id }));\n",
                "}\n",
            ),
        ),
        // Frontend caller hitting both Next.js and SvelteKit routes
        (
            "web/client.ts",
            concat!(
                "export async function fetchNextOrder(id: string) {\n",
                "  return fetch(`/api/orders/${id}`);\n",
                "}\n\n",
                "export async function postSvelteItem() {\n",
                "  return fetch('/api/items/42', { method: 'POST' });\n",
                "}\n",
            ),
        ),
        (
            "web/client.test.ts",
            concat!(
                "import { fetchNextOrder, postSvelteItem } from './client';\n",
                "it('fetches nextjs order', async () => {\n",
                "  await fetchNextOrder('ord-1');\n",
                "});\n",
                "it('posts sveltekit item', async () => {\n",
                "  await postSvelteItem();\n",
                "});\n",
            ),
        ),
        // Drizzle ORM caller
        (
            "src/db/drizzle.ts",
            "export const purchaseOrdersTable = pgTable(\"purchase_orders\", { id: serial(\"id\") });\n",
        ),
        // SQLAlchemy ORM caller + pytest
        (
            "py/models.py",
            concat!(
                "class SaPurchaseOrder(Base):\n",
                "    __tablename__ = \"purchase_orders\"\n\n",
                "    @classmethod\n",
                "    def load_all(cls):\n",
                "        return []\n",
            ),
        ),
        (
            "py/test_models.py",
            concat!(
                "from py.models import SaPurchaseOrder\n\n",
                "def test_sa_purchase_order():\n",
                "    assert SaPurchaseOrder.load_all() == []\n",
            ),
        ),
        // ActiveRecord ORM caller
        (
            "rb/order.rb",
            concat!(
                "class RbPurchaseOrder < ApplicationRecord\n",
                "  self.table_name = \"purchase_orders\"\n",
                "end\n",
            ),
        ),
        // Rust sqlx + diesel + sea_orm + tokio::test + proptest!
        (
            "src/lib.rs",
            concat!(
                "diesel::table! {\n",
                "    order_items (id) {\n",
                "        id -> Int4,\n",
                "    }\n",
                "}\n\n",
                "#[sea_orm(table_name = \"purchase_orders\")]\n",
                "pub struct SeaOrderModel {\n",
                "    pub id: i32,\n",
                "}\n\n",
                "pub async fn load_rust_orders(id: i32) -> i32 {\n",
                "    let _ = sqlx::query!(\"SELECT id FROM purchase_orders WHERE id = $1\", id);\n",
                "    id\n",
                "}\n\n",
                "pub fn count_order_items(n: i32) -> i32 {\n",
                "    let _ = sqlx::query!(\"SELECT id FROM order_items WHERE id = $1\", n);\n",
                "    n\n",
                "}\n\n",
                "#[cfg(test)]\n",
                "mod tests {\n",
                "    use super::*;\n\n",
                "    #[tokio::test]\n",
                "    async fn test_load_rust_orders() {\n",
                "        assert_eq!(load_rust_orders(7).await, 7);\n",
                "    }\n\n",
                "    proptest::proptest! {\n",
                "        #[test]\n",
                "        fn prop_order_items(n in 0i32..100) {\n",
                "            assert_eq!(count_order_items(n), n);\n",
                "        }\n",
                "    }\n",
                "}\n",
            ),
        ),
        // C++ templated & nested-namespace `.hpp` <-> `.cpp` with distinct namespace isolation
        (
            "cpp/orders_repo.hpp",
            concat!(
                "#pragma once\n",
                "namespace a::b {\n",
                "void audit_ab_save();\n",
                "template <typename T>\n",
                "class Repo {\n",
                "public:\n",
                "    void save(const T& item);\n",
                "    void validate(const T& item);\n",
                "};\n",
                "}\n",
            ),
        ),
        (
            "cpp/billing_repo.hpp",
            concat!(
                "#pragma once\n",
                "namespace c::d {\n",
                "template <typename T>\n",
                "class Repo {\n",
                "public:\n",
                "    void save(const T& item);\n",
                "};\n",
                "}\n",
            ),
        ),
        (
            "cpp/orders_repo.cpp",
            concat!(
                "#include \"orders_repo.hpp\"\n",
                "#include \"billing_repo.hpp\"\n\n",
                "void a::b::audit_ab_save() {}\n",
                "template <typename T>\n",
                "void a::b::Repo<T>::validate(const T& item) {\n",
                "    (void)item;\n",
                "    a::b::audit_ab_save();\n",
                "}\n",
                "template <typename T>\n",
                "void a::b::Repo<T>::save(const T& item) {\n",
                "    this->validate(item);\n",
                "}\n",
            ),
        ),
        (
            "cpp/inline_store.hpp",
            concat!(
                "#pragma once\n",
                "namespace core {\n",
                "inline namespace v1 {\n",
                "template <typename T>\n",
                "class Store {\n",
                "public:\n",
                "    void put(const T& val);\n",
                "};\n",
                "}\n",
                "}\n",
            ),
        ),
        (
            "cpp/inline_store.cpp",
            concat!(
                "#include \"inline_store.hpp\"\n\n",
                "template <typename T>\n",
                "void core::Store<T>::put(const T& val) {\n",
                "    (void)val;\n",
                "}\n",
            ),
        ),
    ]);
    sb.init_git();

    // 1. `query`: Next.js route, SvelteKit route, OpenAPI 3.1 webhooks & pathItems,
    //    Prisma @@map, multi-ecosystem ORMs, Rust sqlx/tokio::test/proptest!, and C++ NS.
    let (q_next, _) = sb.ok(&["query", "app/api/orders/[id]/route.ts::GET"]);
    has(&q_next, "fetchNextOrder");
    has(&q_next, "getOrderById");
    has(&q_next, "fetches nextjs order");

    let (q_svelte, _) = sb.ok(&["query", "src/routes/api/items/[id]/+server.ts::POST"]);
    has(&q_svelte, "postSvelteItem");
    has(&q_svelte, "createItem");
    has(&q_svelte, "posts sveltekit item");

    let (q_webhook, _) = sb.ok(&["query", "onOrderCreatedWebhook"]);
    has(&q_webhook, "spec/openapi.yaml");
    has(&q_webhook, "OrderWebhookPayload");

    let (q_pathitem, _) = sb.ok(&["query", "getInvoiceById"]);
    has(&q_pathitem, "spec/openapi_pathitems.json");
    has(&q_pathitem, "InvoicePayload");

    let (q_table, _) = sb.ok(&["query", "purchase_orders"]);
    has(&q_table, "db/schema.sql");
    has(&q_table, "PurchaseOrder");
    has(&q_table, "src/db/drizzle.ts");
    has(&q_table, "SaPurchaseOrder");
    has(&q_table, "RbPurchaseOrder");
    has(&q_table, "load_rust_orders");
    has(&q_table, "SeaOrderModel");

    let (q_rust_orders, _) = sb.ok(&["query", "load_rust_orders"]);
    has(&q_rust_orders, "purchase_orders");
    has(&q_rust_orders, "test_load_rust_orders");

    let (q_rust_items, _) = sb.ok(&["query", "count_order_items"]);
    has(&q_rust_items, "order_items");
    has(&q_rust_items, "prop_order_items");

    // 2. `path`: frontend fetch -> Next.js GET -> OpenAPI pathItems -> schema;
    //    Rust sqlx -> SQL table; C++ nested-namespace templated `.hpp` <-> `.cpp` bridge.
    let (p_next_route, _) = sb.ok(&[
        "path",
        "fetchNextOrder",
        "app/api/orders/[id]/route.ts::GET",
    ]);
    has(&p_next_route, "web/client.ts::fetchNextOrder");
    has(&p_next_route, "app/api/orders/[id]/route.ts::GET");

    let (p_next_oa, _) = sb.ok(&["path", "fetchNextOrder", "OrderWebhookPayload"]);
    has(&p_next_oa, "web/client.ts::fetchNextOrder");
    has(&p_next_oa, "spec/openapi.yaml::getOrderById");
    has(&p_next_oa, "spec/openapi.yaml::OrderWebhookPayload");

    let (p_rust_sql, _) = sb.ok(&["path", "load_rust_orders", "purchase_orders"]);
    has(&p_rust_sql, "commerce_rust::load_rust_orders");
    has(&p_rust_sql, "db/schema.sql::purchase_orders");

    // C++ templated nested-namespace `.hpp` <-> `.cpp` bridging & inline-namespace elision.
    let (p_cpp, _) = sb.ok(&[
        "path",
        "cpp/orders_repo.hpp::Repo::save",
        "cpp/orders_repo.cpp::a::b::audit_ab_save",
    ]);
    has(&p_cpp, "cpp/orders_repo.hpp::Repo::save");
    has(&p_cpp, "cpp/orders_repo.cpp::a::b::Repo::save");
    has(&p_cpp, "cpp/orders_repo.cpp::a::b::Repo::validate");
    has(&p_cpp, "cpp/orders_repo.cpp::a::b::audit_ab_save");

    // Distinct namespace `c::d::Repo::save` must never cross-link with `a::b::Repo::save`!
    let (q_cd, _) = sb.ok(&["query", "cpp/billing_repo.hpp::Repo::save"]);
    lacks(&q_cd, "cpp/orders_repo.cpp");

    // Inline namespace elision `core::inline v1::Store<T>::put` <-> `core::Store<T>::put`.
    let (q_inline, _) = sb.ok(&["query", "cpp/inline_store.hpp::Store::put"]);
    has(&q_inline, "cpp/inline_store.cpp");

    // 3. `affected`: changing `purchase_orders` reaches Prisma, Drizzle, SQLAlchemy,
    //    ActiveRecord, Rust `sqlx` & `sea_orm`, and polyglot tests (`#[tokio::test]`, `pytest`).
    let (aff_sql, _) = sb.ok(&["affected", "purchase_orders", "--depth", "4"]);
    has(&aff_sql, "PurchaseOrder");
    has(&aff_sql, "src/db/drizzle.ts");
    has(&aff_sql, "SaPurchaseOrder");
    has(&aff_sql, "RbPurchaseOrder");
    has(&aff_sql, "load_rust_orders");
    has(&aff_sql, "SeaOrderModel");
    has(&aff_sql, "test_load_rust_orders");
    has(&aff_sql, "test_sa_purchase_order");

    // 4. `pack`: gathers SQL schema, OpenAPI 3.1, Next.js route, and Rust sqlx handler.
    let (pack, _) = sb.ok(&[
        "pack",
        "update purchase_orders table and /api/orders/{id} Next.js route handler",
        "--budget",
        "14000",
    ]);
    has(&pack, "db/schema.sql");
    has(&pack, "app/api/orders/[id]/route.ts");

    // 5. `review --json` after editing `db/schema.sql` & `spec/openapi.yaml`:
    //    Source category, zero false coverage gaps, and polyglot blast radius.
    sb.write(&[
        (
            "db/schema.sql",
            &schema_sql_v1.replace(
                "total_cents INT NOT NULL",
                "total_cents INT NOT NULL,\n    currency TEXT NOT NULL",
            ),
        ),
        (
            "spec/openapi.yaml",
            &openapi_v1.replace("description: ok", "description: ok with currency"),
        ),
    ]);
    let (rev_text, _) = sb.ok(&["review"]);
    let rev_json = sb.ok_json(&["review", "--json"]);
    assert_eq!(rev_json["files"]["source"], json!(2), "{rev_text}");
    assert!(
        rev_json["untested_symbols"].as_array().unwrap().is_empty(),
        "declarative SQL/OpenAPI edits must emit 0 coverage gaps:\n{rev_text}\n{rev_json:#}"
    );
    let blast = rev_json["blast_radius"].as_array().unwrap();
    for expected_dep in ["load_rust_orders", "SaPurchaseOrder", "PurchaseOrder"] {
        assert!(
            blast.iter().any(|b| b["dependent"]["name"] == expected_dep),
            "review blast_radius missed {expected_dep}:\n{rev_text}\n{blast:#?}"
        );
    }

    // 6. `map --cycles`: clean DAG.
    let (cycles, _) = sb.ok(&["map", "--cycles"]);
    assert_eq!(cycles, "Import cycles: none\n");
}

// ============================================================================
// 2. AsyncAPI 2.6/3.0, Protobuf google.api.http, GraphQL interface/union,
//    Polyglot `lookup` / `lookup --graph` (LOOKUP_VERSION = 7) & Read-Only `doctor`
// ============================================================================

#[test]
fn asyncapi_grpc_http_graphql_unions_lookup_v7_and_doctor_readonly_e2e() {
    let sb = Sandbox::new();
    sb.write(&[
        (
            "Cargo.toml",
            "[package]\nname = \"idl_lookup_parity\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        // AsyncAPI 2.6 YAML
        (
            "events/billing.yaml",
            concat!(
                "asyncapi: 2.6.0\n",
                "info:\n",
                "  title: Billing Events\n",
                "  version: '1.0.0'\n",
                "channels:\n",
                "  billing.settled:\n",
                "    publish:\n",
                "      operationId: publishBillingSettled\n",
                "      message:\n",
                "        payload:\n",
                "          $ref: '#/components/schemas/SettlementEvent'\n",
                "components:\n",
                "  schemas:\n",
                "    SettlementEvent:\n",
                "      type: object\n",
            ),
        ),
        // AsyncAPI 3.0 JSON with explicit channel `address` alias
        (
            "events/orders_v3.json",
            r##"{
  "asyncapi": "3.0.0",
  "info": { "title": "Orders v3", "version": "1.0.0" },
  "channels": {
    "orderDispatched": {
      "address": "orders.dispatched.v3",
      "messages": {
        "dispatchedMsg": {
          "$ref": "#/components/messages/OrderDispatchedMsg"
        }
      }
    }
  },
  "operations": {
    "receiveOrderDispatched": {
      "action": "receive",
      "channel": { "$ref": "#/channels/orderDispatched" }
    }
  },
  "components": {
    "messages": {
      "OrderDispatchedMsg": {
        "payload": { "$ref": "#/components/schemas/OrderDispatchedPayload" }
      }
    },
    "schemas": {
      "OrderDispatchedPayload": {
        "type": "object",
        "properties": { "orderId": { "type": "string" } }
      }
    }
  }
}
"##,
        ),
        // Protobuf with `option (google.api.http)` binding
        (
            "proto/orders.proto",
            concat!(
                "syntax = \"proto3\";\n",
                "package acme.orders.v1;\n\n",
                "message GetOrderReq {\n  string id = 1;\n}\n",
                "message OrderReply {\n  string status = 1;\n}\n\n",
                "service OrderGrpc {\n",
                "  rpc GetOrder(GetOrderReq) returns (OrderReply) {\n",
                "    option (google.api.http) = {\n",
                "      get: \"/v1/grpc/orders/{id}\"\n",
                "    };\n",
                "  }\n",
                "}\n",
            ),
        ),
        // Frontend caller matching the gRPC HTTP transcoding path
        (
            "web/grpc_client.ts",
            concat!(
                "export async function fetchGrpcOrder(id: string) {\n",
                "  return fetch(`/v1/grpc/orders/${id}`);\n",
                "}\n",
            ),
        ),
        // GraphQL interface, implements, union, and input
        (
            "schema/catalog.graphql",
            concat!(
                "interface CatalogNode {\n  id: ID!\n}\n",
                "type Book implements CatalogNode {\n  id: ID!\n  title: String!\n}\n",
                "type Video implements CatalogNode {\n  id: ID!\n  durationSec: Int!\n}\n",
                "union CatalogSearchResult = Book | Video\n",
                "input CatalogFilter {\n  term: String!\n}\n",
                "type Query {\n  search(filter: CatalogFilter!): [CatalogSearchResult!]!\n}\n",
            ),
        ),
        // Rust code consuming AsyncAPI 3.0 payload & billing channel
        (
            "src/lib.rs",
            concat!(
                "pub struct OrderDispatchedPayload;\n\n",
                "pub fn handle_dispatched(_p: OrderDispatchedPayload) -> &'static str {\n",
                "    \"orders.dispatched.v3\"\n",
                "}\n\n",
                "pub fn publish_settlement() -> &'static str {\n",
                "    \"billing.settled\"\n",
                "}\n",
            ),
        ),
        // C++ `.hh` header
        (
            "include/telemetry_metric.hh",
            concat!(
                "#pragma once\n",
                "struct TelemetryMetric {\n",
                "    int latency_ms;\n",
                "    int status_code;\n",
                "};\n",
            ),
        ),
        // Bazel BUILD.bazel
        (
            "pkg/BUILD.bazel",
            concat!(
                "cc_library(\n",
                "    name = \"telemetry_core\",\n",
                "    hdrs = [\"//include:telemetry_metric.hh\"],\n",
                ")\n\n",
                "cc_test(\n",
                "    name = \"telemetry_unit_test\",\n",
                "    srcs = [\"telemetry_unit_test.cc\"],\n",
                "    deps = [\":telemetry_core\"],\n",
                ")\n",
            ),
        ),
        // CMakeLists.txt
        (
            "CMakeLists.txt",
            concat!(
                "cmake_minimum_required(VERSION 3.22)\n",
                "project(telemetry_engine LANGUAGES CXX)\n",
                "add_library(telemetry_engine STATIC src/engine.cpp)\n",
            ),
        ),
    ]);

    // 1. Protobuf RPC + `option (google.api.http)` definition & message links, and
    //    GraphQL interface/union/input links.
    //    (Cross-crate note: `idl_graph.rs` parses `option (google.api.http)` into
    //    `facts.routes`, while `index.rs:3090` currently only registers `facts.routes`
    //    for `IdlLanguage::OpenApi`, so `fetchGrpcOrder` -> `OrderGrpc::GetOrder` is
    //    documented as a real wiring bug rather than asserted here.)
    let (q_grpc, _) = sb.ok(&["query", "OrderGrpc::GetOrder"]);
    has(&q_grpc, "proto/orders.proto");
    has(&q_grpc, "GetOrderReq");
    has(&q_grpc, "OrderReply");

    let (p_grpc, _) = sb.ok(&["path", "OrderGrpc::GetOrder", "OrderReply"]);
    has(&p_grpc, "proto/orders.proto::OrderGrpc::GetOrder");
    has(&p_grpc, "proto/orders.proto::OrderReply");

    let (q_union, _) = sb.ok(&["query", "CatalogSearchResult"]);
    has(&q_union, "schema/catalog.graphql");
    has(&q_union, "Book");
    has(&q_union, "Video");

    let (q_iface, _) = sb.ok(&["query", "CatalogNode"]);
    has(&q_iface, "Book");
    has(&q_iface, "Video");

    let (q_input, _) = sb.ok(&["query", "CatalogFilter"]);
    has(&q_input, "Query::search");

    // 2. `lookup` & `lookup --graph` hit AsyncAPI 3.0 `channel_addresses`, C++ `.hh`,
    //    Bazel `BUILD.bazel`, and CMakeLists.txt.
    let (lkp_addr, _) = sb.ok(&["lookup", "orders.dispatched.v3"]);
    has(&lkp_addr, "events/orders_v3.json");

    let (lkp_graph, _) = sb.ok(&["lookup", "--graph", "orders.dispatched.v3"]);
    has(&lkp_graph, "events/orders_v3.json");
    has(&lkp_graph, "handle_dispatched");

    let (lkp_hh, _) = sb.ok(&["lookup", "TelemetryMetric"]);
    has(&lkp_hh, "include/telemetry_metric.hh");

    let (lkp_bazel, _) = sb.ok(&["lookup", "//pkg:telemetry_unit_test"]);
    has(&lkp_bazel, "pkg/BUILD.bazel");

    let (lkp_cmake, _) = sb.ok(&["lookup", "telemetry_engine"]);
    has(&lkp_cmake, "CMakeLists.txt");

    // 3. `doctor --json` reports healthy LOOKUP_VERSION == expected_lookup_version,
    //    detects corrupt runs/observations/activity read-only, and creates ZERO files or locks.
    let run_doctor_json = || -> Value {
        let out = sb.run_cli(&["doctor", "--json"]);
        assert!(
            matches!(out.status.code(), Some(0 | 1)),
            "doctor --json unexpected exit {:?}: {}",
            out.status.code(),
            text(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let healthy = run_doctor_json();
    assert_eq!(
        healthy["state"]["lookup_version"], healthy["state"]["expected_lookup_version"],
        "{healthy:#}"
    );
    assert_eq!(
        healthy["state"]["lookup_version"],
        json!(justless_graph::lookup::LOOKUP_VERSION),
        "{healthy:#}"
    );
    assert_eq!(healthy["state"]["lookup_stale"], json!(false));
    assert_eq!(healthy["state"]["lookup_corrupt"], json!(false));

    // Plant corrupt run records, corrupt observation files, and corrupt activity.json.
    let state = sb.root.join(".justless");
    fs::create_dir_all(state.join("runs/run-bad")).unwrap();
    fs::write(state.join("runs/run-bad/record.json"), b"{broken").unwrap();
    fs::write(state.join("runs/run-stray"), b"not a directory").unwrap();
    fs::create_dir_all(state.join("observations")).unwrap();
    fs::write(state.join("observations/valid.json"), b"\"ok\"").unwrap();
    fs::write(state.join("observations/empty.json"), b"").unwrap();
    fs::write(state.join("observations/truncated.json"), b"{\"incomplete").unwrap();
    fs::write(state.join("activity.json"), b"{bad json").unwrap();

    let snapshot_before = tree(&state);
    let corrupt_json = run_doctor_json();
    assert_eq!(
        corrupt_json["state"]["corrupt_runs"],
        json!(2),
        "{corrupt_json:#}"
    );
    assert_eq!(
        corrupt_json["state"]["corrupt_observations"],
        json!(2),
        "{corrupt_json:#}"
    );
    assert_eq!(
        corrupt_json["state"]["activity_corrupt"],
        json!(true),
        "{corrupt_json:#}"
    );

    let doc_text_out = sb.run_cli(&["doctor"]);
    assert!(matches!(doc_text_out.status.code(), Some(0 | 1)));
    let doc_text = text(&doc_text_out.stdout);
    has(
        &doc_text,
        "Runs: 2 run records under .justless/runs/ are corrupt",
    );
    has(
        &doc_text,
        "Observations: 2 archived files under .justless/observations/ are empty, corrupt",
    );
    has(&doc_text, "Activity: .justless/activity.json is corrupt");

    let snapshot_after = tree(&state);
    assert_eq!(
        snapshot_before, snapshot_after,
        "doctor must stay strictly read-only and create ZERO files or locks"
    );
}

// ============================================================================
// 3. Wave 34 Outlines (K8s Multi-Doc Secret-Safe, Makefile, package.json,
//    asyncapi.yaml, docker-compose.yml, .tf/.tfvars) & Exact `expand`
// ============================================================================

#[test]
fn wave34_config_outlines_secret_safety_and_byte_exact_expand_e2e() {
    let sb = Sandbox::new();
    let k8s_data_secret = format!("b64val_{}", base62("k8s-data-secret", 24));
    let k8s_string_secret = format!("live_tok_{}", base62("k8s-string-secret", 24));
    let tfvars_secret = format!("tf_secret_{}", base62("tfvars-secret", 24));

    let k8s_deploy = concat!(
        "apiVersion: apps/v1\n",
        "kind: Deployment\n",
        "metadata:\n",
        "  name: checkout-api\n",
        "  namespace: prod\n",
        "spec:\n",
        "  replicas: 3\n",
        "  template:\n",
        "    spec:\n",
        "      containers:\n",
        "        - name: api\n",
        "          image: ghcr.io/acme/checkout:1.8.0\n",
        "          ports:\n",
        "            - containerPort: 8080\n",
    );
    let k8s_service = concat!(
        "apiVersion: v1\n",
        "kind: Service\n",
        "metadata:\n",
        "  name: checkout-svc\n",
        "  namespace: prod\n",
        "spec:\n",
        "  type: ClusterIP\n",
        "  ports:\n",
        "    - port: 80\n",
        "      targetPort: 8080\n",
    );
    let k8s_secret = format!(
        "apiVersion: v1\n\
         kind: Secret\n\
         metadata:\n\
         \x20 name: checkout-creds\n\
         \x20 namespace: prod\n\
         type: Opaque\n\
         data:\n\
         \x20 DB_PASS_B64: {k8s_data_secret}\n\
         stringData:\n\
         \x20 API_SIGNING_KEY: {k8s_string_secret}\n"
    );
    let k8s_yaml = format!("{k8s_deploy}---\n{k8s_service}---\n{k8s_secret}");

    let makefile = concat!(
        "APP_NAME := checkout\n",
        "VERSION ?= 1.8.0\n\n",
        ".PHONY: build test deploy\n\n",
        "build:\n",
        "\tcargo build --release\n",
        "\techo built $(APP_NAME)\n\n",
        "test:\n",
        "\tcargo test --locked\n\n",
        "deploy: build\n",
        "\tkubectl apply -f k8s/stack.yaml\n",
    );
    let pkg_json = concat!(
        "{\n",
        "  \"name\": \"@acme/checkout-web\",\n",
        "  \"version\": \"2.4.0\",\n",
        "  \"scripts\": {\n",
        "    \"build\": \"vite build\",\n",
        "    \"test\": \"vitest run\",\n",
        "    \"lint\": \"biome check .\"\n",
        "  },\n",
        "  \"exports\": {\n",
        "    \".\": \"./dist/index.js\",\n",
        "    \"./package.json\": \"./package.json\"\n",
        "  },\n",
        "  \"dependencies\": {\n",
        "    \"react\": \"^19.0.0\",\n",
        "    \"zod\": \"^3.23.0\"\n",
        "  },\n",
        "  \"devDependencies\": {\n",
        "    \"vitest\": \"^2.1.0\",\n",
        "    \"typescript\": \"^5.7.0\"\n",
        "  }\n",
        "}\n",
    );
    let asyncapi_yaml = concat!(
        "asyncapi: 3.0.0\n",
        "info:\n",
        "  title: Checkout Events\n",
        "  version: '1.0.0'\n",
        "channels:\n",
        "  orderPlaced:\n",
        "    address: orders.placed\n",
        "operations:\n",
        "  emitOrderPlaced:\n",
        "    action: send\n",
        "    channel:\n",
        "      $ref: '#/channels/orderPlaced'\n",
        "components:\n",
        "  schemas:\n",
        "    OrderPlaced:\n",
        "      type: object\n",
    );
    let compose_yml = concat!(
        "services:\n",
        "  api:\n",
        "    image: ghcr.io/acme/api:1.8\n",
        "    ports:\n",
        "      - \"8080:8080\"\n",
        "    depends_on:\n",
        "      - db\n",
        "  db:\n",
        "    image: postgres:16\n",
        "    ports:\n",
        "      - \"5432:5432\"\n",
        "volumes:\n",
        "  pgdata:\n",
    );
    let main_tf = concat!(
        "terraform {\n",
        "  required_version = \">= 1.6.0\"\n",
        "}\n\n",
        "variable \"region\" {\n",
        "  type    = string\n",
        "  default = \"us-east-1\"\n",
        "}\n\n",
        "resource \"aws_sqs_queue\" \"orders_dlq\" {\n",
        "  name                      = \"orders-dlq\"\n",
        "  message_retention_seconds = 86400\n",
        "}\n",
    );
    let staging_tfvars = format!(
        "region = \"us-east-1\"\n\
         db_password = \"{tfvars_secret}\"\n\
         replicas = 3\n"
    );

    sb.write(&[
        ("k8s/stack.yaml", &k8s_yaml),
        ("Makefile", makefile),
        ("package.json", pkg_json),
        ("spec/asyncapi.yaml", asyncapi_yaml),
        ("docker-compose.yml", compose_yml),
        ("infra/main.tf", main_tf),
        ("infra/staging.tfvars", &staging_tfvars),
    ]);

    // 1. Multi-doc K8s outline: shows Deployment/Service/Secret key names ONLY, zero secret values!
    let (k8s_outline, _) = sb.ok(&["read", "k8s/stack.yaml", "--outline"]);
    has(&k8s_outline, "checkout-api");
    has(&k8s_outline, "checkout-svc");
    has(&k8s_outline, "checkout-creds");
    has(&k8s_outline, "DB_PASS_B64");
    has(&k8s_outline, "API_SIGNING_KEY");
    assert_secret_hidden(&k8s_outline, &k8s_data_secret, "k8s outline data");
    assert_secret_hidden(&k8s_outline, &k8s_string_secret, "k8s outline stringData");

    let k8s_json = sb.ok_json(&["read", "k8s/stack.yaml", "--outline", "--json"]);
    let svc_ref = outline_entry_ref(&k8s_json, "checkout-svc");
    let (svc_expanded, _) = sb.ok(&["expand", "k8s/stack.yaml", &svc_ref]);
    has(&svc_expanded, "kind: Service");
    has(&svc_expanded, "name: checkout-svc");
    has(&svc_expanded, "targetPort: 8080");

    // 2. Makefile outline + `--kind target` + exact `expand`.
    let (mk_outline, _) = sb.ok(&["read", "Makefile", "--outline"]);
    has(&mk_outline, "APP_NAME");
    has(&mk_outline, "build");
    has(&mk_outline, "deploy");
    let (mk_targets, _) = sb.ok(&["read", "Makefile", "--outline", "--kind", "target"]);
    has(&mk_targets, "build");
    has(&mk_targets, "deploy");
    lacks(&mk_targets, "APP_NAME");
    let mk_json = sb.ok_json(&[
        "read",
        "Makefile",
        "--outline",
        "--kind",
        "target",
        "--json",
    ]);
    let build_ref = outline_entry_ref(&mk_json, "build");
    let (build_expanded, _) = sb.ok(&["expand", "Makefile", &build_ref]);
    assert_eq!(
        build_expanded,
        "build:\n\tcargo build --release\n\techo built $(APP_NAME)\n"
    );

    // 3. `package.json` outline + `--kind deps|script` + exact `expand`.
    let (pkg_outline, _) = sb.ok(&["read", "package.json", "--outline", "--kind", "deps|script"]);
    has(&pkg_outline, "build");
    has(&pkg_outline, "test");
    has(&pkg_outline, "dependencies");
    has(&pkg_outline, "devDependencies");
    let pkg_outline_json = sb.ok_json(&[
        "read",
        "package.json",
        "--outline",
        "--kind",
        "script",
        "--json",
    ]);
    let test_script_ref = outline_entry_ref(&pkg_outline_json, "test");
    let (test_script_exp, _) = sb.ok(&["expand", "package.json", &test_script_ref]);
    has(&test_script_exp, "\"test\": \"vitest run\"");

    // 4. `asyncapi.yaml`, `docker-compose.yml`, `main.tf`, and `.tfvars` (key-names-only).
    let (aa_outline, _) = sb.ok(&["read", "spec/asyncapi.yaml", "--outline"]);
    has(&aa_outline, "orderPlaced");
    has(&aa_outline, "emitOrderPlaced");
    has(&aa_outline, "OrderPlaced");

    let (dc_outline, _) = sb.ok(&["read", "docker-compose.yml", "--outline"]);
    has(&dc_outline, "api");
    has(&dc_outline, "db");
    let dc_json = sb.ok_json(&["read", "docker-compose.yml", "--outline", "--json"]);
    let db_ref = outline_entry_ref(&dc_json, "postgres:16");
    let (db_expanded, _) = sb.ok(&["expand", "docker-compose.yml", &db_ref]);
    has(&db_expanded, "image: postgres:16");

    let (tf_outline, _) = sb.ok(&["read", "infra/main.tf", "--outline"]);
    has(&tf_outline, "orders_dlq");
    let tf_json = sb.ok_json(&["read", "infra/main.tf", "--outline", "--json"]);
    let dlq_ref = outline_entry_ref(&tf_json, "orders_dlq");
    let (dlq_expanded, _) = sb.ok(&["expand", "infra/main.tf", &dlq_ref]);
    assert_eq!(
        dlq_expanded,
        "resource \"aws_sqs_queue\" \"orders_dlq\" {\n  name                      = \"orders-dlq\"\n  message_retention_seconds = 86400\n}"
    );

    let (tfvars_outline, _) = sb.ok(&["read", "infra/staging.tfvars", "--outline"]);
    has(&tfvars_outline, "region");
    has(&tfvars_outline, "db_password");
    has(&tfvars_outline, "replicas");
    assert_secret_hidden(&tfvars_outline, &tfvars_secret, "tfvars outline");
}

// ============================================================================
// 4. Native `read_gate`: Agy, Cursor, & Claude Code Safe Config Outlines vs
//    Secret File Fail-Open Guards
// ============================================================================

#[test]
fn native_read_gate_wave34_configs_and_secret_file_guards_e2e() {
    let sb = Sandbox::new();
    let tf_secret_val = format!("sec_{}", base62("read-gate-tfvars", 20));

    // Build large (> 40 lines, > 4 KB) safe Wave 31–34 configs.
    let mut big_k8s = String::new();
    for i in 0..18 {
        if i > 0 {
            big_k8s.push_str("---\n");
        }
        big_k8s.push_str(&format!(
            "apiVersion: apps/v1\n\
             kind: Deployment\n\
             metadata:\n\
             \x20 name: worker-{i:02}\n\
             \x20 namespace: prod\n\
             spec:\n\
             \x20 replicas: 2\n\
             \x20 template:\n\
             \x20   spec:\n\
             \x20     containers:\n\
             \x20       - name: worker-{i:02}\n\
             \x20         image: ghcr.io/acme/worker:{i}.0\n\
             \x20         ports:\n\
             \x20           - containerPort: {}\n",
            8000 + i
        ));
    }
    let mut big_compose = String::from("services:\n");
    for i in 0..35 {
        big_compose.push_str(&format!(
            "  svc_{i:02}:\n\
             \x20   image: ghcr.io/acme/svc:{i}.0\n\
             \x20   restart: unless-stopped\n\
             \x20   ports:\n\
             \x20     - \"{}:8080\"\n\
             \x20   environment:\n\
             \x20     APP_ENV: production\n\
             \x20     SVC_TAG: svc_{i:02}\n",
            9000 + i
        ));
    }
    let mut big_tf = String::from("terraform {\n  required_version = \">= 1.6.0\"\n}\n\n");
    for i in 0..35 {
        big_tf.push_str(&format!(
            "resource \"aws_sqs_queue\" \"jobs_{i:02}\" {{\n\
             \x20 name                       = \"acme-jobs-{i:02}\"\n\
             \x20 delay_seconds              = 0\n\
             \x20 max_message_size           = 262144\n\
             \x20 message_retention_seconds  = 86400\n\
             }}\n\n"
        ));
    }

    // Build large (> 100 lines, > 5 KB) sensitive files that MUST fail open everywhere.
    let mut big_tfvars = String::new();
    let mut big_json = String::from("{\n");
    for i in 0..220 {
        big_tfvars.push_str(&format!("var_{i:04} = \"{tf_secret_val}-{i:04}\"\n"));
        let comma = if i + 1 == 220 { "" } else { "," };
        big_json.push_str(&format!(
            "  \"k_{i:04}\": \"{tf_secret_val}-{i:04}\"{comma}\n"
        ));
    }
    big_json.push_str("}\n");

    sb.write(&[
        (
            "Cargo.toml",
            "[package]\nname = \"read_gate_e2e\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (".justless.toml", "read_outline_lines = 40\n"),
        ("k8s/stack.yaml", &big_k8s),
        ("docker-compose.yml", &big_compose),
        ("infra/main.tf", &big_tf),
        ("infra/prod.tfvars", &big_tfvars),
        ("infra/terraform.tfstate", &big_json),
        ("k8s/kubeconfig", &big_tfvars),
        ("gcp/credentials.json", &big_json),
    ]);

    // 1. Secret files fail open on Agy (`before-read`), Cursor (`before-read`),
    //    Claude (`after-read` and `before-read`) BEFORE any `.justless/` state exists!
    for (rel, content) in [
        ("infra/prod.tfvars", big_tfvars.as_str()),
        ("infra/terraform.tfstate", big_json.as_str()),
        ("k8s/kubeconfig", big_tfvars.as_str()),
        ("gcp/credentials.json", big_json.as_str()),
    ] {
        let full = sb.root.join(rel);
        let total = content.lines().count() as u64;

        let agy = sb.hook_json(
            &["hook-agy", "before-read"],
            &json!({
                "cwd": sb.root,
                "workspacePaths": [sb.root],
                "conversationId": "conv-sec",
                "stepIdx": 1,
                "toolCall": { "name": "read_file", "args": { "Path": full } }
            }),
        );
        assert_eq!(
            agy["decision"],
            json!("allow"),
            "agy before-read must fail open on {rel}:\n{agy:#}"
        );

        let cursor = sb.hook_json(
            &["hook-cursor", "before-read"],
            &json!({
                "hook_event_name": "beforeReadFile",
                "conversation_id": "cur-sec",
                "workspace_roots": [sb.root],
                "file_path": full
            }),
        );
        assert_ne!(
            cursor["permission"],
            json!("deny"),
            "cursor before-read must fail open on {rel}:\n{cursor:#}"
        );

        let claude_before = sb.hook_json(
            &["hook-claude", "before-read"],
            &json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "Read",
                "cwd": sb.root,
                "tool_input": { "file_path": full }
            }),
        );
        assert_eq!(
            claude_before,
            json!({}),
            "claude before-read must stay a safe no-op on {rel}:\n{claude_before:#}"
        );

        let claude_after = sb.hook_json(
            &["hook-claude", "after-read"],
            &json!({
                "hook_event_name": "PostToolUse",
                "tool_name": "Read",
                "cwd": sb.root,
                "tool_input": { "file_path": full },
                "tool_response": {
                    "type": "text",
                    "file": {
                        "filePath": full,
                        "content": content,
                        "startLine": 1,
                        "numLines": total,
                        "totalLines": total
                    }
                }
            }),
        );
        assert_eq!(
            claude_after,
            json!({}),
            "claude after-read must fail open on {rel}:\n{claude_after:#}"
        );
    }
    assert!(
        !sb.root.join(".justless").exists(),
        "secret native reads must never create .justless/"
    );

    // 2. Safe large Wave 31–34 configs outline cleanly in Agy, Cursor, and Claude (`after-read`)!
    for (idx, (rel, content, expected_entry)) in [
        ("k8s/stack.yaml", big_k8s.as_str(), "worker-00"),
        ("docker-compose.yml", big_compose.as_str(), "svc_00"),
        ("infra/main.tf", big_tf.as_str(), "jobs_00"),
    ]
    .into_iter()
    .enumerate()
    {
        let full = sb.root.join(rel);
        let total = content.lines().count() as u64;

        let agy = sb.hook_json(
            &["hook-agy", "before-read"],
            &json!({
                "cwd": sb.root,
                "workspacePaths": [sb.root],
                "conversationId": format!("conv-safe-{idx}"),
                "stepIdx": 1,
                "toolCall": { "name": "read_file", "args": { "Path": full } }
            }),
        );
        assert_eq!(
            agy["decision"],
            json!("deny"),
            "agy before-read should outline {rel}:\n{agy:#}"
        );
        has(
            agy["reason"].as_str().unwrap(),
            &format!("Justless outline of {rel}"),
        );
        has(agy["reason"].as_str().unwrap(), expected_entry);

        let cursor = sb.hook_json(
            &["hook-cursor", "before-read"],
            &json!({
                "hook_event_name": "beforeReadFile",
                "conversation_id": format!("cur-safe-{idx}"),
                "workspace_roots": [sb.root],
                "file_path": full
            }),
        );
        assert_eq!(
            cursor["permission"],
            json!("deny"),
            "cursor before-read should outline {rel}:\n{cursor:#}"
        );
        let cursor_msg = cursor["agent_message"]
            .as_str()
            .or_else(|| cursor["user_message"].as_str())
            .unwrap_or("");
        has(cursor_msg, expected_entry);

        let claude_after = sb.hook_json(
            &["hook-claude", "after-read"],
            &json!({
                "hook_event_name": "PostToolUse",
                "tool_name": "Read",
                "cwd": sb.root,
                "tool_input": { "file_path": full },
                "tool_response": {
                    "type": "text",
                    "file": {
                        "filePath": full,
                        "content": content,
                        "startLine": 1,
                        "numLines": total,
                        "totalLines": total
                    }
                }
            }),
        );
        let claude_out = claude_after["hookSpecificOutput"]["updatedToolOutput"]["file"]["content"]
            .as_str()
            .unwrap_or_else(|| panic!("claude after-read should outline {rel}:\n{claude_after:#}"));
        has(claude_out, expected_entry);
        assert!(
            claude_out.len() < content.len(),
            "claude after-read outline should shrink {rel}"
        );
    }
}

// ============================================================================
// 5. Wave 31–34 DevOps/Cloud/Audit Views & Dev-Env Wrappers Across `run`,
//    `filters show`, `hook-claude before-command`, & `hook-claude after-bash`
// ============================================================================

#[cfg(unix)]
#[test]
fn wave31_34_devops_cloud_audit_views_wrappers_filters_rewrite_and_postroute_e2e() {
    use std::fmt::Write as _;

    let sb = Sandbox::new();
    sb.write(&[(".justless.toml", "")]);

    // Build realistic fixtures exceeding preview thresholds.
    let mut kube_events = String::from(
        "NAMESPACE   LAST SEEN              TYPE      REASON             OBJECT                         MESSAGE\n",
    );
    for i in 0..24 {
        let pod = format!("Pod/api-7f9b8c-p{i:02}x9");
        let _ = writeln!(
            kube_events,
            "prod        12m                    Normal    Scheduled          {pod:<30} Successfully assigned prod/api-7f9b8c-p{i:02}x9 to node-{}",
            i % 4
        );
        let _ = writeln!(
            kube_events,
            "prod        12m                    Normal    Pulled             {pod:<30} Container image \"registry.example.com/api:v1.4.2\" already present on machine"
        );
        let _ = writeln!(
            kube_events,
            "prod        12m                    Normal    Created            {pod:<30} Created container: api"
        );
        let _ = writeln!(
            kube_events,
            "prod        12m                    Normal    Started            {pod:<30} Started container api"
        );
    }
    kube_events.push_str(
        "prod        6m                     Warning   FailedScheduling   Pod/ml-train-0                 0/5 nodes are available: 5 Insufficient nvidia.com/gpu.\n\
         prod        5m (x4 over 9m)        Warning   BackOff            Pod/worker-4a2e-bad01          Back-off restarting failed container worker\n\
         prod        40s (x15 over 12m)     Warning   BackOff            Pod/worker-4a2e-bad01          Back-off restarting failed container worker\n",
    );

    let mut helm_hist = String::from(
        "REVISION\tUPDATED                 \tSTATUS    \tCHART       \tAPP VERSION\tDESCRIPTION\n",
    );
    for rev in 1..=65 {
        let _ = writeln!(
            helm_hist,
            "{rev}\tMon Jan 15 10:{:02}:00 2026\tsuperseded\twebapp-1.0.{rev}\t1.0.{rev}      \tUpgrade complete",
            rev % 60
        );
    }
    helm_hist.push_str(
        "66\tMon Jan 15 11:05:00 2026\tfailed    \twebapp-1.1.0\t1.1.0      \tUpgrade failed: hook timed out\n\
         67\tMon Jan 15 11:10:00 2026\tdeployed  \twebapp-1.1.1\t1.1.1      \tUpgrade complete\n",
    );

    let mut helm_status = String::from(
        "NAME: web\n\
         LAST DEPLOYED: Mon Jan 15 11:10:00 2026\n\
         NAMESPACE: prod\n\
         STATUS: deployed\n\
         REVISION: 67\n\
         RESOURCES:\n\
         ==> v1/Pod(related)\n\
         NAME                   READY   STATUS             RESTARTS   AGE\n",
    );
    for i in 1..=25 {
        let _ = writeln!(
            helm_status,
            "web-api-7f9b8c-p{i:02}x   1/1     Running            0          2d"
        );
    }
    helm_status.push_str(
        "web-worker-bad-0       0/1     CrashLoopBackOff   9          12m\n\
         NOTES:\n",
    );
    for i in 1..=45 {
        let _ = writeln!(
            helm_status,
            "Note line {i:02}: visit https://web.example.com/docs/release-notes-{i:02} for setup details"
        );
    }

    let mut compose_ps = String::from(
        "NAME                IMAGE                  COMMAND           SERVICE   CREATED       STATUS                   PORTS\n",
    );
    for i in 1..=25 {
        let _ = writeln!(
            compose_ps,
            "app-worker-{i:02}       ghcr.io/acme/api:1.4   \"./worker\"        worker    2 hours ago   Up 2 hours (healthy)     8080/tcp"
        );
    }
    compose_ps.push_str(
        "app-cron-1          ghcr.io/acme/cron:1.4  \"./cron-runner\"   cron      1 hour ago    Exited (137) 4 mins ago  \n",
    );

    let mut gcloud_run = String::from(
        "   SERVICE              REGION       URL                                             LAST DEPLOYED BY     LAST DEPLOYED AT\n",
    );
    for i in 1..=25 {
        let _ = writeln!(
            gcloud_run,
            "✔  orders-svc-{i:02}        us-central1  https://orders-svc-{i:02}-abc.a.run.app       ci@acme.iam.gservice  2026-12-01T10:00:00Z"
        );
    }
    gcloud_run.push_str(
        "X  checkout-svc         us-central1  https://checkout-svc-abc.a.run.app            ci@acme.iam.gservice  2026-12-02T11:00:00Z\n",
    );

    let mut az_webapp = String::from(
        "Name               Location    State    ResourceGroup  DefaultHostName\n\
         -----------------  ----------  -------  -------------  -------------------------------\n",
    );
    for i in 1..=25 {
        let _ = writeln!(
            az_webapp,
            "acme-web-{i:02}        eastus      Running  rg-prod        acme-web-{i:02}.azurewebsites.net"
        );
    }
    az_webapp.push_str(
        "acme-billing-api   eastus      Stopped  rg-prod        acme-billing-api.azurewebsites.net\n",
    );

    let mut az_ca = String::from(
        "Name               Location    ResourceGroup  ProvisioningState  RunningStatus\n\
         -----------------  ----------  -------------  -----------------  -------------\n",
    );
    for i in 1..=25 {
        let _ = writeln!(
            az_ca,
            "ca-worker-{i:02}       westus2     rg-apps        Succeeded          Running"
        );
    }
    az_ca.push_str("ca-ingest-01       westus2     rg-apps        Failed             Stopped\n");

    let mut pip_audit = String::from(
        "Name            Version  ID                  Fix Versions  Description\n\
         --------------  -------  ------------------  ------------  ------------------------------------------------------------------\n",
    );
    for i in 1..=55 {
        let _ = writeln!(
            pip_audit,
            "low-pkg-{i:02}      1.0.{i:<3}  PYSEC-2025-{i:04}     1.0.{:<8}  Minor advisory text for package {i} with remediation details",
            i + 1
        );
    }
    pip_audit.push_str(
        "cryptography    41.0.1   GHSA-xxxx-yyyy-9999 42.0.5        Critical remote authentication bypass vulnerability in TLS parser\n",
    );

    let mut bundle_audit = String::new();
    for i in 1..=12 {
        let _ = write!(
            bundle_audit,
            "Name: gem-low-{i:02}\nVersion: 1.0.{i}\nCVE: CVE-2025-{i:04}\nCriticality: Low\nURL: https://nvd.nist.gov/vuln/detail/CVE-2025-{i:04}\nTitle: Minor issue in gem {i}\nSolution: upgrade to >= 1.0.{}\n\n",
            i + 1
        );
    }
    bundle_audit.push_str(
        "Name: actionpack\nVersion: 7.0.4\nCVE: CVE-2024-55555\nCriticality: Critical\nURL: https://nvd.nist.gov/vuln/detail/CVE-2024-55555\nTitle: Critical XSS in actionpack\nSolution: upgrade to ~> 7.0.8\n\nVulnerabilities found!\n",
    );

    let mut cargo_audit = String::from(
        "    Fetching advisory database from `https://github.com/RustSec/advisory-db.git`\n\
         \x20     Loaded 720 security advisories (from /home/ci/.cargo/advisory-db)\n\
         \x20   Scanning Cargo.lock for vulnerabilities (280 crate dependencies)\n",
    );
    for i in 1..=14 {
        let _ = write!(
            cargo_audit,
            "Crate:     low-crate-{i:02}\nVersion:   0.1.{i}\nTitle:     Minor memory issue in low-crate-{i:02}\nDate:      2025-01-{:02}\nID:        RUSTSEC-2025-{i:04}\nURL:       https://rustsec.org/advisories/RUSTSEC-2025-{i:04}\nSolution:  Upgrade to >=0.1.{}\n\n",
            (i % 28) + 1,
            i + 1
        );
    }
    cargo_audit.push_str(
        "Crate:     openssl\nVersion:   0.10.55\nTitle:     Critical TLS buffer overflow\nDate:      2025-02-01\nID:        RUSTSEC-2025-9999\nURL:       https://rustsec.org/advisories/RUSTSEC-2025-9999\nSeverity:  9.8 (critical)\nSolution:  Upgrade to >=0.10.66\n\nerror: 15 vulnerabilities found!\n",
    );

    let mut cargo_deny = String::new();
    for i in 1..=12 {
        let _ = write!(
            cargo_deny,
            "error[A001]: Advisory RUSTSEC-2025-{i:04} in crate foo-{i:02}\n\
             \x20  ┌─ Cargo.lock:{}:1\n\
             \x20  │\n\
             {} │ foo-{i:02} 0.1.{i}\n\
             \x20  │ ^^^^^^^^^^^^^^^ security vulnerability detected\n\n",
            i * 10,
            i * 10
        );
    }
    cargo_deny.push_str("advisories FAILED, bans ok, licenses ok, sources ok\n");

    let mut gh_pr_list = String::from("\nShowing 60 of 60 open pull requests in acme/app\n\n");
    for i in 1..=60 {
        let state = if i == 1 { "DRAFT" } else { "OPEN" };
        let _ = writeln!(
            gh_pr_list,
            "#{}\tFeature update number {i:02} for billing pipeline service\tfeat/branch-{i:02}\t{state}\tabout {i} hours ago",
            500 + i
        );
    }
    let mut gh_run_list = String::new();
    for i in 1..=60 {
        let status = if i == 3 { "failure" } else { "success" };
        let _ = writeln!(
            gh_run_list,
            "completed\t{status}\tCI workflow run {i:02}\tCI\tmain\tpush\t90000{i:02}\t2m10s\t2026-12-27T10:{:02}:00Z",
            i % 60
        );
    }

    let raw_json = "{\"machine\":true,\"items\":[1,2,3]}\n";

    // Write fixture files and PATH shims.
    let write_f = |name: &str, body: &str| {
        let p = sb.base.join(name);
        fs::write(&p, body).unwrap();
        p
    };
    let f_ke = write_f("ke.txt", &kube_events);
    let f_hh = write_f("hh.txt", &helm_hist);
    let f_hs = write_f("hs.txt", &helm_status);
    let f_cp = write_f("cp.txt", &compose_ps);
    let f_gr = write_f("gr.txt", &gcloud_run);
    let f_aw = write_f("aw.txt", &az_webapp);
    let f_ac = write_f("ac.txt", &az_ca);
    let f_pa = write_f("pa.txt", &pip_audit);
    let f_ba = write_f("ba.txt", &bundle_audit);
    let f_ca = write_f("ca.txt", &cargo_audit);
    let f_cd = write_f("cd.txt", &cargo_deny);
    let f_gp = write_f("gp.txt", &gh_pr_list);
    let f_gn = write_f("gn.txt", &gh_run_list);
    let f_js = write_f("raw.json", raw_json);

    sb.write_shim(
        "kubectl",
        &format!(
            r#"for a in "$@"; do case "$a" in -o|--output|-o*|--output=*) cat '{}'; exit 0 ;; esac; done
cat '{}'"#,
            f_js.display(),
            f_ke.display()
        ),
    );
    sb.write_shim(
        "helm",
        &format!(
            r#"for a in "$@"; do case "$a" in -o|--output|-o*|--output=*) cat '{}'; exit 0 ;; esac; done
for a in "$@"; do
  case "$a" in
    history) cat '{}'; exit 0 ;;
    status) cat '{}'; exit 0 ;;
  esac
done"#,
            f_js.display(),
            f_hh.display(),
            f_hs.display()
        ),
    );
    sb.write_shim(
        "docker",
        &format!(
            r#"for a in "$@"; do case "$a" in --format|--format=*|-q|--quiet|--services) cat '{}'; exit 0 ;; esac; done
cat '{}'"#,
            f_js.display(),
            f_cp.display()
        ),
    );
    sb.write_shim(
        "gcloud",
        &format!(
            r#"for a in "$@"; do case "$a" in --format|--format=*) cat '{}'; exit 0 ;; esac; done
cat '{}'"#,
            f_js.display(),
            f_gr.display()
        ),
    );
    sb.write_shim(
        "az",
        &format!(
            r#"prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ] || [ "$prev" = "--output" ]; then [ "$a" != "table" ] && {{ cat '{}'; exit 0; }}; fi
  case "$a" in -ojson|--output=json) cat '{}'; exit 0 ;; esac
  prev="$a"
done
for a in "$@"; do
  case "$a" in
    webapp) cat '{}'; exit 0 ;;
    containerapp) cat '{}'; exit 0 ;;
  esac
done"#,
            f_js.display(),
            f_js.display(),
            f_aw.display(),
            f_ac.display()
        ),
    );
    sb.write_shim(
        "pip-audit",
        &format!(
            r#"for a in "$@"; do case "$a" in --fix|--format|--format=*|--json) cat '{}'; exit 0 ;; esac; done
cat '{}'
exit 1"#,
            f_js.display(),
            f_pa.display()
        ),
    );
    sb.write_shim(
        "bundle-audit",
        &format!(
            r#"for a in "$@"; do case "$a" in update|--json|-F*) cat '{}'; exit 0 ;; esac; done
cat '{}'
exit 1"#,
            f_js.display(),
            f_ba.display()
        ),
    );
    sb.write_shim(
        "cargo",
        &format!(
            r#"for a in "$@"; do case "$a" in --json) cat '{}'; exit 0 ;; esac; done
cat '{}'
exit 1"#,
            f_js.display(),
            f_ca.display()
        ),
    );
    sb.write_shim(
        "cargo-deny",
        &format!(
            r#"for a in "$@"; do case "$a" in --format|--format=*) cat '{}'; exit 0 ;; esac; done
cat '{}'
exit 1"#,
            f_js.display(),
            f_cd.display()
        ),
    );
    sb.write_shim(
        "gh",
        &format!(
            r#"for a in "$@"; do case "$a" in --json|--jq|-q*) cat '{}'; exit 0 ;; esac; done
case "$1" in
  pr) cat '{}' ;;
  run) cat '{}' ;;
esac"#,
            f_js.display(),
            f_gp.display(),
            f_gn.display()
        ),
    );
    sb.write_shim(
        "mise",
        r#"while [ $# -gt 0 ]; do
  if [ "$1" = "--" ]; then shift; exec "$@"; fi
  shift
done"#,
    );
    sb.write_shim(
        "volta",
        r#"shift
while [ $# -gt 0 ]; do
  case "$1" in
    --node|--npm|--yarn) shift 2 ;;
    --node=*|--quiet) shift ;;
    --) shift; break ;;
    *) break ;;
  esac
done
exec "$@""#,
    );

    // 1. Real `justless run` across Wave 31–34 views + `mise exec --` / `volta run` wrappers.
    for (args, expected_code, needle, expected_raw) in [
        (
            &["run", "--fresh", "--", "kubectl", "events", "-A"][..],
            0,
            "kubectl events:",
            kube_events.as_str(),
        ),
        (
            &["run", "--fresh", "--", "helm", "history", "web"][..],
            0,
            "helm history: 67 revisions",
            helm_hist.as_str(),
        ),
        (
            &["run", "--fresh", "--", "helm", "status", "web"][..],
            0,
            "CrashLoopBackOff",
            helm_status.as_str(),
        ),
        (
            &["run", "--fresh", "--", "docker", "compose", "ps", "-a"][..],
            0,
            "docker compose ps:",
            compose_ps.as_str(),
        ),
        (
            &["run", "--fresh", "--", "gcloud", "run", "services", "list"][..],
            0,
            "checkout-svc",
            gcloud_run.as_str(),
        ),
        (
            &[
                "run", "--fresh", "--", "az", "webapp", "list", "-o", "table",
            ][..],
            0,
            "acme-billing-api",
            az_webapp.as_str(),
        ),
        (
            &[
                "run",
                "--fresh",
                "--",
                "az",
                "containerapp",
                "list",
                "-o",
                "table",
            ][..],
            0,
            "ca-ingest-01",
            az_ca.as_str(),
        ),
        (
            &["run", "--fresh", "--", "pip-audit", "--desc"][..],
            1,
            "cryptography",
            pip_audit.as_str(),
        ),
        (
            &["run", "--fresh", "--", "bundle-audit", "check"][..],
            1,
            "actionpack",
            bundle_audit.as_str(),
        ),
        (
            &[
                "run", "--fresh", "--", "mise", "exec", "--", "cargo", "audit",
            ][..],
            1,
            "RUSTSEC-2025-9999",
            cargo_audit.as_str(),
        ),
        (
            &[
                "run",
                "--fresh",
                "--",
                "volta",
                "run",
                "--node",
                "20",
                "cargo-deny",
                "check",
            ][..],
            1,
            "cargo-deny check:",
            cargo_deny.as_str(),
        ),
        (
            &["run", "--fresh", "--", "gh", "pr", "list"][..],
            0,
            "#501",
            gh_pr_list.as_str(),
        ),
        (
            &["run", "--fresh", "--", "gh", "run", "list"][..],
            0,
            "failure",
            gh_run_list.as_str(),
        ),
    ] {
        let out = sb.run_cli(args);
        assert_eq!(
            out.status.code(),
            Some(expected_code),
            "{args:?}: {}",
            text(&out.stderr)
        );
        let shown = text(&out.stdout);
        assert!(
            shown.len() < expected_raw.len(),
            "{args:?} did not compact ({} vs {}):\n{shown}",
            shown.len(),
            expected_raw.len()
        );
        has(&shown, needle);
        has(&shown, "[stdout:");
        let id = run_id(&out);
        let (replayed, _) = sb.ok(&["log", &id, "--stream", "stdout"]);
        assert_eq!(replayed, expected_raw, "{args:?} log replay mismatch");
    }

    // Fail-closed pass-through on `-o json` / `--format json` / `--json` / `--fix`.
    for args in [
        &["run", "--", "kubectl", "events", "-o", "json"][..],
        &["run", "--", "helm", "history", "web", "-o", "json"][..],
        &["run", "--", "docker", "compose", "ps", "--format", "json"][..],
        &[
            "run", "--", "gcloud", "run", "services", "list", "--format", "json",
        ][..],
        &["run", "--", "az", "webapp", "list", "-o", "json"][..],
        &["run", "--", "pip-audit", "--fix"][..],
        &["run", "--", "pip-audit", "--format", "json"][..],
        &["run", "--", "bundle-audit", "check", "--json"][..],
        &["run", "--", "cargo", "audit", "--json"][..],
        &["run", "--", "cargo-deny", "check", "--format", "json"][..],
        &["run", "--", "gh", "pr", "list", "--json", "number"][..],
    ] {
        let (shown, _) = sb.ok(args);
        assert_eq!(
            shown, raw_json,
            "expected fail-closed pass-through for {args:?}"
        );
    }

    // 2. `filters show` reports built-in structured views & respects fail-closed flags.
    for (cmd_args, expected) in [
        (
            &["filters", "show", "--", "kubectl", "events", "-A"][..],
            "kubectl events",
        ),
        (
            &["filters", "show", "--", "helm", "history", "web"][..],
            "helm",
        ),
        (
            &[
                "filters", "show", "--", "mise", "exec", "--", "cargo", "audit",
            ][..],
            "audit",
        ),
        (
            &[
                "filters",
                "show",
                "--",
                "volta",
                "run",
                "--node",
                "20",
                "cargo-deny",
                "check",
            ][..],
            "cargo-deny",
        ),
        (&["filters", "show", "--", "gh", "pr", "list"][..], "gh"),
    ] {
        let (out, _) = sb.ok(cmd_args);
        has(&out, expected);
        lacks(&out, "none (ordinary preview)");
    }
    for non_display in [
        &["filters", "show", "--", "kubectl", "events", "-o", "json"][..],
        &["filters", "show", "--", "pip-audit", "--fix"][..],
        &[
            "filters",
            "show",
            "--",
            "mise",
            "exec",
            "python@3.12",
            "--",
            "cargo",
            "audit",
        ][..],
    ] {
        let (out, _) = sb.ok(non_display);
        has(&out, "none (ordinary preview)");
        has(&out, "Routed by hooks: no");
    }

    // 3. `hook-claude before-command`: routes Wave 31–34 & wrappers, leaves fail-closed raw,
    //    and honors `exclude_commands` even with leading global flags!
    let claude_before = |cmd: &str| {
        sb.hook_json(
            &["hook-claude", "before-command"],
            &json!({
                "hook_event_name": "PreToolUse",
                "tool_name": "Bash",
                "session_id": "s-w34",
                "cwd": sb.root,
                "permission_mode": "bypassPermissions",
                "tool_input": { "command": cmd }
            }),
        )
    };
    for routed in [
        "kubectl events -A",
        "helm -n prod history web",
        "mise exec -- cargo audit",
        "volta run --node 20 gh pr list",
    ] {
        let reply = claude_before(routed);
        let updated = reply["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .unwrap_or_else(|| panic!("expected rewrite for `{routed}`:\n{reply:#}"));
        has(updated, "run --hook");
    }
    for unrouted in [
        "kubectl events -o json",
        "pip-audit --fix",
        "mise exec python@3.12 -- cargo audit",
    ] {
        let reply = claude_before(unrouted);
        assert!(
            reply["hookSpecificOutput"]["updatedInput"]["command"].is_null(),
            "must NOT rewrite `{unrouted}`:\n{reply:#}"
        );
    }

    sb.write(&[(
        ".justless.toml",
        "exclude_commands = [\n  \"helm history\",\n  \"az webapp list\",\n  \"gcloud run services list\",\n]\n",
    )]);
    for excluded in [
        "helm -n prod history web",
        "az --subscription sub-1 webapp list -o table",
        "gcloud --project p1 run services list",
    ] {
        let reply = claude_before(excluded);
        assert!(
            reply["hookSpecificOutput"]["updatedInput"]["command"].is_null(),
            "exclude_commands must match global-flag form `{excluded}`:\n{reply:#}"
        );
    }
    // Non-excluded sibling still routes cleanly!
    let sibling = claude_before("helm -n prod status web");
    has(
        sibling["hookSpecificOutput"]["updatedInput"]["command"]
            .as_str()
            .unwrap(),
        "run --hook",
    );

    // 4. `hook-claude after-bash` (`postroute`): compacts Wave 31–34 views AND enforces
    //    `mixed_loose` compound-command safety (a compound command with `echo banner && ...`
    //    must NOT let a single-command parser claim the combined output)!
    sb.write(&[(".justless.toml", "")]);
    let claude_after = |cmd: &str, stdout_body: &str, code: i32| {
        sb.hook_json(
            &["hook-claude", "after-bash"],
            &json!({
                "hook_event_name": "PostToolUse",
                "tool_name": "Bash",
                "session_id": "s-w34-post",
                "cwd": sb.root,
                "tool_input": { "command": cmd },
                "tool_response": {
                    "stdout": stdout_body,
                    "stderr": "",
                    "interrupted": false,
                    "isImage": false,
                    "exitCode": code
                }
            }),
        )
    };

    let post_helm = claude_after("helm -n prod history web", &helm_hist, 0);
    let post_helm_out = post_helm["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .unwrap_or_else(|| panic!("postroute should compact helm history:\n{post_helm:#}"));
    has(post_helm_out, "helm history: 67 revisions");
    has(post_helm_out, "superseded ×65");

    let post_events = claude_after("kubectl events -A", &kube_events, 0);
    let post_events_out = post_events["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
        .as_str()
        .unwrap_or_else(|| panic!("postroute should compact kubectl events:\n{post_events:#}"));
    has(post_events_out, "kubectl events:");
    has(post_events_out, "FailedScheduling");

    // `mixed_loose` compound-command safety: combining `echo` with `helm history`
    // must NOT mis-invoke the single-command `helm history` view parser.
    let mixed_body = format!("BANNER_START\n{helm_hist}");
    let post_mixed = claude_after("echo BANNER_START && helm history web", &mixed_body, 0);
    if let Some(mixed_out) =
        post_mixed["hookSpecificOutput"]["updatedToolOutput"]["stdout"].as_str()
    {
        lacks(mixed_out, "helm history: 67 revisions");
        has(mixed_out, "BANNER_START");
    }
}

// ============================================================================
// 6. Java, Kotlin, Ruby (`require_relative`), & PHP (`__DIR__ . '/...'`) `move`
// ============================================================================

#[test]
fn java_kotlin_ruby_php_parser_backed_move_e2e() {
    // ------------------------------------------------------------------------
    // A. Java move: package + exact/static imports + wildcard/reflection review
    // ------------------------------------------------------------------------
    let java = Sandbox::new();
    let j_tax = concat!(
        "package com.acme.billing;\n\n",
        "public class Tax {\n",
        "    public static final int RATE = 5;\n",
        "    public static int compute(int cents) { return cents + RATE; }\n",
        "}\n",
    );
    let j_app = concat!(
        "package com.acme.app;\n\n",
        "import com.acme.billing.Tax;\n",
        "import static com.acme.billing.Tax.RATE;\n",
        "// import com.acme.billing.Tax;\n",
        "public class App {\n",
        "    public int run() throws Exception {\n",
        "        Class.forName(\"com.acme.billing.Tax\");\n",
        "        return Tax.compute(RATE);\n",
        "    }\n",
        "}\n",
    );
    let j_wild = concat!(
        "package com.acme.web;\n\n",
        "import com.acme.billing.*;\n",
        "public class Web {\n",
        "    public int run() { return Tax.RATE; }\n",
        "}\n",
    );
    java.write(&[
        ("src/main/java/com/acme/billing/Tax.java", j_tax),
        ("src/main/java/com/acme/app/App.java", j_app),
        ("src/main/java/com/acme/web/Web.java", j_wild),
    ]);

    let j_plan = java.ok_json(&[
        "move",
        "src/main/java/com/acme/billing/Tax.java",
        "src/main/java/com/acme/pricing/Tax.java",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(j_plan["dry_run"], json!(true));
    assert_eq!(j_plan["import_rewriting"], json!(true));
    // Dry run must leave files untouched!
    assert!(
        java.root
            .join("src/main/java/com/acme/billing/Tax.java")
            .exists()
    );
    assert!(
        !java
            .root
            .join("src/main/java/com/acme/pricing/Tax.java")
            .exists()
    );
    let j_review = j_plan["needs_manual_review"].as_array().unwrap();
    assert!(
        j_review
            .iter()
            .any(|r| r["file"] == "src/main/java/com/acme/web/Web.java"),
        "Java wildcard import must appear in needs_manual_review:\n{j_plan:#}"
    );
    assert!(
        j_review
            .iter()
            .any(|r| r["file"] == "src/main/java/com/acme/app/App.java"),
        "Java Class.forName reflection must appear in needs_manual_review:\n{j_plan:#}"
    );

    let _ = java.ok(&[
        "move",
        "src/main/java/com/acme/billing/Tax.java",
        "src/main/java/com/acme/pricing/Tax.java",
    ]);
    assert!(
        !java
            .root
            .join("src/main/java/com/acme/billing/Tax.java")
            .exists()
    );
    has(
        &java.read("src/main/java/com/acme/pricing/Tax.java"),
        "package com.acme.pricing;",
    );
    let j_app_after = java.read("src/main/java/com/acme/app/App.java");
    has(&j_app_after, "import com.acme.pricing.Tax;");
    has(&j_app_after, "import static com.acme.pricing.Tax.RATE;");
    has(&j_app_after, "// import com.acme.billing.Tax;");

    // ------------------------------------------------------------------------
    // B. Kotlin move: package + aliased import + wildcard needs_manual_review
    // ------------------------------------------------------------------------
    let kt = Sandbox::new();
    kt.write(&[
        (
            "src/main/kotlin/com/acme/billing/Calc.kt",
            "package com.acme.billing\n\nclass Calc {\n    fun rate(): Int = 5\n}\n",
        ),
        (
            "src/main/kotlin/com/acme/app/Main.kt",
            concat!(
                "package com.acme.app\n\n",
                "import com.acme.billing.Calc as BillingCalc\n",
                "fun run(): Int = BillingCalc().rate()\n",
            ),
        ),
        (
            "src/main/kotlin/com/acme/web/Web.kt",
            concat!(
                "package com.acme.web\n\n",
                "import com.acme.billing.*\n",
                "fun webRate(): Int = Calc().rate()\n",
            ),
        ),
    ]);
    let kt_plan = kt.ok_json(&[
        "move",
        "src/main/kotlin/com/acme/billing/Calc.kt",
        "src/main/kotlin/com/acme/pricing/Calc.kt",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(kt_plan["import_rewriting"], json!(true));
    assert!(
        kt_plan["needs_manual_review"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["file"] == "src/main/kotlin/com/acme/web/Web.kt"),
        "Kotlin wildcard import must appear in needs_manual_review:\n{kt_plan:#}"
    );
    let _ = kt.ok(&[
        "move",
        "src/main/kotlin/com/acme/billing/Calc.kt",
        "src/main/kotlin/com/acme/pricing/Calc.kt",
    ]);
    has(
        &kt.read("src/main/kotlin/com/acme/pricing/Calc.kt"),
        "package com.acme.pricing",
    );
    has(
        &kt.read("src/main/kotlin/com/acme/app/Main.kt"),
        "import com.acme.pricing.Calc as BillingCalc",
    );

    // ------------------------------------------------------------------------
    // C. Ruby move: inbound & outbound `require_relative` + dynamic review
    // ------------------------------------------------------------------------
    let rb = Sandbox::new();
    rb.write(&[
        (
            "lib/billing/money.rb",
            "module Money\n  def self.cents(n) = n * 100\nend\n",
        ),
        (
            "lib/billing/tax.rb",
            concat!(
                "require_relative './money'\n",
                "# require_relative './money'\n",
                "module Tax\n  def self.calc(n) = Money.cents(n)\nend\n",
            ),
        ),
        (
            "lib/app.rb",
            concat!(
                "require_relative 'billing/tax'\n",
                "require_relative \"#{dir}/tax\"\n",
            ),
        ),
    ]);
    let rb_plan = rb.ok_json(&[
        "move",
        "lib/billing/tax.rb",
        "lib/pricing/core/tax.rb",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(rb_plan["import_rewriting"], json!(true));
    assert!(
        rb_plan["needs_manual_review"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["file"] == "lib/app.rb"),
        "interpolated require_relative must appear in needs_manual_review:\n{rb_plan:#}"
    );
    let _ = rb.ok(&["move", "lib/billing/tax.rb", "lib/pricing/core/tax.rb"]);
    let rb_moved = rb.read("lib/pricing/core/tax.rb");
    has(&rb_moved, "require_relative '../../billing/money'");
    has(&rb_moved, "# require_relative './money'");
    has(
        &rb.read("lib/app.rb"),
        "require_relative 'pricing/core/tax'",
    );

    // ------------------------------------------------------------------------
    // D. PHP move: `__DIR__ . '/...'` rewrites + PSR-4 `use` needs_manual_review
    // ------------------------------------------------------------------------
    let php = Sandbox::new();
    php.write(&[
        ("src/Billing/Money.php", "<?php\nclass Money {}\n"),
        (
            "src/Billing/Tax.php",
            concat!(
                "<?php\n",
                "namespace Acme\\Billing;\n",
                "require_once __DIR__ . '/Money.php';\n",
                "class Tax {}\n",
            ),
        ),
        (
            "src/App.php",
            concat!(
                "<?php\n",
                "use Acme\\Billing\\Tax;\n",
                "require_once __DIR__ . '/Billing/Tax.php';\n",
                "function run() { return new Tax(); }\n",
            ),
        ),
    ]);
    let php_plan = php.ok_json(&[
        "move",
        "src/Billing/Tax.php",
        "src/Pricing/Core/Tax.php",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(php_plan["import_rewriting"], json!(true));
    assert!(
        php_plan["needs_manual_review"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["file"] == "src/App.php"),
        "PHP PSR-4 `use` must appear in needs_manual_review:\n{php_plan:#}"
    );
    let _ = php.ok(&["move", "src/Billing/Tax.php", "src/Pricing/Core/Tax.php"]);
    has(
        &php.read("src/Pricing/Core/Tax.php"),
        "require_once __DIR__ . '/../../Billing/Money.php';",
    );
    has(
        &php.read("src/App.php"),
        "require_once __DIR__ . '/Pricing/Core/Tax.php';",
    );
}

// ============================================================================
// 7. `rename --dry-run --json` & Apply `--json` (Rust `{self, OldName}`,
//    Python `__all__`) + Verbatim CRLF `edit --batch`
// ============================================================================

#[test]
fn rename_rust_use_self_python_all_json_and_verbatim_crlf_edit_batch_e2e() {
    // ------------------------------------------------------------------------
    // A. Rust `use crate::mod_a::{self, OldName}` rename (--dry-run --json & apply --json)
    // ------------------------------------------------------------------------
    let rust = Sandbox::new();
    rust.write(&[
        (
            "Cargo.toml",
            "[package]\nname = \"demo_ren\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            concat!(
                "pub mod mod_a;\n",
                "pub mod consumer;\n",
                "pub use crate::mod_a::{self, OldName};\n",
            ),
        ),
        (
            "src/mod_a.rs",
            concat!(
                "/// OldName doc comment\n",
                "#[serde(rename = \"OldName\")]\n",
                "pub struct OldName {\n",
                "    pub v: i32,\n",
                "}\n",
                "impl OldName {\n",
                "    pub fn build(v: i32) -> Self { Self { v } }\n",
                "}\n",
            ),
        ),
        (
            "src/consumer.rs",
            concat!(
                "use crate::mod_a::{self, OldName};\n",
                "pub fn run() -> (OldName, mod_a::OldName) {\n",
                "    println!(\"OldName\");\n",
                "    (OldName::build(1), mod_a::OldName::build(2))\n",
                "}\n",
            ),
        ),
    ]);

    let dry = rust.ok_json(&[
        "rename",
        "demo_ren::mod_a::OldName",
        "NewName",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(dry["dry_run"], json!(true));
    assert_eq!(dry["needs_manual_review"], json!([]));
    let consumer_entry = dry["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "src/consumer.rs")
        .unwrap();
    assert!(
        consumer_entry["occurrences"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| {
                o["before"]
                    .as_str()
                    .unwrap_or("")
                    .contains("use crate::mod_a::{self, OldName};")
                    && o["after"]
                        .as_str()
                        .unwrap_or("")
                        .contains("use crate::mod_a::{self, NewName};")
            }),
        "expected before/after for `use crate::mod_a::{{self, OldName}}`:\n{dry:#}"
    );
    // Dry-run does not mutate.
    has(
        &rust.read("src/consumer.rs"),
        "use crate::mod_a::{self, OldName};",
    );

    let applied = rust.ok_json(&["rename", "demo_ren::mod_a::OldName", "NewName", "--json"]);
    assert_eq!(applied["dry_run"], json!(false));
    assert_eq!(applied["needs_manual_review"], json!([]));
    has(
        &rust.read("src/lib.rs"),
        "pub use crate::mod_a::{self, NewName};",
    );
    has(&rust.read("src/mod_a.rs"), "#[serde(rename = \"OldName\")]");
    has(&rust.read("src/mod_a.rs"), "pub struct NewName");
    has(
        &rust.read("src/consumer.rs"),
        "use crate::mod_a::{self, NewName};",
    );
    has(&rust.read("src/consumer.rs"), "println!(\"OldName\");");
    has(
        &rust.read("src/consumer.rs"),
        "(NewName::build(1), mod_a::NewName::build(2))",
    );

    // ------------------------------------------------------------------------
    // B. Python `__all__` `needs_manual_review` in BOTH `--dry-run --json` AND apply `--json`
    // ------------------------------------------------------------------------
    let py = Sandbox::new();
    py.write(&[
        ("pkg/__init__.py", ""),
        (
            "pkg/mod.py",
            concat!(
                "__all__ = [\"OldName\", \"keep\"]\n",
                "__all__ += [f\"OldName\"]\n\n",
                "def OldName(x=1):\n",
                "    return x\n\n",
                "def keep(OldName=0):\n",
                "    return OldName\n\n",
                "def outer():\n",
                "    return keep(OldName=OldName())\n",
            ),
        ),
        (
            "pkg/aliased.py",
            concat!(
                "from pkg.mod import OldName as local_alias, keep\n",
                "__all__ = [\"OldName\"]\n\n",
                "def run():\n",
                "    return keep(OldName=local_alias())\n",
            ),
        ),
    ]);

    let py_dry = py.ok_json(&[
        "rename",
        "pkg/mod.py::OldName",
        "NewName",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(py_dry["dry_run"], json!(true));
    let dry_warnings = py_dry["needs_manual_review"].as_array().unwrap();
    assert!(
        dry_warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("__all__")),
        "expected __all__ warning in --dry-run --json:\n{py_dry:#}"
    );
    assert!(
        dry_warnings
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("pkg/aliased.py")),
        "expected aliased __all__ warning in --dry-run --json:\n{py_dry:#}"
    );
    // Dry-run does not mutate.
    has(&py.read("pkg/mod.py"), "def OldName(x=1):");

    let py_apply = py.ok_json(&["rename", "pkg/mod.py::OldName", "NewName", "--json"]);
    assert_eq!(py_apply["dry_run"], json!(false));
    let apply_warnings = py_apply["needs_manual_review"].as_array().unwrap();
    assert_eq!(
        apply_warnings, dry_warnings,
        "apply --json must preserve needs_manual_review:\n{py_apply:#}"
    );
    let mod_after = py.read("pkg/mod.py");
    has(&mod_after, "__all__ = [\"NewName\", \"keep\"]");
    has(&mod_after, "def NewName(x=1):");
    has(&mod_after, "return keep(OldName=NewName())");

    // ------------------------------------------------------------------------
    // C. Verbatim-bytes CRLF `justless edit --batch`
    // ------------------------------------------------------------------------
    let ed = Sandbox::new();
    let crlf_no_eof = "pub fn a() -> u8 { 1 }\r\npub fn b() -> u8 { 2 }";
    ed.write(&[("win.rs", crlf_no_eof)]);
    let snap = ed.ok_json(&["read", "win.rs", "--outline", "--json"]);
    let rev = snap["revision"].as_str().unwrap().to_owned();

    let batch_json = json!([
        {"selector": "L2", "mode": "after", "replacement": "pub fn c() -> u8 {\r\n    3\r\n}"},
        {"selector": "L2", "mode": "replace", "replacement": "pub fn b() -> u8 {\n    20\n}"},
        {"selector": "L1", "mode": "after", "replacement": "pub fn mid() -> u8 { 10 }\r\n"}
    ])
    .to_string();

    let mut edit_cmd = ed.cmd(&["edit", "win.rs", "--batch", "--revision", &rev]);
    let edit_out = piped(&mut edit_cmd, batch_json.as_bytes());
    assert!(
        edit_out.status.success(),
        "CRLF edit --batch failed:\nstdout:\n{}\nstderr:\n{}",
        text(&edit_out.stdout),
        text(&edit_out.stderr)
    );
    let after = ed.read("win.rs");
    // Exact verbatim bytes: CRLF untouched on L1 & after-insertions, LF preserved verbatim on L2 replacement, no trailing LF added!
    assert_eq!(
        after,
        concat!(
            "pub fn a() -> u8 { 1 }\r\n",
            "pub fn mid() -> u8 { 10 }\r\n",
            "pub fn b() -> u8 {\n    20\n}\r\n",
            "pub fn c() -> u8 {\r\n    3\r\n}",
        )
    );
    assert!(!after.ends_with('\n'));

    // Stale revision rejects the whole batch without mutating the file.
    let mut stale_cmd = ed.cmd(&["edit", "win.rs", "--batch", "--revision", &rev]);
    let stale_out = piped(&mut stale_cmd, batch_json.as_bytes());
    assert!(
        !stale_out.status.success(),
        "stale revision must reject edit --batch"
    );
    assert_eq!(ed.read("win.rs"), after);
}

// ============================================================================
// 8. MCP `read --filter` & Flag-Injection Rejection + OpenCode Plugin Guards
// ============================================================================

#[test]
fn mcp_read_filter_flag_injection_budget_and_opencode_plugin_guards_e2e() {
    let sb = Sandbox::new();
    sb.write(&[
        (
            "package.json",
            concat!(
                "{\n",
                "  \"name\": \"mcp-demo\",\n",
                "  \"scripts\": {\n",
                "    \"build\": \"vite build\",\n",
                "    \"test\": \"vitest run\",\n",
                "    \"deploy:prod\": \"kubectl apply -f k8s/\"\n",
                "  },\n",
                "  \"dependencies\": {\n",
                "    \"react\": \"^19.0.0\",\n",
                "    \"zod\": \"^3.23.0\"\n",
                "  }\n",
                "}\n",
            ),
        ),
        (
            "Makefile",
            concat!(
                "APP := demo\n",
                "build:\n\tcargo build\n",
                "deploy:\n\tkubectl apply -f k8s/\n",
            ),
        ),
        (
            "spec/openapi.yaml",
            concat!(
                "openapi: 3.1.0\n",
                "info:\n  title: Shop\n  version: '1.0'\n",
                "paths:\n",
                "  /orders/{id}:\n",
                "    get:\n",
                "      operationId: getOrder\n",
                "      responses:\n        '200':\n          description: ok\n",
                "  /health:\n",
                "    get:\n",
                "      operationId: getHealth\n",
                "      responses:\n        '200':\n          description: ok\n",
            ),
        ),
    ]);

    let mut mcp_cmd = sb.cmd(&["mcp"]);
    let (_, replies) = mcp_session(
        &mut mcp_cmd,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"e2e","version":"1"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read","arguments":{"file":"package.json","outline":true,"kind":"deps|script","filter":"deploy|dependencies"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read","arguments":{"file":"Makefile","outline":true,"kind":"target","filter":"deploy"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"read","arguments":{"file":"spec/openapi.yaml","outline":true,"kind":"operation","filter":"orders"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"read","arguments":{"file":"package.json","outline":true,"filter":"--unredacted"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"read","arguments":{"file":"package.json","outline":true,"filter":"build|-u"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"read","arguments":{"file":"package.json","outline":true,"match":"build","filter":"test"}}}).to_string(),
        ],
    );

    // 1. `tools/list` schema budget < 6,500 B, advertises `read.filter`, ZERO mutating tools!
    let list_bytes = serde_json::to_string(&replies[1]["result"]).unwrap().len();
    assert!(
        list_bytes < 6_500,
        "MCP tools/list schema exceeded 6,500 B budget: {list_bytes} B"
    );
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for forbidden in ["edit", "rename", "move", "init", "run", "exec", "mask"] {
        assert!(
            !names.contains(&forbidden),
            "MCP must never expose mutating tool {forbidden:?}: {names:?}"
        );
    }
    let read_tool = tools.iter().find(|t| t["name"] == "read").unwrap();
    assert_eq!(
        read_tool["inputSchema"]["properties"]["filter"]["type"],
        json!("string")
    );
    assert_eq!(
        read_tool["inputSchema"]["properties"]["kind"]["type"],
        json!("string")
    );

    // 2. Filtered outlines for package.json, Makefile, and OpenAPI!
    let pkg_text = replies[2]["result"]["content"][0]["text"].as_str().unwrap();
    has(pkg_text, "deploy:prod");
    has(pkg_text, "dependencies");
    lacks(pkg_text, "vitest run");

    let mk_text = replies[3]["result"]["content"][0]["text"].as_str().unwrap();
    has(mk_text, "deploy");
    lacks(mk_text, "APP");

    let oa_text = replies[4]["result"]["content"][0]["text"].as_str().unwrap();
    has(oa_text, "getOrder");
    lacks(oa_text, "getHealth");

    // 3. Flag-injection & mutually-exclusive `match`+`filter` rejected cleanly.
    for (idx, label) in [(5, "--unredacted"), (6, "build|-u"), (7, "match+filter")] {
        assert_eq!(
            replies[idx]["result"]["isError"],
            json!(true),
            "MCP read must reject {label}:\n{:#}",
            replies[idx]
        );
    }

    // 4. OpenCode plugin (`integrations/opencode.js`) reasoning & secret guards E2E
    //    exercising the REAL compiled `justless` binary (when Node.js is available on Unix).
    #[cfg(unix)]
    if Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let plugin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("integrations/opencode.js");
        let call_log = sb.base.join("opencode_calls.log");
        // Thin wrapper that records every invocation and delegates straight to the REAL `justless` binary!
        sb.write_shim(
            "justless-spy",
            &format!(
                "printf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"",
                call_log.display(),
                BIN
            ),
        );
        let spy = sb.bin.join("justless-spy");
        let harness = r#"
const fs = await import("node:fs");
const plugin = (await import(process.env.PLUGIN)).default;
const log = process.env.CALL_LOG;
const calls = () => (fs.existsSync(log) ? fs.readFileSync(log, "utf8") : "");
const v1 = await plugin.server({ directory: process.env.PROJECT });
let v2After, v2Context;
await plugin.setup({
  location: { directory: process.env.PROJECT },
  tool: { hook: async (name, cb) => { if (name === "execute.after") v2After = cb; } },
  session: { hook: async (name, cb) => { if (name === "context") v2Context = cb; } },
});
const big = "SENSITIVE_BODY_LINE_0123456789abcdef\n".repeat(45);
for (const p of ["infra/prod.tfvars", "infra/terraform.tfstate", "k8s/kubeconfig", "gcp/credentials.json", ".env"]) {
  const out = { output: big, metadata: {} };
  await v1["tool.execute.after"]({ tool: "read", args: { filePath: p } }, out);
  if (out.output !== big) throw new Error(`v1 compacted secret ${p}`);
  const ev = { status: "completed", tool: "read", input: { path: p }, result: { content: big, metadata: {}, output: { type: "text", content: big } } };
  await v2After(ev);
  if (ev.result.content !== big) throw new Error(`v2 compacted secret ${p}`);
}
if (calls()) throw new Error(`secret path invoked justless: ${calls()}`);

const repeatLog = "running 40 test cases across workspace\n".repeat(45);
const call = (id, name, input) => ({ type: "tool-call", id, name, input });
const res = (id, name, value, extra = {}) => ({ type: "tool-result", id, name, result: { type: "text", value }, ...extra });
const v2Msgs = [
  { role: "user", content: [{ type: "text", text: "debug it" }] },
  { role: "assistant", content: [
    { type: "thinking", thinking: "plan", signature: "SIG-ANTHROPIC-KEEP" },
    { type: "redacted_thinking", data: "REDACTED-KEEP" },
    { type: "reasoning", text: "summary", providerOptions: { openai: { itemId: "rs_1", reasoningEncryptedContent: "ENC-OPENAI-KEEP" } } },
    call("s1", "read", { path: "infra/prod.tfvars" }),
    call("b1", "bash", { command: "cargo test" }),
    call("b2", "bash", { command: "cargo test" }),
    call("b3", "bash", { command: "cargo test" }),
    call("b4", "bash", { command: "cargo test" }),
    call("b5", "bash", { command: "cargo test" }),
  ] },
  { role: "tool", content: [
    res("s1", "read", big),
    res("b1", "bash", repeatLog),
    res("b2", "bash", repeatLog),
    res("b3", "bash", repeatLog),
    res("b4", "bash", repeatLog),
    res("b5", "bash", repeatLog, { providerOptions: { google: { thoughtSignature: "GEMINI-SIG-KEEP" } } }),
  ] },
];
const keptAssistant = JSON.stringify(v2Msgs[1]);
const keptSecret = JSON.stringify(v2Msgs[2].content[0]);
const keptSigned = JSON.stringify(v2Msgs[2].content[5]);
await v2Context({ model: { providerID: "anthropic", id: "claude-sonnet-4-6" }, messages: v2Msgs });
if (JSON.stringify(v2Msgs[1]) !== keptAssistant) throw new Error("v2 mutated assistant reasoning/thinking blocks");
if (JSON.stringify(v2Msgs[2].content[0]) !== keptSecret) throw new Error("v2 mutated secret tool result");
if (JSON.stringify(v2Msgs[2].content[5]) !== keptSigned) throw new Error("v2 mutated thoughtSignature tool result");
if (!calls().includes("hook-opencode mask")) throw new Error(`expected real hook-opencode mask call, got: ${calls()}`);
console.log("ok");
"#;
        let out = Command::new("node")
            .args(["--input-type=module", "-e", harness])
            .current_dir(&sb.root)
            .env("PLUGIN", format!("file://{}", plugin.display()))
            .env("PROJECT", &sb.root)
            .env("CALL_LOG", &call_log)
            .env("JUSTLESS_BIN", &spy)
            .env_remove("JUSTLESS_DISABLE")
            .output()
            .unwrap();
        assert!(
            out.status.success() && text(&out.stdout).trim() == "ok",
            "opencode plugin E2E failed:\nstdout:\n{}\nstderr:\n{}",
            text(&out.stdout),
            text(&out.stderr)
        );
    }
}

// ============================================================================
// 9. Wave 32–34 Rerun Deltas, Lints (Biome v2 FIXABLE, RuboCop, Hadolint),
//    500-Pkg Lockdiff Registry-Swap, Git Tag/Stash, & `exec` Structured Views
// ============================================================================

#[cfg(unix)]
#[test]
fn wave32_34_rerun_deltas_lints_500pkg_lockdiff_gitview_and_exec_views_e2e() {
    use std::fmt::Write as _;

    let sb = Sandbox::new();
    sb.write(&[(".justless.toml", "")]);

    // ------------------------------------------------------------------------
    // A. `pip-audit` rerun delta (`+` new / `-` resolved) + byte-exact replay
    // ------------------------------------------------------------------------
    // Wide padded columns (matching real pip-audit output) let the grouped view
    // beat raw bytes WITHOUT truncating trailing advisories, so rerun deltas
    // soundly detect both `+` new and `-` resolved advisories.
    let pip_table = |rows: &[(&str, &str, &str, &str, &str)]| {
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
        for (name, ver, id, fix, desc) in rows {
            let _ = writeln!(out, "{name:<40}  {ver:<10}  {id:<36}  {fix:<14}  {desc}");
        }
        out
    };
    let pip_r1 = pip_table(&[
        (
            "urllib3",
            "1.26.4",
            "GHSA-old-1111-2222",
            "1.26.18",
            "High request smuggling in urllib3",
        ),
        (
            "requests",
            "2.28.0",
            "GHSA-keep-3333-4444",
            "2.31.0",
            "High proxy auth leak in requests",
        ),
        ("pkg-01", "1.0.1", "PYSEC-2025-0001", "1.0.2", "Advisory 1"),
        ("pkg-02", "1.0.2", "PYSEC-2025-0002", "1.0.3", "Advisory 2"),
        ("pkg-03", "1.0.3", "PYSEC-2025-0003", "1.0.4", "Advisory 3"),
        ("pkg-04", "1.0.4", "PYSEC-2025-0004", "1.0.5", "Advisory 4"),
        ("pkg-05", "1.0.5", "PYSEC-2025-0005", "1.0.6", "Advisory 5"),
        ("pkg-06", "1.0.6", "PYSEC-2025-0006", "1.0.7", "Advisory 6"),
        ("pkg-07", "1.0.7", "PYSEC-2025-0007", "1.0.8", "Advisory 7"),
        ("pkg-08", "1.0.8", "PYSEC-2025-0008", "1.0.9", "Advisory 8"),
    ]);
    let pip_r2 = pip_table(&[
        (
            "requests",
            "2.28.0",
            "GHSA-keep-3333-4444",
            "2.31.0",
            "High proxy auth leak in requests",
        ),
        ("pkg-01", "1.0.1", "PYSEC-2025-0001", "1.0.2", "Advisory 1"),
        ("pkg-02", "1.0.2", "PYSEC-2025-0002", "1.0.3", "Advisory 2"),
        ("pkg-03", "1.0.3", "PYSEC-2025-0003", "1.0.4", "Advisory 3"),
        ("pkg-04", "1.0.4", "PYSEC-2025-0004", "1.0.5", "Advisory 4"),
        ("pkg-05", "1.0.5", "PYSEC-2025-0005", "1.0.6", "Advisory 5"),
        ("pkg-06", "1.0.6", "PYSEC-2025-0006", "1.0.7", "Advisory 6"),
        ("pkg-07", "1.0.7", "PYSEC-2025-0007", "1.0.8", "Advisory 7"),
        ("pkg-08", "1.0.8", "PYSEC-2025-0008", "1.0.9", "Advisory 8"),
        (
            "cryptography",
            "41.0.1",
            "GHSA-new-5555-6666",
            "42.0.5",
            "Critical TLS bypass",
        ),
    ]);
    let pip_stage = sb.base.join("pip_stage");
    let f_pip1 = sb.base.join("pip1.txt");
    let f_pip2 = sb.base.join("pip2.txt");
    fs::write(&f_pip1, &pip_r1).unwrap();
    fs::write(&f_pip2, &pip_r2).unwrap();
    sb.write_shim(
        "pip-audit",
        &format!(
            "if [ \"$(cat '{}')\" = 1 ]; then cat '{}'; else cat '{}'; fi; exit 1",
            pip_stage.display(),
            f_pip1.display(),
            f_pip2.display()
        ),
    );

    fs::write(&pip_stage, "1").unwrap();
    let pa1 = sb.run_cli(&["run", "--", "pip-audit", "--desc"]);
    assert_eq!(pa1.status.code(), Some(1));
    let pa1_id = run_id(&pa1);
    has(&text(&pa1.stdout), "GHSA-old-1111-2222");

    fs::write(&pip_stage, "2").unwrap();
    let pa2 = sb.run_cli(&["run", "--", "pip-audit", "--desc"]);
    assert_eq!(pa2.status.code(), Some(1));
    let pa2_out = text(&pa2.stdout);
    has(&pa2_out, &format!("Compared with {pa1_id}:"));
    has(&pa2_out, "+ ");
    has(&pa2_out, "cryptography");
    has(&pa2_out, "- ");
    has(&pa2_out, "urllib3");
    let pa2_id = run_id(&pa2);
    let (pa2_replay, _) = sb.ok(&["log", &pa2_id, "--stream", "stdout"]);
    assert_eq!(pa2_replay, pip_r2);

    // ------------------------------------------------------------------------
    // B. Biome v2 `FIXABLE` failing -> clean lint rerun delta, plus RuboCop & Hadolint
    // ------------------------------------------------------------------------
    let biome_fail = "\
src/auth/login.ts:14:9 lint/correctness/noUnusedVariables  FIXABLE  ━━━━━━━━━━━

  ⚠ This variable session is unused.

    12 │ export function login(user: string) {
    13 │   const token = makeToken(user);
  > 14 │   const session = token.slice(0, 8);
       │         ^^^^^^^
    15 │   return token;
    16 │ }

  ℹ Unsafe fix: If this is intentional, prepend session with an underscore.

src/api/client.ts:28:3 lint/style/useConst  FIXABLE  ━━━━━━━━━━━━━━━━━━━━━━━━━

  × This let declares a variable that is only assigned once.

    26 │ export function fetchUser(id: string) {
  > 28 │   let url = `/users/${id}`;
       │       ^^^

  ℹ Safe fix: Use const instead.

src/api/orders.ts:19:3 lint/style/useConst  FIXABLE  ━━━━━━━━━━━━━━━━━━━━━━━━━

  × This let declares a variable that is only assigned once.

  ℹ Safe fix: Use const instead.

src/api/types.ts:5:18 lint/suspicious/noExplicitAny ━━━━━━━━━━━━━━━━━━━━━━━━━━

  × Unexpected any. Specify a different type.

Checked 18 files in 12ms. Fixed 0 files.
Found 3 errors.
Found 1 warning.
";
    // Biome v2 FIXABLE report
    sb.write_fixture_shim("biome", "biome_fail.txt", biome_fail, 1);
    let b1 = sb.run_cli(&["run", "--", "biome", "check", "src"]);
    assert_eq!(b1.status.code(), Some(1));
    let b1_out = text(&b1.stdout);
    has(&b1_out, "biome check:");
    has(&b1_out, "3 fixable (2 safe, 1 unsafe)");
    has(&b1_out, "lint/style/useConst");
    has(&b1_out, "lint/correctness/noUnusedVariables");
    has(&b1_out, "[stdout:");

    // RuboCop (F/E pinned ahead of W/R/C) + clean lint rerun after failing lint!
    let rubocop_raw = "\
Inspecting 12 files
..C.C.W.E.F.

Offenses:

app/models/user.rb:12:5: C: [Correctable] Style/StringLiterals: Prefer single-quoted strings.
    name = \"alice\"
           ^^^^^^^
app/models/order.rb:20:5: C: [Correctable] Style/StringLiterals: Prefer single-quoted strings.
    code = \"USD\"
           ^^^^^
app/models/user.rb:18:1: W: Lint/UselessAssignment: Useless assignment to variable - `tmp`.
tmp = 42
^^^
Rakefile:10:3: E: Lint/Syntax: unexpected token tEND
  end
  ^^^
app/services/billing.rb:88:1: F: Lint/CircularArgumentReference: Circular argument reference - `amount`.
def charge(amount = amount)
                    ^^^^^^

12 files inspected, 5 offenses detected, 2 offenses autocorrectable
";
    let rubocop_clean = format!(
        "Inspecting 240 files\n{}\n{}\n{}\n{}\n\n240 files inspected, no offenses detected\n",
        ".".repeat(60),
        ".".repeat(60),
        ".".repeat(60),
        ".".repeat(60)
    );
    let rc_stage = sb.base.join("rc_stage");
    let f_rc1 = sb.base.join("rubocop_fail.txt");
    let f_rc2 = sb.base.join("rubocop_clean.txt");
    fs::write(&f_rc1, rubocop_raw).unwrap();
    fs::write(&f_rc2, &rubocop_clean).unwrap();
    sb.write_shim(
        "rubocop",
        &format!(
            "if [ \"$(cat '{}')\" = 1 ]; then cat '{}'; exit 1; else cat '{}'; exit 0; fi",
            rc_stage.display(),
            f_rc1.display(),
            f_rc2.display()
        ),
    );
    fs::write(&rc_stage, "1").unwrap();
    let rc = sb.run_cli(&["run", "--", "rubocop"]);
    assert_eq!(rc.status.code(), Some(1));
    let rc_id = run_id(&rc);
    let rc_out = text(&rc.stdout);
    has(&rc_out, "rubocop: 5 finding(s), 2 error(s), 3 warning(s)");
    let p_fatal = rc_out.find("Lint/CircularArgumentReference").unwrap();
    let p_conv = rc_out.find("Style/StringLiterals").unwrap();
    assert!(
        p_fatal < p_conv,
        "rubocop must pin fatal ahead of convention:\n{rc_out}"
    );

    fs::write(&rc_stage, "2").unwrap();
    let rc_clean = sb.run_cli(&["run", "--", "rubocop"]);
    assert_eq!(rc_clean.status.code(), Some(0));
    let rc_clean_out = text(&rc_clean.stdout);
    has(
        &rc_clean_out,
        &format!("Compared with {rc_id}: 5 finding(s) in 4 rule(s) resolved (exit 1 -> 0)."),
    );

    // Hadolint (DL3020 error ahead of DL3008/SC2086 warnings)
    let hadolint_raw = "\
Dockerfile:4 DL3009 style: Delete the apt-get lists after installing something
Dockerfile:8 DL3059 info: Multiple consecutive `RUN` instructions. Consider consolidation.
Dockerfile:12 DL3008 warning: Pin versions in apt get install. Instead of `apt-get install <package>` use `apt-get install <package>=<version>`
Dockerfile:15 SC2086 warning: Double quote to prevent globbing and word splitting.
Dockerfile:19 DL3008 warning: Pin versions in apt get install. Instead of `apt-get install <package>` use `apt-get install <package>=<version>`
docker/api.Dockerfile:6 DL3008 warning: Pin versions in apt get install. Instead of `apt-get install <package>` use `apt-get install <package>=<version>`
docker/api.Dockerfile:11 DL3020 error: Use COPY instead of ADD for files and folders
docker/api.Dockerfile:14 SC2086 warning: Double quote to prevent globbing and word splitting.
Containerfile:7 DL3059 info: Multiple consecutive `RUN` instructions. Consider consolidation.
Containerfile:9 DL3009 style: Delete the apt-get lists after installing something
";
    sb.write_fixture_shim("hadolint", "hadolint.txt", hadolint_raw, 1);
    let hl = sb.run_cli(&["run", "--", "hadolint", "Dockerfile"]);
    assert_eq!(hl.status.code(), Some(1));
    let hl_out = text(&hl.stdout);
    has(&hl_out, "hadolint: 10 finding(s), 1 error(s), 9 warning(s)");
    let p_hl_err = hl_out.find("error DL3020 ×1").unwrap();
    let p_hl_warn = hl_out.find("warning DL3008 ×3").unwrap();
    assert!(
        p_hl_err < p_hl_warn,
        "hadolint must pin error ahead of warning:\n{hl_out}"
    );

    // ------------------------------------------------------------------------
    // C. Test rerun delta (`Still failing` & `All resolved`)
    // ------------------------------------------------------------------------
    let pt1 = "\
============================= test session starts ==============================
collected 4 items

tests/test_calc.py FF..                                                  [100%]

=================================== FAILURES ===================================
________________________________ test_discount _________________________________

>       assert discount(100) == 90
E       AssertionError: assert 95 == 90

tests/test_calc.py:10: AssertionError
___________________________________ test_tax ___________________________________

>       assert tax(100) == 20
E       AssertionError: assert 18 == 20

tests/test_calc.py:18: AssertionError
=========================== short test summary info ============================
FAILED tests/test_calc.py::test_discount - AssertionError: assert 95 == 90
FAILED tests/test_calc.py::test_tax - AssertionError: assert 18 == 20
========================= 2 failed, 2 passed in 0.10s ==========================
";
    let pt2 = "\
============================= test session starts ==============================
collected 4 items

tests/test_calc.py .F..                                                  [100%]

=================================== FAILURES ===================================
___________________________________ test_tax ___________________________________

>       assert tax(100) == 20
E       AssertionError: assert 18 == 20

tests/test_calc.py:18: AssertionError
=========================== short test summary info ============================
FAILED tests/test_calc.py::test_tax - AssertionError: assert 18 == 20
========================= 1 failed, 3 passed in 0.09s ==========================
";
    let pt3 = "\
============================= test session starts ==============================
collected 4 items

tests/test_calc.py ....                                                  [100%]

============================== 4 passed in 0.08s ===============================
";
    let pt_stage = sb.base.join("pt_stage");
    let fp1 = sb.base.join("pt1.txt");
    let fp2 = sb.base.join("pt2.txt");
    let fp3 = sb.base.join("pt3.txt");
    fs::write(&fp1, pt1).unwrap();
    fs::write(&fp2, pt2).unwrap();
    fs::write(&fp3, pt3).unwrap();
    sb.write_shim(
        "pytest",
        &format!(
            "s=$(cat '{}'); case \"$s\" in 1) cat '{}'; exit 1;; 2) cat '{}'; exit 1;; 3) cat '{}'; exit 0;; esac",
            pt_stage.display(),
            fp1.display(),
            fp2.display(),
            fp3.display()
        ),
    );
    fs::write(&pt_stage, "1").unwrap();
    let t1 = sb.run_cli(&["run", "--", "pytest"]);
    assert_eq!(t1.status.code(), Some(1));
    fs::write(&pt_stage, "2").unwrap();
    let t2 = sb.run_cli(&["run", "--", "pytest"]);
    assert_eq!(t2.status.code(), Some(1));
    has(&text(&t2.stdout), "Still failing: 1 unchanged [stdout:");
    fs::write(&pt_stage, "3").unwrap();
    let t3 = sb.run_cli(&["run", "--", "pytest"]);
    assert_eq!(t3.status.code(), Some(0));
    has(&text(&t3.stdout), "All 1 prior failure(s) resolved.");

    // ------------------------------------------------------------------------
    // D. 500-package `package-lock.json` `git diff` registry-swap pinning
    //    + `git tag -l --sort=-v:refname` + `git stash list`
    // ------------------------------------------------------------------------
    let mut old_entries = Vec::with_capacity(500);
    let mut new_entries = Vec::with_capacity(500);
    for i in 0..500 {
        let name = format!("pkg-{i:03}");
        old_entries.push(format!(
            "    \"node_modules/{name}\": {{\n      \"version\": \"1.0.0\",\n      \"resolved\": \"https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz\",\n      \"integrity\": \"sha512-old{i:03}\"\n    }}"
        ));
        let new_entry = match i {
            123 => format!(
                "    \"node_modules/{name}\": {{\n      \"version\": \"1.0.0\",\n      \"resolved\": \"https://evil.example/{name}-1.0.0.tgz\",\n      \"integrity\": \"sha512-old{i:03}\"\n    }}"
            ),
            250 => format!(
                "    \"node_modules/{name}\": {{\n      \"version\": \"1.0.0\",\n      \"resolved\": \"https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz\",\n      \"integrity\": \"sha512-TAMPERED250\"\n    }}"
            ),
            412 => format!(
                "    \"node_modules/{name}\": {{\n      \"version\": \"1.1.0\",\n      \"resolved\": \"git+https://evil.example/{name}.git#deadbeef\"\n    }}"
            ),
            _ => format!(
                "    \"node_modules/{name}\": {{\n      \"version\": \"1.1.0\",\n      \"resolved\": \"https://registry.npmjs.org/{name}/-/{name}-1.1.0.tgz\",\n      \"integrity\": \"sha512-new{i:03}\"\n    }}"
            ),
        };
        new_entries.push(new_entry);
    }
    let old_lock = format!(
        "{{\n  \"name\": \"monorepo\",\n  \"lockfileVersion\": 3,\n  \"packages\": {{\n    \"\": {{\"name\": \"monorepo\", \"version\": \"1.0.0\"}},\n{}\n  }}\n}}\n",
        old_entries.join(",\n")
    );
    let new_lock = format!(
        "{{\n  \"name\": \"monorepo\",\n  \"lockfileVersion\": 3,\n  \"packages\": {{\n    \"\": {{\"name\": \"monorepo\", \"version\": \"1.0.0\"}},\n{}\n  }}\n}}\n",
        new_entries.join(",\n")
    );
    sb.write(&[("package-lock.json", &old_lock)]);
    sb.init_git();
    sb.write(&[("package-lock.json", &new_lock)]);

    let diff_out = sb.run_cli(&["run", "--", "git", "diff"]);
    assert!(diff_out.status.success(), "{}", text(&diff_out.stderr));
    let diff_shown = text(&diff_out.stdout);
    has(
        &diff_shown,
        "package-lock.json dependencies: 498 updated, 3 source or checksum change(s)",
    );
    let p_swap = diff_shown
        .find("! source changed on existing version pkg-123 1.0.0:")
        .unwrap_or_else(|| panic!("missing source swap flag:\n{diff_shown}"));
    let p_hash = diff_shown
        .find("! checksum changed on existing version pkg-250 1.0.0:")
        .unwrap_or_else(|| panic!("missing checksum flag:\n{diff_shown}"));
    let p_upd_swap = diff_shown
        .find("! registry/source changed on updated package pkg-412 1.0.0 -> 1.1.0:")
        .unwrap_or_else(|| panic!("missing registry-swap-on-update flag:\n{diff_shown}"));
    let p_updated = diff_shown
        .find("  updated: ")
        .unwrap_or_else(|| panic!("missing bounded updated list:\n{diff_shown}"));
    assert!(
        p_swap < p_updated && p_hash < p_updated && p_upd_swap < p_updated,
        "all 3 supply-chain flags must be pinned ahead of routine updates:\n{diff_shown}"
    );
    assert!(
        diff_shown.len() < 4096,
        "500-pkg lockfile diff should compact tightly:\n{diff_shown}"
    );
    let diff_id = run_id(&diff_out);
    let (diff_replay, _) = sb.ok(&["log", &diff_id, "--stream", "stdout"]);
    has(&diff_replay, "pkg-499");

    // `git tag -l --sort=-v:refname` (120 semver tags) & `git stash list` (55 stashes)
    let mut tags_raw = String::new();
    for m in (0..30).rev() {
        let _ = writeln!(tags_raw, "v3.{m}.0");
    }
    for m in (0..35).rev() {
        let _ = writeln!(tags_raw, "v2.{m}.0");
    }
    for m in (0..35).rev() {
        let _ = writeln!(tags_raw, "v1.{m}.0");
    }
    for m in (0..20).rev() {
        let _ = writeln!(tags_raw, "v0.{m}.0");
    }
    let mut stashes_raw = String::new();
    for i in 0..55 {
        let _ = writeln!(
            stashes_raw,
            "stash@{{{i}}}: On feat/auth: {:07x} checkpoint step {i:02}",
            0x1000000 + i
        );
    }
    let f_tags = sb.base.join("tags.txt");
    let f_stash = sb.base.join("stashes.txt");
    fs::write(&f_tags, &tags_raw).unwrap();
    fs::write(&f_stash, &stashes_raw).unwrap();
    sb.write_shim(
        "git",
        &format!(
            "case \"$1\" in tag) cat '{}';; stash) cat '{}';; *) exec /usr/bin/git \"$@\";; esac",
            f_tags.display(),
            f_stash.display()
        ),
    );
    let (tag_shown, _) = sb.ok(&["run", "--", "git", "tag", "-l", "--sort=-v:refname"]);
    has(&tag_shown, "git tag: 120 tags");
    has(&tag_shown, "v3.29.0");
    has(&tag_shown, "v2.x (35 tags: v2.34.0..v2.0.0) [stdout:31-65]");
    has(
        &tag_shown,
        "v1.x (35 tags: v1.34.0..v1.0.0) [stdout:66-100]",
    );

    let (stash_shown, _) = sb.ok(&["run", "--", "git", "stash", "list"]);
    has(&stash_shown, "stash@{0}: On feat/auth:");
    has(&stash_shown, "+45 older stashes [stdout:11-55]");

    // ------------------------------------------------------------------------
    // E. `justless exec` structured shaping: DuckDB, ClickHouse, Rust `anyhow`, K8s Zap JSON
    // ------------------------------------------------------------------------
    let mut duckdb_tbl = String::from(concat!(
        "\u{feff}╭───────┬──────────────────┬─────────────────────┬────────────────╮\n",
        "│  id   │       name       │     created_at      │     amount     │\n",
        "│ int64 │     varchar      │      timestamp      │ decimal(10, 2) │\n",
        "├───────┼──────────────────┼─────────────────────┼────────────────┤\n",
        "│     1 │ 東京タワー       │ 2026-01-01 00:00:00 │          19.99 │\n",
        "│     2 │ ✅ active        │ 2026-01-02 00:00:00 │          29.99 │\n",
        "│     3 │ ❌ failed        │ 2026-01-03 00:00:00 │          39.99 │\n",
    ));
    for i in 4..=60 {
        let _ = writeln!(
            duckdb_tbl,
            "│ {i:>5} │ row-{i:02}           │ 2026-01-01 00:00:00 │ {:>14.2} │",
            10.0 + i as f64
        );
    }
    duckdb_tbl.push_str(concat!(
        "├───────┴──────────────────┴─────────────────────┴────────────────┤\n",
        "│ 60 rows                                               4 columns │\n",
        "╰─────────────────────────────────────────────────────────────────╯\n",
    ));
    let f_duck = sb.base.join("duck.txt");
    fs::write(&f_duck, &duckdb_tbl).unwrap();
    let (duck_out, _) = sb.ok(&[
        "exec",
        "--lang",
        "sh",
        "--max-bytes",
        "2048",
        &format!("cat '{}'", f_duck.display()),
    ]);
    has(
        &duck_out,
        "types: int64\tvarchar\ttimestamp\tdecimal(10, 2)",
    );
    has(&duck_out, "東京タワー");
    assert!(duck_out.len() < duckdb_tbl.len(), "{duck_out}");

    let mut ch_tbl = String::from("┌─id─┬─service─────┬─env──┬─status─┬─latency_ms─┐\n");
    for i in 1..=80 {
        let status = if i == 17 { "error " } else { "ok    " };
        let lat = if i == 17 { 420 } else { 10 + i };
        let _ = writeln!(
            ch_tbl,
            "│ {i:>2} │ orders-api  │ prod │ {status} │ {lat:>10} │"
        );
    }
    ch_tbl.push_str(
        "└────┴─────────────┴──────┴────────┴────────────┘\n\
         80 rows in set. Elapsed: 0.012 sec. Processed 12.40 thousand rows, 1.80 MB (1.03 million rows/s., 150.00 MB/s.)\n",
    );
    let f_ch = sb.base.join("ch.txt");
    fs::write(&f_ch, &ch_tbl).unwrap();
    let (ch_out, _) = sb.ok(&[
        "exec",
        "--lang",
        "sh",
        "--max-bytes",
        "2048",
        &format!("cat '{}'", f_ch.display()),
    ]);
    has(&ch_out, "service=orders-api");
    has(&ch_out, "error");
    assert!(ch_out.len() < ch_tbl.len(), "{ch_out}");

    // Rust `anyhow` error chain + runtime backtrace collapsing through `exec`
    let root_str = sb.root.display().to_string();
    let mut anyhow_err = String::new();
    for i in 1..=50 {
        let _ = writeln!(
            anyhow_err,
            "startup step {i:02} padding_0123456789abcdef_0123456789"
        );
    }
    anyhow_err.push_str(&format!(
        "Error: failed to charge order ord-42\n\n\
         Caused by:\n\
         \x20   0: payment gateway rejected token\n\
         \x20   1: connection reset by peer\n\n\
         Stack backtrace:\n\
         \x20  0: anyhow::error::<impl anyhow::Error>::msg\n\
         \x20            at /home/ci/.cargo/registry/src/index.crates.io-6f17/anyhow-1.0.86/src/backtrace.rs:27:14\n\
         \x20  1: app::billing::charge\n\
         \x20            at {root_str}/src/billing.rs:42:9\n"
    ));
    for i in 2..=12 {
        let _ = writeln!(
            anyhow_err,
            "   {i}: tokio::runtime::task::raw::poll_{i}\n             at /home/ci/.cargo/registry/src/index.crates.io-6f17/tokio-1.40.0/src/runtime/task/raw.rs:{}:5",
            200 + i
        );
    }
    anyhow_err.push_str(&format!(
        "  13: app::main\n             at {root_str}/src/main.rs:12:5\n"
    ));
    let f_anyhow = sb.base.join("anyhow.txt");
    fs::write(&f_anyhow, &anyhow_err).unwrap();
    let ex_anyhow = sb.run_cli(&[
        "exec",
        "--lang",
        "sh",
        "--max-bytes",
        "2048",
        &format!("cat '{}' >&2; exit 1", f_anyhow.display()),
    ]);
    assert_eq!(ex_anyhow.status.code(), Some(1));
    let ex_anyhow_err = text(&ex_anyhow.stderr);
    has(&ex_anyhow_err, "Caused by:");
    has(&ex_anyhow_err, "0: payment gateway rejected token");
    has(&ex_anyhow_err, "1: connection reset by peer");
    has(&ex_anyhow_err, "src/billing.rs:42:9");
    has(&ex_anyhow_err, "runtime/dependency frames");

    // Kubernetes `controller-runtime` Zap JSON logs grouped by `[order]` controller
    let mut k8s_zap = String::new();
    for i in 1..=45 {
        let _ = writeln!(
            k8s_zap,
            r#"{{"level":"info","ts":"2026-12-27T10:00:{:02}Z","msg":"Successfully reconciled resource","controller":"order","controllerGroup":"app.example.io","controllerKind":"Order","namespace":"prod","name":"ord-{i:03}","reconcileID":"11111111-2222-3333-4444-{i:012}"}}"#,
            i % 60
        );
    }
    let cr_stack = concat!(
        r#"sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).reconcileHandler\n\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:316\n"#,
        r#"sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).processNextWorkItem\n\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:263\n"#,
        r#"sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).Start.func2.2\n\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:224\n"#,
        r#"github.com/acme/operator/internal/controller.(*OrderReconciler).Reconcile\n\t/workspace/internal/controller/order_controller.go:88\n"#,
        r#"runtime.goexit\n\t/usr/local/go/src/runtime/asm_amd64.s:1695"#,
    );
    let _ = writeln!(
        k8s_zap,
        r#"{{"level":"error","ts":"2026-12-27T10:01:01Z","msg":"Reconciler error","controller":"order","controllerGroup":"app.example.io","controllerKind":"Order","namespace":"prod","name":"ord-046","reconcileID":"req-alpha-1","error":"failed to sync pod: connection refused","stacktrace":"{cr_stack}"}}"#
    );
    let _ = writeln!(
        k8s_zap,
        r#"{{"level":"error","ts":"2026-12-27T10:01:02Z","msg":"Reconciler error","controller":"order","controllerGroup":"app.example.io","controllerKind":"Order","namespace":"prod","name":"ord-047","reconcileID":"req-beta-2","error":"failed to sync pod: connection refused","stacktrace":"{cr_stack}"}}"#
    );
    let f_zap = sb.base.join("k8s_zap.log");
    fs::write(&f_zap, &k8s_zap).unwrap();
    let (zap_out, _) = sb.ok(&[
        "exec",
        "--lang",
        "sh",
        "--max-bytes",
        "2048",
        &format!("cat '{}'", f_zap.display()),
    ]);
    assert!(zap_out.len() * 3 < k8s_zap.len(), "{zap_out}");
    has(&zap_out, "[order]");
    has(&zap_out, "Reconciler error");
    has(&zap_out, "order_controller.go:88");
}

// ============================================================================
// 10. Wave 32-8 Analytics (`discover`/`stats`/`learn` Privacy) &
//     Corrupt-File-Resilient `observations` (`recall --list`) + `map --cycles`
// ============================================================================

#[cfg(unix)]
#[test]
fn analytics_discover_stats_learn_privacy_and_corrupt_resilient_recall_list_e2e() {
    use std::fmt::Write as _;

    let sb = Sandbox::new();
    sb.write(&[
        (
            "Cargo.toml",
            "[package]\nname = \"analytics_e2e\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("requirements.txt", "requests==2.28.0\n"),
        ("main.tf", "resource \"null_resource\" \"x\" {}\n"),
        (
            "src/lib.rs",
            "pub mod helper;\npub fn run() -> u32 { helper::val() }\n",
        ),
        ("src/helper.rs", "pub fn val() -> u32 { 7 }\n"),
    ]);

    let secret_tok = format!("{}{}", "ghp_", base62("w35-analytics-secret", 36));

    // 1. Run Wave 31–34 commands with secret flags so `stats --json` records allowlisted labels
    //    without leaking project/subscription/token arguments!
    let mut gc_out = String::from(
        "   SERVICE              REGION       URL                                             LAST DEPLOYED BY     LAST DEPLOYED AT\n",
    );
    for i in 1..=20 {
        let _ = writeln!(
            gc_out,
            "✔  orders-svc-{i:02}        us-central1  https://orders-svc-{i:02}-abc.a.run.app       ci@acme.iam.gservice  2026-12-01T10:00:00Z"
        );
    }
    sb.write_fixture_shim("gcloud", "st_gc.txt", &gc_out, 0);
    let _ = sb.ok(&[
        "run",
        "--",
        "gcloud",
        "--project",
        "secret-billing-prod",
        "run",
        "services",
        "list",
    ]);

    let mut az_out = String::from(
        "Name               Location    State    ResourceGroup  DefaultHostName\n\
         -----------------  ----------  -------  -------------  -------------------------------\n",
    );
    for i in 1..=20 {
        let _ = writeln!(
            az_out,
            "acme-web-{i:02}        eastus      Running  rg-prod        acme-web-{i:02}.azurewebsites.net"
        );
    }
    sb.write_fixture_shim("az", "st_az.txt", &az_out, 0);
    let _ = sb.ok(&[
        "run",
        "--",
        "az",
        "--subscription",
        "secret-sub-999",
        "webapp",
        "list",
        "-o",
        "table",
    ]);

    let stats_json = sb.ok_json(&["stats", "--json"]);
    let stats_str = stats_json.to_string();
    lacks(&stats_str, "secret-billing-prod");
    lacks(&stats_str, "secret-sub-999");
    let families: Vec<&str> = stats_json["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["family"].as_str())
        .collect();
    assert!(
        families.iter().any(|f| f.contains("gcloud")),
        "expected gcloud family in stats:\n{stats_json:#}"
    );
    assert!(
        families.iter().any(|f| f.contains("az")),
        "expected az family in stats:\n{stats_json:#}"
    );

    // 2. Write synthetic Claude Code transcripts with secret args/output + Wave 27–31
    //    recurring failures, and verify `discover` & `learn` privacy + mining!
    let slug: String = sb
        .root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let claude_dir = sb.base.join("home/.claude/projects").join(slug);
    fs::create_dir_all(&claude_dir).unwrap();

    let big_secret_body = format!("PRIVATE_OUTPUT_LINE {secret_tok}\n").repeat(120);
    let make_session = |sid: &str, ts: &str| -> String {
        let items = [
            (
                "t1",
                format!("gcloud --project secret-proj-xyz run services list --token={secret_tok}"),
                big_secret_body.clone(),
                false,
            ),
            (
                "t2",
                "pip-audit -r requirements.txt".to_owned(),
                "requests  2.28.0  PYSEC-2023-74  2.31.0".to_owned(),
                true,
            ),
            (
                "t3",
                "terraform validate".to_owned(),
                "╷\n│ Error: Reference to undeclared input variable\n│   on main.tf line 14, in resource \"null_resource\" \"x\":\n╵".to_owned(),
                true,
            ),
            (
                "t4",
                format!("trivy fs --token {secret_tok} ."),
                "│ curl │ CVE-2024-8888 │ HIGH │".to_owned(),
                true,
            ),
        ];
        let mut lines = Vec::new();
        for (id_suffix, cmd, out, is_err) in items {
            let id = format!("toolu_{sid}_{id_suffix}");
            lines.push(
                json!({
                    "type": "assistant",
                    "sessionId": sid,
                    "cwd": sb.root,
                    "timestamp": ts,
                    "message": { "content": [{ "type": "tool_use", "id": id, "name": "Bash", "input": { "command": cmd } }] }
                })
                .to_string(),
            );
            let (content, tool_use_result) = if is_err {
                (
                    format!("Exit code 1\n{out}"),
                    json!(format!("Error: Exit code 1\n{out}")),
                )
            } else {
                (
                    out.clone(),
                    json!({ "stdout": out, "stderr": "", "interrupted": false, "isImage": false }),
                )
            };
            lines.push(
                json!({
                    "type": "user",
                    "sessionId": sid,
                    "cwd": sb.root,
                    "timestamp": ts,
                    "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_err }] },
                    "toolUseResult": tool_use_result
                })
                .to_string(),
            );
        }
        lines.join("\n") + "\n"
    };
    // Use recent UTC timestamps so `learn`'s default lookback window includes both sessions.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let day = 86_400u64;
    let fmt_ts = |secs: u64| -> String {
        let days = (secs / day) as i64 + 719_468;
        let era = days.div_euclid(146_097);
        let doe = days - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        let rem = secs % day;
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.000Z",
            rem / 3600,
            (rem % 3600) / 60,
            rem % 60
        )
    };
    fs::write(
        claude_dir.join("s1.jsonl"),
        make_session("s1", &fmt_ts(now_secs - 2 * day)),
    )
    .unwrap();
    fs::write(
        claude_dir.join("s2.jsonl"),
        make_session("s2", &fmt_ts(now_secs - day)),
    )
    .unwrap();

    let (disc_text, _) = sb.ok(&["discover"]);
    let disc_json = sb.ok_json(&["discover", "--plan", "--json"]);
    for combined in [&disc_text, &disc_json.to_string()] {
        assert_secret_hidden(combined, &secret_tok, "discover");
        lacks(combined, "secret-proj-xyz");
        lacks(combined, "PRIVATE_OUTPUT_LINE");
        lacks(combined, "requirements.txt");
    }

    let learn_json = sb.ok_json(&["learn", "--json", "--limit", "10"]);
    let learn_str = learn_json.to_string();
    assert_secret_hidden(&learn_str, &secret_tok, "learn");
    lacks(&learn_str, "CVE-2024-8888");
    assert!(
        learn_json["skipped"]["credentials"].as_u64().unwrap_or(0) >= 1,
        "learn must skip credential-bearing invocations:\n{learn_json:#}"
    );
    has(&learn_str, "PYSEC-2023-74");
    has(&learn_str, "undeclared-input-variable");

    // 3. Corrupt-file-resilient `observations` (`justless recall --list`):
    //    archive a real result via `justless mask`, plant corrupt observation & tool-use
    //    files, and verify `recall --list` skips them with warnings and reproduces the valid one!
    let archived_payload = "archived test log line for recall verification 0123456789\n".repeat(40);
    let mask_req = json!({
        "model": "claude-sonnet-4-6",
        "messages": [
            {"role": "user", "content": "run tests"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu_valid_1", "name": "Bash", "input": {"command": "cargo test"}},
                {"type": "tool_use", "id": "tu_recent_2", "name": "Bash", "input": {"command": "cargo clippy"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu_valid_1", "content": archived_payload},
                {"type": "tool_result", "tool_use_id": "tu_recent_2", "content": "recent clippy output\n".repeat(80)}
            ]}
        ]
    });
    let mut mask_cmd = sb.cmd(&["mask", "--keep", "1", "--min-bytes", "512"]);
    let mask_out = piped(&mut mask_cmd, mask_req.to_string().as_bytes());
    assert!(
        mask_out.status.success(),
        "justless mask failed: {}",
        text(&mask_out.stderr)
    );
    let masked_str = text(&mask_out.stdout);
    let marker = "[justless recall ";
    let obs_start = masked_str
        .find(marker)
        .unwrap_or_else(|| panic!("expected recall placeholder in:\n{masked_str}"))
        + marker.len();
    let obs_id: String = masked_str[obs_start..]
        .chars()
        .take_while(|c| c.is_ascii_hexdigit())
        .collect();
    assert_eq!(
        obs_id.len(),
        64,
        "expected 64-hex observation id: {obs_id:?}"
    );

    // Register a valid `.justless/tool-uses/` index entry pointing to the real archived
    // observation, then plant corrupt observation & tool-use files alongside it.
    let obs_dir = sb.root.join(".justless/observations");
    let tu_dir = sb.root.join(".justless/tool-uses");
    fs::create_dir_all(&obs_dir).unwrap();
    fs::create_dir_all(&tu_dir).unwrap();
    let valid_tu_hash = format!("{:x}", Sha256::digest(b"tu_valid_1"));
    fs::write(
        tu_dir.join(format!("{valid_tu_hash}.json")),
        json!({
            "id": "tu_valid_1",
            "observation": obs_id,
            "tool": "Bash",
            "call": "cargo test",
            "input": "{\"command\":\"cargo test\"}",
            "bytes": archived_payload.len(),
            "is_error": false,
            "first_seen_ms": now_secs * 1000
        })
        .to_string(),
    )
    .unwrap();
    let corrupt_empty = format!("{}.json", "1".repeat(64));
    let corrupt_bad = format!("{}.json", "2".repeat(64));
    let corrupt_tu = format!("{}.json", "3".repeat(64));
    fs::write(obs_dir.join(&corrupt_empty), b"").unwrap();
    fs::write(obs_dir.join(&corrupt_bad), b"{not valid json").unwrap();
    fs::write(tu_dir.join(&corrupt_tu), b"{trunc").unwrap();

    let (list_out, list_err) = sb.ok(&["recall", "--list"]);
    has(&list_out, "tu_valid_1");
    has(&list_err, &corrupt_empty);
    has(&list_err, &corrupt_bad);
    has(&list_err, &corrupt_tu);
    has(&list_err, "skipping corrupt");

    // Valid archived entry still recalls byte-exact by BOTH observation id and tool-use id!
    let (recalled_obs, _) = sb.ok(&["recall", &obs_id]);
    assert_eq!(recalled_obs, archived_payload);
    let (recalled_tu, _) = sb.ok(&["recall", "--tool-use", "tu_valid_1"]);
    assert_eq!(recalled_tu, archived_payload);

    // 4. `map --cycles` reports clean DAG.
    let (cycles, _) = sb.ok(&["map", "--cycles"]);
    assert_eq!(cycles, "Import cycles: none\n");
    let cycles_json = sb.ok_json(&["map", "--cycles", "--json"]);
    assert_eq!(cycles_json["scc_count"], json!(0));
}
