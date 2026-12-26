# How justless compares

Several strong projects attack the same context-window problem from different angles: command-output filtering, repository knowledge graphs, LSP symbol editing, API-level context compression, PR impact analysis, and repo packing.

**justless** brings those capabilities together inside one local, offline Rust binary with exact byte-for-byte recall (`log`, `expand`, `recall`), zero LLM calls, and zero paid tiers. Each specialized peer still has genuine strengths worth knowing before you choose.

## At a glance

| Tool | Primary focus | Command hooks | Code graph & NL | PR review & tests | Outlines, rename & edits | Context hygiene / proxy | Local & zero-LLM |
| --- | --- | :---: | :---: | :---: | :---: | :---: | :---: |
| **justless** | Full local context layer | ✅ (12 agents, `--global`, exit-aware `[[filters]]`) | ✅ (26 langs, REST routes, `--cycles`, `--html`) | ✅ (`review`, 18 runners, `--compare`) | ✅ (48+ formats, AST `rename`, `move`, `edit`) | ✅ (`mask`, `wrap claude\|codex\|gemini`, sticky `--compact-live`, `exec`) | ✅ |
| **RTK** | Shell output compression | ✅ (100+ cmds, 18 agents) | — | — | File reads | Opt-in proxy | Partly |
| **tokf** | TOML command-output filters | ✅ (exit-aware TOML filter library) | — | — | — | — | ✅ |
| **graphify** | Multi-modal knowledge graph | — | ✅ (~40 langs + docs/media) | PR impact (`prs`, `affected`) | — | — | Partly |
| **Serena** | Live LSP code agent toolkit | — | Live LSP | — | ✅ (LSP-backed) | — | ✅ |
| **Headroom** | API-level context proxy | — | — | — | — | ✅ (proxy, `wrap`, MCP, CCR retrieval) | Partly |
| **code-review-graph** | PR review graph over MCP | — | ✅ | PR impact, test gaps | Rename preview/apply | — | ✅ |
| **Repomix** | Whole-repo bundle export | — | — | — | `--compress` skeleton | — | ✅ |
| **Aider Repo-Map** | PageRank map inside Aider | — | Repo map | — | Signatures in map | — | ✅ |

<sub>Checked against each project's public documentation on 2026-12-26; "—" means the project does not target that capability.</sub>

## RTK

