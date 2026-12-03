<p align="center">
  <img src="assets/logo.png" alt="Justless logo" width="128">
</p>

<h1 align="center">justless</h1>

<p align="center">
  <strong>One local Rust binary for your coding agent's entire context layer. Exact originals on demand.</strong><br>
  Command compaction · 26-language code graph &amp; HTML map · PR blast-radius review · affected tests · progressive outlines &amp; AST-safe rename/move · cache-safe API proxy · built-in secret redaction · analytics &amp; self-learning.
</p>

<p align="center">
  <a href="#one-binary-instead-of-a-stack-of-tools">Replaces</a> · <a href="#major-features">Features</a> · <a href="#install">Install</a> · <a href="#measured-savings">Benchmarks</a> · <a href="docs/reference.md">Reference</a> · <a href="docs/examples.md">Examples</a> · <a href="docs/comparison.md">Comparison</a> · <a href="docs/faq.md">FAQ</a>
</p>

---

**100% local, zero network calls, zero LLM.** Everything runs deterministically on your machine and stays in `.justless/` (the one opt-in exception, `justless proxy` / `wrap claude|codex|gemini`, relays only your client's own API traffic).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/demo-dark.svg">
  <img src="assets/demo-light.svg" alt="Animated terminal showing a failing cargo test routed through justless run: 9 lines instead of 380, ending with a run ID, followed by justless log replaying the exact assertion lines byte for byte." width="100%">
</picture>

<sub>Failing <code>cargo test</code> on <code>fixtures/failing</code>: 380 lines (18.0 KB) → 9 lines (517 B, 35×). Every cut keeps exact archive coordinates, and <code>justless log</code> replays the original lines byte for byte (<a href="assets/demo-dark.gif">GIF</a>).</sub>

## One binary instead of a stack of tools

Coding-agent setups usually glue together half a dozen separate CLIs, MCP servers, proxies, and scripts — each with its own index, config, and blind spots. **justless** unifies all of them into one offline binary backed by a single incremental index (`.justless/index.bin`) and exact local archive (`.justless/runs/`, `.justless/observations/`):

| Separate tool category | Tools it replaces / consolidates | How `justless` does it in one binary |
| --- | --- | --- |
| **Shell output compactors** | **RTK**, ad-hoc shell wrappers | `justless run` + automatic hooks for 12 agents, grouped reports for tests/linters/builds/diffs/18 lockfiles/K8s/Terraform/CSV/bijective JSON, adaptive budgets, rerun diffs, exact `log` & `search` |
| **Code-graph & repo-map tools** | **graphify**, **Aider Repo-Map**, **codebase-memory-mcp**, **ctags** | 26-language binary index (`syn` + Tree-sitter, worktree cache sharing), `query`, `path`, `map`, `map --explain`, `map --cycles`, offline interactive `map --html`, `lookup --graph` |
| **Symbol outlines & AST refactoring** | **Serena** *(static AST, zero LSP daemon)*, **ast-grep** *(symbol/import refactors)* | 48+ format `read --outline` (code, Markdown, `.ipynb`, K8s/Compose/HCL/configs), exact `expand`, revision-verified parse-gated `edit`, workspace-wide AST-safe `rename`, atomic `move` with import rewrites & rollback |
| **PR impact & review graphs** | **code-review-graph** | `justless review [--base REF]` (semantic diff + lockfile folding + reverse blast radius + PageRank hubs/bridges + test coverage gaps) and `map --html --changed` |
| **Repo packers & skeletons** | **Repomix**, **gitingest**, **code2prompt** | Budgeted on-demand `read DIR --outline`, task-focused `pack`, `context --changes`, and paginated `find` |
| **Smart / affected test runners** | **pytest-testmon**, **Jest `--onlyChanged`**, custom monorepo scripts | Polyglot `justless test --affected` across **18 test runners** (Cargo, nextest, pytest, Vitest, Jest, Bun, Node, Playwright, Go, RSpec, Flutter/Dart, Deno, .NET, Maven, Gradle, PHPUnit, Mix, Swift) + `test --compare REF` + `test --why` |
| **Context proxies & script sandboxes** | **Headroom**, **context-mode** | `wrap claude\|codex\|gemini`, multi-provider `proxy --compact-live` (Anthropic, OpenAI Chat & Responses, Gemini) with prefix-drift detection, `mask` / `recall`, and `exec --intent` |
| **Output secret scrubbing** | **gitleaks** / output DLP wrappers | Built-in keyed secret redaction across previews, logs, hooks, handoffs, and MCP before secrets enter model context (`--unredacted` on demand) |
| **Agent analytics & rule tuning** | **ccusage**, manual prompt/rule audits | Content-type calibrated `stats` (`--sessions`, `--all`, linked worktrees), Claude Code `statusline`, `discover --all --plan`, `learn --apply`, and `doctor --fix` |

<sub>See [How justless compares](docs/comparison.md) for feature-by-feature trade-offs — including where a live LSP like Serena or a media-ingesting tool like graphify is a better fit or safe complement.</sub>

## Major features

### 1. Polyglot code graph, visual map & PR blast-radius review
Query definitions, callers, dependencies, shortest cross-language paths, circular imports, PageRank hubs, cross-community bridges, natural-language graph search, and PR review dossiers from one incremental binary index (`17.7 ms` warm `query`, `34.3 ms` warm `map`):

```sh
justless query would_route                     # definition, callers, deps, related tests (71× median cut)
justless map --explain would_route             # centrality, community, bridges, blast radius
justless map --cycles                          # shortest circular import cycles with exact lines
justless map --html --changed --out blast.html # offline, zero-CDN interactive Canvas graph of Git changes
justless lookup "where are retries configured?" --graph
justless review --base main                    # semantic diff, lockfiles, hubs, blast radius, test gaps
justless pack "What breaks if I rename purchase_orders?"
```

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/map-html-dark.svg">
  <img src="assets/map-html-light.svg" alt="Offline interactive HTML5 Canvas code-graph explorer produced by justless map --html: community clusters, PageRank hubs, cross-community bridges, search bar, and symbol inspector sidebar." width="100%">
</picture>

<sub>Offline interactive graph from <code>justless map --html</code> (zero CDN, single self-contained HTML file). Add <code>--changed</code> to highlight the blast radius of your Git diff.</sub>

<details>
<summary><strong>See before &amp; after:</strong> <code>justless review --base HEAD~2</code> — 58.5 KB flat diff → 3.9 KB PR blast-radius dossier (<strong>15× smaller</strong>)</summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/review-dark.svg">
  <img src="assets/review-light.svg" alt="Before and after justless review: 58.5 KB flat git diff vs 3.9 KB PR blast-radius dossier with hub/bridge risk, reverse dependents, untested symbols, and affected test commands." width="100%">
</picture>
</details>

<details>
<summary><strong>See before &amp; after:</strong> <code>justless query would_route</code> — 254.8 KB → 2.2 KB (<strong>115× smaller</strong>)</summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/query-dark.svg">
  <img src="assets/query-light.svg" alt="Before and after justless query: 6,530 lines (254.8 KB) from rg and cat vs 18 lines (2,277 bytes) from justless query would_route (115x fewer bytes)." width="100%">
</picture>
</details>

### 2. Progressive outlines, verified edits & AST-safe refactoring
Read large files and whole directories as budgeted skeletons with path-bound revisions (`REV#N`), expand exact spans verbatim, edit with stale-revision and parser checks, and refactor symbols or move files atomically without spinning up an LSP:

```sh
justless read crates/justless_proxy/src --outline # budgeted directory Tree-sitter skeleton (112.9 KB → 4.1 KB)
justless read docs/reference.md --outline      # 48+ formats: code, Markdown, .ipynb, K8s, Compose, HCL, OpenAPI
justless expand src/lib.rs 'REV#1,#5'          # exact bytes for selected symbols, sections, or line ranges
justless edit src/lib.rs 'REV#3'               # revision-verified, syntax-gated replacement from stdin
justless rename old_fn compute_score --dry-run # workspace-wide AST-safe rename (Rust syn + Tree-sitter)
justless move src/old.ts src/new.ts --dry-run  # atomic file move + parser-verified import rewrites & rollback
```

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/refactor-dark.svg">
  <img src="assets/refactor-light.svg" alt="Side-by-side justless rename and justless move dry-run output showing workspace-wide AST-safe TypeScript rename with path-bound revisions and atomic file move with parser-verified import rewriting." width="100%">
</picture>

<details>
<summary><strong>See before &amp; after:</strong> <code>justless read --outline</code> + <code>expand</code> — 327.5 KB → 1.7 KB (<strong>194× smaller</strong>)</summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/outline-dark.svg">
  <img src="assets/outline-light.svg" alt="Before and after justless read --outline: 1,319 lines (327.5 KB) vs 43-line outline (1.7 KB, 194x smaller), followed by exact byte-for-byte expand." width="100%">
</picture>
</details>

### 3. Command compaction, script runner & built-in secret redaction
Hooks automatically wrap noisy build, test, lint, diff, search, Docker, Terraform, Kubernetes, and cloud commands with adaptive per-family preview budgets, rerun comparisons, lossless JSON/JSONL compaction, and keyed secret redaction — while preserving exact exit codes and byte-for-byte archives:

```sh
justless run -- cargo test                     # grouped report + run ID + exit code + redacted secrets
justless log run-ID --stream stdout --from 40 --to 65
justless search run-ID "TimeoutError"          # search full archived output without rerunning
justless exec --lang python3 --file data.json --intent "failed invoices" 'import json, sys; ...'
```

### 4. Blast-radius test selection & baseline comparison
Run only the tests reachable from your Git diff across **18 test runners**, fail open with an explicit reason when selection isn't safe, or compare failing tests against `main` in an isolated worktree to separate new regressions from pre-existing failures:

```sh
justless test --affected --dry-run             # show selected tests, evidence, and exact runner commands
justless test --affected                       # run minimal reachable subset (labeled as subset)
justless test --compare main                   # classify failures as new, changed, or already failing on main
justless test --why run-ID                     # explain why a recorded run selected each test
```

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/affected-dark.svg">
  <img src="assets/affected-light.svg" alt="Side-by-side justless test --affected dry-run selecting 7 of 21 reachable tests with call-graph evidence and justless test --compare HEAD separating new regressions from pre-existing baseline failures." width="100%">
</picture>

### 5. Request-boundary context proxy & lossless tool-result recall
Cut live-turn bloat and retire stale/duplicate tool outputs without busting prompt caches, across Anthropic, OpenAI (`/v1/chat/completions` & `/v1/responses`), and Gemini — with SHA-256 prefix-drift tracking and exact recall:

```sh
justless wrap claude                           # or `justless wrap codex` / `justless wrap gemini`
justless proxy --port 8787 --compact-live      # multi-provider request-boundary proxy
justless recall --list "cargo test"            # search archived tool outputs
justless recall obs-ID --from 1 --to 40        # replay any retired or compacted output verbatim
```

### 6. Multi-agent hooks, MCP, analytics & self-learning
Configure **12 coding agents** in one command (project hooks, `--global` user hooks, 18 read-only MCP tools, and Claude Code status line), audit unrouted spend across every local repo, and turn repeated agent command mistakes into verified project rules:

```sh
justless init --hooks --mcp --agent claude     # or `--global` for user-level hooks across all projects
justless stats --sessions                      # net savings + Claude session tokens (or --all across repos)
justless discover --all --plan                 # rank unrouted output across all local agent projects
justless learn --apply                         # turn recurring agent command mistakes into verified rules
justless doctor --fix                          # verify PATH, hooks, MCP, instructions, and state
```

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/statusline-dark.svg">
  <img src="assets/statusline-light.svg" alt="Claude Code status line with justless init --statusline showing net tokens saved, runs, and reads in the current session." width="100%">
</picture>

## Install

Run one command in your project folder (requires [Rust](https://rustup.rs) 1.91+ and a C compiler; builds from source):

```sh
curl -fsSL https://raw.githubusercontent.com/rishadbaniya/justless/main/install.sh | sh -s -- claude
```

Swap `claude` for `codex`, `agy`, `cursor`, `gemini`, `copilot`, `opencode`, `windsurf`, `cline`, `roo`, `kiro`, or `kilo` — or omit it to configure every detected agent. Need a smaller/faster build? Cargo feature packs (`--no-default-features --features lang-core`, optional `proxy` and 7 language packs) let you compile only what you use. See [Install & configure](docs/reference.md#install-and-configure-agents) for `--global`, `--dry-run`, `--statusline`, `--mcp`, Homebrew (`Formula/justless.rb`), [Build features](docs/reference.md#build-features), and `init --remove`.

## Measured savings

Offline measurements with the release binary ([full 26-workload suite & methodology](docs/benchmarks.md)):

| Workload | Raw | With justless | Reduction |
| --- | ---: | ---: | ---: |
| Markdown outline (`docs/reference.md`, 1,142 lines) | 273.6 KB | 1.6 KB | **171×** |
| Live source search (`rg -n "fn " src`) | 438.0 KB | 4.0 KB | **111×** |
| Code-graph query (`justless query X`, 13 functions) | 1,095.3 KB | 14.9 KB | **71×** median |
| Failing Rust test (`cargo test`, 380 → 9 lines) | 18.0 KB | 517 B | **35×** |
| Directory skeleton (`justless read src/proxy --outline`) | 112.9 KB | 4.1 KB | **28×** |
| Full 26-workload compactor suite (`scripts/suite_benchmark.py`) | 1,544.5 KB | 59.6 KB | **25.9×** (96.1%) |
| Three-turn repair task (provider input tokens) | 22.4–22.8k | ~2.85k | **8×** |

Originals remain recoverable and exit statuses match on every run. Warm `query` runs in `17.7 ms` and warm `map` in `34.3 ms`. On small tasks where models already keep tool output under ~9 KB, controlled runs show no net difference — Justless pays off on noisy commands, large files, and long sessions. [Benchmarks](docs/benchmarks.md) · [How it compares](docs/comparison.md)

<details>
<summary><strong>See workload chart:</strong> raw vs. justless bytes across reproducible benchmark workloads</summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/savings-dark.svg">
  <img src="assets/savings-light.svg" alt="Paired bar chart of raw bytes vs justless bytes across reproducible benchmark workloads." width="100%">
</picture>
</details>

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/how-it-works-dark.svg">
  <img src="assets/how-it-works-light.svg" alt="Architecture diagram: 12 coding agents connect via hooks, MCP, or CLI to the local justless binary, which compacts commands, navigates the local code graph and file outlines, and archives exact originals in .justless/ for log, expand, and recall." width="100%">
</picture>

## Guarantees

- **Same commands, same exit codes.** Interactive programs, pipelines, redirections, and machine output keep running untouched; set `JUSTLESS_DISABLE=1` to pause every hook immediately.
- **No hidden failures.** Every cut points to exact archive line ranges, one `log`, `expand`, or `recall` away.
- **Free, local, and complete.** No paid tier, no cloud account, no telemetry. Everything is in one binary under Apache-2.0.

## Contributing & license

See [CONTRIBUTING.md](CONTRIBUTING.md), [AGENTS.md](AGENTS.md), and [CHANGELOG.md](CHANGELOG.md). Licensed under [Apache-2.0](LICENSE).
