<p align="center">
  <img src="assets/logo.png" alt="Justless logo" width="112">
</p>

<h1 align="center">justless</h1>

<p align="center">
  <strong>One local Rust binary for your coding agent's entire context layer. Exact originals on demand.</strong><br>
  100% local · zero LLM · zero telemetry · ~3 ms run overhead · Apache-2.0
</p>

<p align="center">
  <a href="#install">Install</a> · <a href="#what-it-replaces-and-does">Features &amp; Replaces</a> · <a href="#see-it-in-action">Visuals</a> · <a href="#measured-savings">Benchmarks</a> · <a href="docs/reference.md">Reference</a> · <a href="docs/examples.md">Examples</a> · <a href="docs/comparison.md">Comparison</a> · <a href="docs/faq.md">FAQ</a>
</p>

---

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/demo-dark.svg">
  <img src="assets/demo-light.svg" alt="Failing cargo test routed through justless run: 9 lines instead of 380, ending with a run ID, followed by justless log replaying the exact assertion lines byte for byte." width="100%">
</picture>

<sub>Failing <code>cargo test</code> on <code>fixtures/failing</code>: 380 lines (18.0 KB) -> 9 lines (517 B, 35x). Every cut links back to exact archive lines (<a href="assets/demo-dark.gif">GIF</a>).</sub>

## Install

