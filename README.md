<p align="center">
  <img src="assets/logo.png" alt="Justless logo" width="128">
</p>

<h1 align="center">justless</h1>

<p align="center">
  <strong>Less context for your coding agent. Exact originals on demand.</strong><br>
  A local, offline Rust CLI that compacts command output, answers codebase questions from a local code graph, outlines large files, and retires stale tool results.
</p>

<p align="center">
  <a href="#install">Install</a> · <a href="docs/reference.md">Reference</a> · <a href="docs/examples.md">Examples</a> · <a href="docs/benchmarks.md">Benchmarks</a> · <a href="docs/comparison.md">Comparison</a> · <a href="docs/faq.md">FAQ</a> · <a href="CHANGELOG.md">Changelog</a>
</p>

---

**100% local, zero network calls, zero LLM.** Everything runs deterministically on your machine and stays in `.justless/` (the one opt-in exception, `justless proxy` / `wrap claude`, relays only your client's own API traffic).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/demo-dark.svg">
  <img src="assets/demo-light.svg" alt="Animated terminal showing a failing cargo test routed through justless run: 9 lines instead of 380, ending with a run ID, followed by justless log replaying the exact assertion lines byte for byte." width="100%">
</picture>

<sub>Failing <code>cargo test</code> on <code>fixtures/failing</code>: 380 lines (18.0 KB) → 9 lines (517 B, 35×). Every omitted span keeps its exact archive coordinates, and <code>justless log</code> returns the original lines byte for byte (<a href="assets/demo-dark.gif">GIF</a>).</sub>

## Install

Run one command in your project folder (requires [Rust](https://rustup.rs) 1.91+ and a C compiler; builds from source):

```sh
curl -fsSL https://raw.githubusercontent.com/rishadbaniya/justless/main/install.sh | sh -s -- claude
```

Swap `claude` for `codex`, `agy`, `cursor`, `gemini`, `copilot`, `opencode`, `windsurf`, `cline`, `roo`, `kiro`, or `kilo` — or omit it to configure every detected agent. Then start a new session and verify:

```sh
justless doctor              # check hooks, instructions, and MCP setup
justless stats               # savings by command, outline, code graph, and proxy
justless discover --plan     # find unrouted commands in recent agent transcripts
```

For global hooks (`init --global`), `--dry-run`, Claude Code status line (`init --statusline`), MCP (`init --mcp`), Homebrew (`Formula/justless.rb`), or uninstall (`init --remove`), see [Install & configure](docs/reference.md#install-and-configure-agents).

## What it does

- **Command compactors** — Line-referenced reports for test runners, compilers, linters, Docker BuildKit, diffs & 18 lockfiles, Terraform/K8s/cloud CLIs, structured logs, tables, CSV, and bijective JSON.
- **Local code graph** — Binary index (`.justless/index.bin`) across 26 languages for `query`, `map` (including offline `--html`), `path`, `pack`, `review`, `lookup --graph`, and `test --affected`.
- **Surgical reads & edits** — Outlines for code, Markdown, Jupyter notebooks, configs, and directories (`read --outline`), exact `expand`, revision-checked `edit`, workspace-wide AST-safe `rename`, and `move`, which rewrites the imports of a moved file.
- **Context hygiene & redaction** — `mask`/`recall` history retirement, cache-safe multi-provider `proxy --compact-live` with prefix-drift detection, and built-in secret redaction across previews, logs, and MCP.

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
