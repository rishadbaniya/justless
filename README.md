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
| **Command compaction & custom filters** | **RTK**, **tokf**, ad-hoc shell wrappers | Auto hooks for 12 agents (9 hooked, 7 `--global`), `run`, `log`, `search`, `exec --intent`, full-pipeline `filters list\|show\|eject\|check\|test` (CLI & 19th MCP tool); grouped views for tests (`bazel`, `rails`/Minitest, `zig`, `mocha`, container `exec`), **38+** linters/scanners (`oxlint`, `trivy`, `checkov`, `detekt`, zero-secret-snippet `gitleaks`, `tflint`, `bandit`, `semgrep`, `helm lint`, `cargo deny`), multi-arch BuildKit, diffs, **24** lockfiles (`conan.lock`, `renv.lock`), 15 deptrees, 12-runtime stacks, `logfmt`/CLF/K8s controller logs, 60 progress rules, `git status`/`branch -avv`/worktree/submodule, `terraform validate`, `kubectl top`/`rollout history`, `helm history`, `compose ps`, `aws ec2`, `gcloud run`, `az containerapp`, `pip-audit`/`bundle-audit`, lockfile registry-swap flags, Docker stats, lossless prefix-hoisted JSON (`92.2%`), bijective tables (`98.0%`) & multi-line CSV (`98.8%`); excerpt-aware adaptive budgets, exit-code-aware `[[filters]]` |
| **31-language code graph & visual map** | **graphify**, **Aider Repo-Map**, **codebase-memory-mcp**, **ctags** | `query` (16-hop tests, Rust local `&dyn`/`impl`/`<T: Trait>` & external trait-impl reachability, `pub mod`, smart-pointer, enum/pattern & 11-language + C++/Zig/Elixir receivers, OpenAPI 3.x/Swagger 2.x, AsyncAPI, Protobuf/GraphQL/Prisma IDL, expanded SQL, ORM table links & Next.js/SvelteKit routes), trait-aware hub-avoiding `path`, `map`, `map --explain`, `map --cycles`, conservative `map --unused`, offline zero-CDN `map --html` (Cycle/API/Schema overlays, Routes/Unused/Coverage-gaps panels, `/`+`Esc`), route- & OpenAPI/IDL-boosted `lookup --graph` (`syn` + Tree-sitter + zero-dep IDL, worktree cache sharing) |
| **Outlines, verified edits & AST refactoring** | **Serena** *(static AST, no LSP)*, **ast-grep** *(symbol/import refactors)* | **58+ format** `read --outline` (`--kind`/`--filter`; code w/ `#[cfg]` tags, OpenAPI/Swagger/AsyncAPI, GitLab CI, GitHub Actions, SQL DDL, Justfile, Markdown/`.mdx`, `.ipynb`, Bazel/Starlark, CMake, JSON5, `.plist`/`.svg`, secret-safe `.env*`/`.tfvars`/Compose/Dockerfile/Nginx, K8s/HCL), read-gate outline hooks (Claude, Agy, Cursor, Gemini, Windsurf, Kiro), exact `expand`, CRLF-safe verified `edit`, shorthand-safe AST `rename` (incl. Rust `Enum::Variant`/`Struct::field`), atomic `move` (incl. `mod.rs` ↔ `foo.rs`, Java/Kotlin/Ruby/PHP) |
| **PR blast-radius review** | **code-review-graph** | `review [--base REF]` (semantic diff, **24** lockfiles, OpenAPI/IDL/SQL schema bridges & zero false coverage gaps, reverse dependents, PageRank hubs/bridges, test gaps, workspace-native test commands), `map --unused`, and `map --html --changed` (with `Coverage gaps`) |
| **Repo skeletons & task packs** | **Repomix**, **gitingest**, **code2prompt** | Budgeted `read DIR --outline`, trait- & OpenAPI/IDL/SQL-cone-boosted `pack TASK`, `context --base REF\|--staged`, `affected --base REF\|--staged`, paginated `find`, coalesced `resume` handoffs |
| **Affected tests & regression diff** | **pytest-testmon**, **Jest `--onlyChanged`**, monorepo scripts | `test --affected` across **23 test runners** (incl. `bazel test`, `mocha`, Minitest and `zig test`; schema-to-test and Rust trait-dispatch selection, `tsconfig` aliases, Python `__init__` re-exports), `test --compare REF`, `test --why` |
| **Cache-safe API proxy & recall** | **Headroom**, **context-mode** | `wrap claude\|codex\|gemini`, sticky multi-turn `proxy --compact-live` (Anthropic, OpenAI & Google Gemini live-zone compaction w/ `StickyCache`, 16-ecosystem `deptree`, 35 linters/scanners, 55+-format outlines excl. `.env*`, HTML/DOM, search/listing/test/cloud views, JSON/diff/`logfmt`/CLF & 12-runtime stacks) with prefix-drift detection, `mask` (with `cache_control`/media/Gemini safety) & `recall` |
| **Built-in secret redaction** | **gitleaks** / output DLP wrappers | **60-rule** keyed redaction (`RULES_VERSION = "8"`) across previews, O(1)-memory streaming logs, hooks, handoffs, and 19-tool MCP (6.1 KB) before secrets reach model context (`--unredacted` on demand) |
| **Analytics, status line & rule learning** | **ccusage**, manual prompt audits | Calibrated `stats` (`--sessions`, `--all`), hardened Claude Code `statusline`, `discover --all --plan`, `learn --apply`, `doctor --fix` (with `JUSTLESS_DISABLE`, read-only `index.bin` & duplicate-hook checks) |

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

Offline measurements ([full 47-workload suite &amp; methodology](docs/benchmarks.md)):

| Workload | Raw | With justless | Reduction |
| --- | ---: | ---: | ---: |
| Live source search (`rg -n "fn " src`) | 1,119.6 KB | 4.0 KB | **281x** |
| Markdown outline (`docs/reference.md` + `expand`) | 420.7 KB | 4.7 KB | **89x** |
| 1,000-row RFC 4180 CSV (`csvview`) | 115.4 KB | 1.4 KB | **81x** |
| Code-graph query (`justless query X`, 13 functions) | 1,095.3 KB | 14.9 KB | **71x** median |
| PostgreSQL 500-row table (`tableview`) | 27.5 KB | 565 B | **50x** |
| Failing Rust test (`cargo test`, 380 -> 9 lines) | 18.0 KB | 517 B | **35x** |
| Full 47-workload compactor suite (`scripts/suite_benchmark.py`) | 3,050.2 KB | 145.6 KB | **20.9x** (95.2%) |
| Three-turn repair task (provider input tokens) | 22.4-22.8k | ~2.85k | **8x** |

**Latency:** ~1.5 ms hook rewrite · ~3 ms `run` overhead · 17-26 ms warm `query` · 34-50 ms warm `map`. On short tasks where tool output stays under ~9 KB, controlled runs show no net difference; Justless pays off on noisy commands, large files, and long sessions.

## Guarantees

- **Same commands, same exit codes.** Interactive programs, pipelines, redirections, and machine formats keep running untouched; set `JUSTLESS_DISABLE=1` to pause every hook immediately.
- **No hidden failures.** Every cut points to exact archive line ranges, one `log`, `expand`, or `recall` away.
- **Local and complete.** No cloud account, no telemetry, no paid tier — only opt-in `proxy` / `wrap` relays your client's own API traffic.

See [CONTRIBUTING.md](CONTRIBUTING.md), [AGENTS.md](AGENTS.md), and [CHANGELOG.md](CHANGELOG.md). Licensed under [Apache-2.0](LICENSE).