Run one command inside your project (builds from source; requires [Rust](https://rustup.rs) 1.91+ and a C compiler):

```sh
curl -fsSL https://raw.githubusercontent.com/rishadbaniya/justless/main/install.sh | sh -s -- claude
```

- Swap `claude` for `codex`, `agy`, `cursor`, `gemini`, `copilot`, `opencode`, `windsurf`, `cline`, `roo`, `kiro`, or `kilo` (or omit it to configure every detected agent).
- Want a faster, smaller build? Pass `--lite` (19 MB, no Tree-sitter grammars or proxy; full command compaction + Rust/text graph) or `--core` (`lang-core` pack), or set `JUSTLESS_FEATURES=...`.
- See [Install & configure](docs/reference.md#install-and-configure-agents) for `--global` user hooks, `--mcp`, `--statusline`, Homebrew (`Formula/justless.rb`), and `init --remove`.

## What it replaces and does

Instead of gluing together separate shell wrappers, repo-map tools, AST servers, test selectors, proxies, and secret scrubbers, **justless** backs all of them with one binary, one incremental binary index (`.justless/index.bin`), and one exact local archive (`.justless/runs/`):

| Capability | Replaces / consolidates | Key commands |
| --- | --- | --- |
| **Command compaction & custom filters** | **RTK**, **tokf**, ad-hoc shell wrappers | Auto hooks for 12 agents (9 hooked, 7 `--global`), `run`, `log`, `search`, `exec --intent`, full-pipeline `filters list\|show\|eject\|check\|test`; grouped views for tests (incl. `bazel test`, `rails test`/Minitest, `zig test`, `mocha`, container `exec`), 33+ linters (`tflint`, `bandit`, `semgrep`, `helm lint`, `cargo deny`), builds, diffs, 22 lockfiles, 15 deptrees, 10-runtime stacks, `logfmt`/CLF access logs, 60 progress rules, Git worktree/submodule, K8s top/rollout & Docker stats/inventories, CSV & bijective JSON; rerun diffs, exit-code-aware `[[filters]]` |
| **29-language code graph & visual map** | **graphify**, **Aider Repo-Map**, **codebase-memory-mcp**, **ctags** | `query` (16-hop tests, Rust `pub mod`, smart-pointer, enum/pattern & 11-language receivers, Protobuf/GraphQL/Prisma IDL & expanded SQL), hub-avoiding `path`, `map`, `map --explain`, `map --cycles`, conservative `map --unused`, offline zero-CDN `map --html` (Routes/Cycles/Unused/Coverage-gaps panels), route- & IDL-boosted `lookup --graph` (`syn` + Tree-sitter + zero-dep IDL, worktree cache sharing) |
| **Outlines, verified edits & AST refactoring** | **Serena** *(static AST, no LSP)*, **ast-grep** *(symbol/import refactors)* | 54+ format `read --outline` (code w/ `#[cfg]` tags, Markdown/`.mdx`, `.ipynb`, Bazel/Starlark, CMake, JSON5, `.plist`/`.svg`, secret-safe `.env*`, K8s/Compose/HCL/OpenAPI), read-gate outline hooks (Claude, Agy, Cursor, Gemini, Windsurf, Kiro), exact `expand`, verified `edit`, AST `rename`, atomic `move` |
| **PR blast-radius review** | **code-review-graph** | `review [--base REF]` (semantic diff, 22 lockfiles, IDL/SQL schema bridges & zero false coverage gaps, reverse dependents, PageRank hubs/bridges, test gaps, workspace-native test commands), `map --unused`, and `map --html --changed` (with `Coverage gaps`) |
| **Repo skeletons & task packs** | **Repomix**, **gitingest**, **code2prompt** | Budgeted `read DIR --outline`, `pack TASK` (w/ IDL/SQL schema cone boosting), `context --base REF\|--staged`, `affected --base REF\|--staged`, paginated `find` |
| **Affected tests & regression diff** | **pytest-testmon**, **Jest `--onlyChanged`**, monorepo scripts | `test --affected` across **18 test runners** (`tsconfig` aliases, Python `__init__` re-exports, multi-line Go tests), `test --compare REF`, `test --why` |
| **Cache-safe API proxy & recall** | **Headroom**, **context-mode** | `wrap claude\|codex\|gemini`, sticky multi-turn `proxy --compact-live` (54+-format source/Markdown/build/config outlining excl. `.env*`, HTML/DOM, search/listing/lint/test incl. Bazel/Minitest/Zig/Mocha, JSON/diff/`logfmt`/CLF logs & 10-runtime stacks across Anthropic, OpenAI & Gemini) with prefix-drift detection, `mask` (incl. Gemini `contents`/`functionResponse`) & `recall` |
| **Built-in secret redaction** | **gitleaks** / output DLP wrappers | 52-rule keyed redaction (`RULES_VERSION = "7"`) across previews, logs, hooks, handoffs, and MCP before secrets reach model context (`--unredacted` on demand) |
| **Analytics, status line & rule learning** | **ccusage**, manual prompt audits | Calibrated `stats` (`--sessions`, `--all`), Claude Code `statusline`, `discover --all --plan`, `learn --apply`, `doctor --fix` |

<sub>Detailed flags and workflows: [Command reference](docs/reference.md) · [Worked examples](docs/examples.md) · [Honest trade-offs vs. each tool](docs/comparison.md)</sub>

## See it in action

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/map-html-dark.svg">
  <img src="assets/map-html-light.svg" alt="Offline interactive HTML5 Canvas code-graph explorer produced by justless map --html with community clusters, PageRank hubs, cross-community bridges, search bar, and symbol inspector sidebar." width="100%">
</picture>

<sub>Offline interactive graph from <code>justless map --html</code> (opens on localhost in your browser; pass <code>--out FILE</code> to save a single self-contained HTML file, zero CDN). Add <code>--changed</code> to highlight your Git diff's blast radius.</sub>

<details>
<summary><strong>PR blast-radius review:</strong> <code>justless review --base HEAD~2</code> — 58.5 KB flat diff -> 3.9 KB dossier (<strong>15x</strong>)</summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/review-dark.svg">
  <img src="assets/review-light.svg" alt="Before and after justless review: 58.5 KB git diff vs 3.9 KB PR blast-radius dossier." width="100%">
</picture>
</details>

<details>
<summary><strong>AST-safe refactoring:</strong> <code>justless rename</code> &amp; <code>justless move --dry-run</code></summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/refactor-dark.svg">
  <img src="assets/refactor-light.svg" alt="justless rename and justless move dry-run output showing workspace-wide AST rename and atomic file move with import rewrites." width="100%">
</picture>
</details>

<details>
<summary><strong>Affected tests &amp; regression diff:</strong> <code>test --affected</code> (7 of 21 tests) &amp; <code>test --compare HEAD</code></summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/affected-dark.svg">
  <img src="assets/affected-light.svg" alt="justless test --affected dry-run and justless test --compare HEAD isolating new failures from pre-existing ones." width="100%">
</picture>
</details>

<details>
<summary><strong>Code-graph query &amp; file outlines:</strong> <code>query</code> (<strong>115x</strong>) &amp; <code>read --outline</code> (<strong>194x</strong>)</summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/query-dark.svg">
  <img src="assets/query-light.svg" alt="Before and after justless query: 254.8 KB vs 2.2 KB (115x smaller)." width="100%">
</picture>
<br><br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/outline-dark.svg">
  <img src="assets/outline-light.svg" alt="Before and after justless read --outline: 327.5 KB vs 1.7 KB (194x smaller)." width="100%">
</picture>
</details>

<details>
<summary><strong>Status line &amp; benchmark chart</strong></summary>
<br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/statusline-dark.svg">
  <img src="assets/statusline-light.svg" alt="Claude Code status line showing net tokens saved, runs, and reads." width="100%">
</picture>
<br><br>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/savings-dark.svg">
  <img src="assets/savings-light.svg" alt="Paired bar chart of raw bytes vs justless bytes across reproducible benchmark workloads." width="100%">
</picture>
</details>

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/how-it-works-dark.svg">
  <img src="assets/how-it-works-light.svg" alt="Architecture diagram: 12 coding agents connect via hooks, MCP, or CLI to the local justless binary, which compacts commands, navigates the local code graph and file outlines, and archives exact originals in .justless/." width="100%">
</picture>

## Measured savings

Offline measurements ([full 35-workload suite &amp; methodology](docs/benchmarks.md)):

| Workload | Raw | With justless | Reduction |
| --- | ---: | ---: | ---: |
| Markdown outline (`docs/reference.md`) | 273.6 KB | 1.6 KB | **171x** |
| Live source search (`rg -n "fn " src`) | 438.0 KB | 4.0 KB | **111x** |
| Code-graph query (`justless query X`, 13 functions) | 1,095.3 KB | 14.9 KB | **71x** median |
| Failing Rust test (`cargo test`, 380 -> 9 lines) | 18.0 KB | 517 B | **35x** |
| Full 35-workload compactor suite (`scripts/suite_benchmark.py`) | 2,492.2 KB | 107.3 KB | **23.2x** (95.7%) |
| Three-turn repair task (provider input tokens) | 22.4-22.8k | ~2.85k | **8x** |

**Latency:** ~1.5 ms hook rewrite · ~3 ms `run` overhead · 17-26 ms warm `query` · 34-50 ms warm `map`. On short tasks where tool output stays under ~9 KB, controlled runs show no net difference; Justless pays off on noisy commands, large files, and long sessions.

## Guarantees

- **Same commands, same exit codes.** Interactive programs, pipelines, redirections, and machine formats keep running untouched; set `JUSTLESS_DISABLE=1` to pause every hook immediately.
- **No hidden failures.** Every cut points to exact archive line ranges, one `log`, `expand`, or `recall` away.
- **Local and complete.** No cloud account, no telemetry, no paid tier — only opt-in `proxy` / `wrap` relays your client's own API traffic.

See [CONTRIBUTING.md](CONTRIBUTING.md), [AGENTS.md](AGENTS.md), and [CHANGELOG.md](CHANGELOG.md). Licensed under [Apache-2.0](LICENSE).