**[RTK](https://github.com/rtk-ai/rtk)** rewrites an agent's shell commands through hooks and compresses their output.

- **What RTK does well:** Broadest shell command coverage (100+ commands) and a wide agent catalog (18 coding tools), plus smart file reads, a savings dashboard, `rtk recall` for trimmed or failed commands, and an optional API proxy that compresses large tool results already in the conversation.
- **Where justless differs:** justless supports **12 coding agents** (Claude Code, Codex, Antigravity CLI & IDE, Cursor with Tier-2 `ask` routing, Gemini CLI with `/compress` compaction handoffs, GitHub Copilot, OpenCode with non-zero shell compaction, Windsurf, Cline, Roo Code, Kiro CLI, and Kilo Code), archives *every* captured run by default (not only trimmed or failed ones) with per-group `[stdout:A-B]` / `[stderr:A-B]` line pointers, routes direct container test runs (`docker`/`podman exec` and `compose exec` across 15+ runners) while preserving client approval, supports exit-code-aware custom `[[filters]]`, offers opt-in `lossless_only = true` bijective-only mode, folds 18 polyglot lockfiles, default-mode RFC 4180 CSV/TSV (in `run`, `exec` and post-run hooks), `uv tree`/`uv pip tree`, fail-closed task-runner lint/test output, Cloud/K8s/Helm/Terraform/Terragrunt, and Flutter/Dart output, discovers unrouted commands across 8 agents, compares reruns within the same command/directory/session, calibrates token estimates against Claude's tokenizer by content type (rather than `bytes ÷ 4`), ships 40-rule built-in secret redaction in the free binary, and pairs command compaction with a local code graph, interactive HTML map, PR blast-radius review, affected-test selection, workspace-wide AST `rename`, atomic `move`, revision-verified `edit`, and cross-compaction handoffs.
- **Honest trade-off:** RTK supports more shell commands and more coding agents out of the box (18 vs. 12). Because both tools hook and rewrite the same shell commands, pick one of them for command interception in a given project.

## tokf

**[tokf](https://github.com/mpecan/tokf)** filters CLI output for coding agents through declarative TOML rules that branch on exit code and shape noisy logs before they enter context.

- **What tokf does well:** Clean, composable TOML filter definitions with exit-code-aware success/failure branches, line deduplication, head/tail windows, and a shareable catalog of per-tool filters, plus pipe-capture workflows for commands ending in `head`, `tail`, or `grep`.
- **Where justless differs:** justless supports exit-code-aware project and user-wide `[[filters]]` (`[filters.on_success]` / `[filters.on_failure]`, `dedupe = false | true | "normalized"`, `head`/`tail`, `strip_empty`, `unwrap_tool` matching, nonzero-exit `on_empty` suppression, and eager validation on settings load) alongside 28+ built-in Rust compactors for tests, linters, diffs, 18 lockfiles, BuildKit, CSV/tables/JSON, dependency trees, and Cloud/K8s views — archiving *every* run verbatim with `[stdout:A-B]` pointers, redacting 40 secret formats, and sharing one binary with the 26-language code graph, PR review, affected tests, AST `rename`/`move`, and proxy.
- **Honest trade-off:** tokf centers on an extensible, shareable TOML filter catalog and captures output dropped by trailing shell pipes — a behavior justless intentionally left out after probing its own transcripts ([decisions](decisions.md#closed)). If you only want standalone TOML command filters without a code graph or refactoring CLI, tokf is more focused; pick one tool to hook shell commands in a project.

## graphify

**[graphify](https://github.com/Graphify-Labs/graphify)** turns a folder into a queryable knowledge graph so agents can answer architectural questions without broad grepping.

- **What graphify does well:** Parses code locally with Tree-sitter in ~40 languages, extends the graph beyond code to docs, PDFs, and images via a model pass (and video or audio via local transcription), writes an interactive HTML graph visualization and markdown report, offers `query`, `path`, `explain`, `affected`, and `cycles`, maps open pull requests onto the graph with `graphify prs`, and serves the graph over a local stdio MCP server or a hosted MCP endpoint.
- **Where justless differs:** justless indexes 26 code-graph languages (plus Vue/Svelte/Astro and shebang scripts) into a compact string-interned binary `.justless/index.bin` (`1.96 MiB` vs. `20.6 MB` JSON, **10.5× smaller**) with dense CSR graph algorithms (`query` **14.2× faster** at `17.7 ms`, `map` **12.4× faster** at `34.3 ms`), shares warm read-only index caches across linked Git worktrees with zero subprocesses, and refreshes incrementally on every query without `--update`, a watcher daemon, or a Git hook. Its graph resolves Rust and 11-language polyglot method receivers, Go package imports, transitive JS/TS and Python barrels, `tsconfig.json`/`go.mod` paths, Kotlin `*Kt` facades, and cross-layer HTTP REST routes (method-disambiguated `GET`/`POST`/etc., `:param`-normalized templates, and router prefixes across 8+ server frameworks: FastAPI/Flask, Express/Fastify/Hono, NestJS, Next.js, Go, Spring, ASP.NET, and Rust Axum/Actix/Rocket) alongside SQL relations. It also ships **`justless map --html [--out PATH] [--explain SYMBOL]`** — a self-contained, zero-CDN, XSS-safe offline interactive HTML5 Canvas graph explorer (`31.7 KB` on `fixtures/mixed`, `138.5 KB` on Justless's 250 top hubs / 98 communities / 40 bridges) — alongside `map --explain SYMBOL`, natural-language `lookup --graph`, 18-runner blast-radius `review`, `test --affected`, command compactors, AST `rename`/`move`, and verified edits, all locally with zero LLM calls.
- **Honest trade-off:** graphify supports more Tree-sitter languages (~40) and ingests non-text media (PDFs, images, video, and audio) via an LLM/transcription pass. justless stays strictly deterministic, offline, and code/text/notebook/config-focused.

## Serena

**[Serena](https://github.com/oraios/serena)** gives coding agents semantic symbol navigation and editing backed by real Language Server Protocol (LSP) servers.

- **What Serena does well:** Because it speaks directly to each language's LSP server, Serena resolves full compiler types, generic instantiations, trait/interface dispatch, and compiler-backed cross-file refactoring with IDE-level type accuracy.
- **Where justless differs:** justless requires zero language-server installation, warmup time, or background RAM: `syn` (Rust) and Tree-sitter (25+ other languages) index and outline repositories in milliseconds (with `LazyLock` query caching and binary `.justless/index.bin`), resolve Rust method receivers across return types, struct/union fields, type aliases, constructors, `Option`/`Result`/`.await` unwraps, and bounded chains (**2,653 → 6,592** certain Rust method links on this repository, +148%) plus polyglot `this`/`self`/constructor/typed receivers across 11 languages, Go method owners & `go.mod`, transitive barrels, `tsconfig.json` aliases, and Kotlin `*Kt` facades, cover **48+ structured outline formats** (including Markdown, Jupyter `.ipynb`, Nix, GitHub Actions, OpenAPI/Swagger, Nginx/Caddy/HAProxy, Terraform/HCL/Terragrunt, TOML, YAML, JSON, and IDL files that lack LSPs), and provide revision-verified parse-checked `edit`, receiver-checked workspace-wide AST **`justless rename`** (zero LSP daemon, zero closed-file blind spots, atomic revision + `syntax_check` + rollback), and atomic **`justless move`** (including round-trip-verified `tsconfig.json`/`jsconfig.json` path aliases and `.vue`/`.svelte`/`.astro` `<script>` imports), alongside command compaction, PR review packs, affected tests, and tool-history retirement in one binary.
- **Honest trade-off:** Static syntax and receiver inference still cannot replace a full compiler type-checker. When a call target depends on complex generics, trait/interface dynamic dispatch, or method overloading that local declarations do not disambiguate, justless marks the link as `possible` and fails closed on ambiguous renames rather than guessing; if you need full compiler-inferred type-checking across overloaded methods or traits, Serena's live LSP integration is stronger. In an earlier baseline against rust-analyzer on justless's own Rust (2026-12-07, before the Rust receiver-chain upgrade above), its links reached 97.6% of function call sites and 59% of method sites, with 97.9% of certain links real ([decisions](decisions.md#closed)).

## Headroom

**[Headroom](https://github.com/headroomlabs-ai/headroom)** sits at the LLM request/API proxy layer to compress conversation history, tool outputs, and context payloads before they hit the model provider.

- **What Headroom does well:** Runs as a library, an MCP server, or a proxy that operates transparently across frameworks and model providers at the HTTP boundary, and launches coding agents through that proxy with `headroom wrap`. A ContentRouter sends JSON to SmartCrusher, source code to an AST-aware CodeCompressor, and prose to Headroom's trained Kompress-v2-base model; CacheAligner flags content that would break the provider's prompt cache, and CCR keeps originals locally for the model to fetch with `headroom_retrieve`. None of this modifies how individual CLI tools run.
- **Where justless differs:** justless attacks context bloat at *both* layers. First, shell hooks, native Read/Grep/Glob hooks, and code-graph commands prevent multi-megabyte outputs from entering the conversation in the first place. Second, opt-in **`justless proxy --compact-live`** (and `justless wrap claude`, `wrap codex`, `wrap gemini`) compacts oversized newest tool results in the uncached live zone across **Anthropic `/v1/messages`, OpenAI `/v1/chat/completions`, OpenAI `/v1/responses` (including stateful `previous_response_id` delta requests), and Google Gemini `:generateContent` / `:streamGenerateContent`** — pairing a `2xx`-committed bounded LRU sticky replay cache so multi-turn prompt prefixes stay byte-identical across turns (0% prompt-cache invalidation) with content-aware live compactors (recursive JSON tool-output envelope unwrapping, unified diff hunk indexing with `[LA-LB]` spans, BuildKit, `tableview`, `csvview`, `logview`, `stacktrace`, and failure-preserving diagnostic fallback) and outbound SHA-256 **prefix-drift detection** (`PrefixTracker`) surfaced in `stats`, `stats --all`, and `doctor` — all with exact byte-for-byte restoration via `justless recall` and zero external LLM calls.
- **Honest trade-off:** Headroom offers broader multi-provider/framework proxy routing and learned prose compression (`Kompress-v2-base`), and like justless keeps originals for retrieval; justless keeps every transformation local, deterministic and rule-based, with byte-for-byte recall and no model in the loop.

## code-review-graph

**[code-review-graph](https://github.com/tirth8205/code-review-graph)** builds a local Tree-sitter knowledge graph focused specifically on change impact and PR review workflows.

- **What code-review-graph does well:** Dedicated PR blast-radius analysis with risk scores and test gaps, served to AI coding tools over MCP and posted on each pull request by a GitHub Action, plus visual graph exploration, dead-code reports, and rename preview and apply, so humans and agents review diffs with structural context rather than flat patches.
- **Where justless differs:** `justless review [--base REF] [--staged]` (available as both a CLI command and an MCP tool) combines semantic diff folding (**18 polyglot lockfiles**, generated/snapshot files, large SVGs, pure renames, and whitespace-only hunks), exact per-deleted-symbol external caller counts and blast-radius links, inferred-edge-calibrated hub, bridge, and `high`-risk scoring (so noisy `possible` links never inflate risk), cross-layer HTTP REST route links across 8+ frameworks and SQL relations, per-file JS/TS coverage plus `TypeGraph` and `DartGraph` test coverage-gap detection, and synthesized test commands across **18 runners** (Cargo, nextest, pytest, Jest, Vitest, Bun, Node, Playwright, RSpec, Go, Flutter/Dart, Deno, .NET, Maven, Gradle, PHPUnit, Mix, and Swift) plus `test --compare REF` and `map --html --changed` — all inside one strict byte budget, sharing the same incremental `.justless/index.bin` used by `query`, `map`, `map --cycles`, `map --html`, `pack`, and `lookup`.
- **Honest trade-off:** code-review-graph focuses on PR review, for agents over MCP and for human reviewers through pull-request comments, dead-code reports, and its visual graph; justless pairs compact budget-bounded `review` text dossiers for agents with its general offline `map --html` graph explorer.

## Repomix

**[Repomix](https://github.com/yamadashy/repomix)** packs an entire repository (local or remote) into a single AI-friendly XML, Markdown, JSON, or plain-text file, with an optional `--compress` Tree-sitter skeleton mode.

- **What Repomix does well:** Best-in-class single-file repository exports for pasting a codebase into web chat UIs, auditing token budgets across a whole repo, fetching remote GitHub repositories directly, stripping comments/bodies via `--compress`, and serving packs to agents from its MCP server mode (`--mcp`).
- **Where justless differs:** Inside an active coding agent session, dumping an entire repo upfront is rarely needed. `justless read DIR --outline` delivers budgeted directory Tree-sitter code skeletons on demand — for example, `justless read src/proxy --outline` compacts 7 files (`112.9 KB`, 3,114 lines) down to `4.1 KB` (96.4% cut; full unclipped skeleton `13.1 KB`, 88.4% cut) — and `justless read FILE --outline` spans **48+ formats** including Jupyter `.ipynb` notebooks (`52.3 KB → 745 B`, 98.6% cut) while representing every file fairly and attaching `REV#N` anchors so the agent can `expand` any single symbol or cell verbatim. Pair that with `map`, `lookup --graph`, `query`, and `pack` for incremental pull-based navigation.
- **Honest trade-off:** Repomix is the right tool when you want a portable whole-repo XML, Markdown, or JSON artifact or need to fetch a remote repository without cloning it.

## Aider Repo-Map

**[Aider](https://aider.chat/docs/repomap.html)** pioneered the Tree-sitter + PageRank repository map, ranking key files and signatures dynamically based on the files currently in chat.

- **What Aider Repo-Map does well:** Tightly woven into Aider's own editing loop, automatically adjusting the map token budget and personalizing PageRank weights to the exact files being edited in that session.
- **Where justless differs:** justless makes a dense CSR weighted PageRank repository map (`justless map`, `34.3 ms` warm) — enriched with consolidated communities, cross-community bridges, `map --explain SYMBOL`, offline interactive `map --html`, and code-graph savings telemetry in `justless stats` — available to *any* coding agent via CLI, hooks, or its slim 18-tool MCP server (Claude Code, Codex, Antigravity CLI & IDE, Cursor, Gemini CLI, GitHub Copilot, OpenCode, Windsurf, Cline, Roo Code, Kiro CLI, Kilo Code, and VS Code), alongside full command compaction, PR review, affected tests, AST rename, and context retirement.
- **Honest trade-off:** Inside Aider itself, Aider's native repo-map needs zero extra setup because it is built directly into the agent's prompt loop.

## Using tools together

- **Don't double-hook shell commands:** Avoid running both RTK or tokf and justless shell hooks in the same project, since they rewrite the same commands.
- **Safe complements:** You can use **Serena** alongside justless if you want live LSP type-checked refactoring on top of justless's command hooks and compaction, **Repomix** when exporting a whole repo for a web chat, or **graphify** when you need PDF, image, or video knowledge graphs.
