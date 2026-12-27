# Benchmarks

- [Agent benchmark (four arms)](#agent-benchmark-four-arms) — paid Messages API campaign and large-output family
- [Compactor suite (47 reproducible offline workloads)](#compactor-suite-47-reproducible-offline-workloads) — deterministic offline suite (Waves 1–33)
- [Earlier single-task illustrations](#earlier-single-task-illustrations) — paid single-task replays, local replay, scripted repair, progressive reads and tool history
- [Script runner](#script-runner) — `justless exec` on multi-megabyte files
- [Secret redaction](#secret-redaction) — 200 MiB CPU overhead
- [Affected tests](#affected-tests) — mutation testing on `justless test --affected`
- [Assignments and a final `2>&1`](#assignments-and-a-final-21) — transcript routing audit
- [Ranged Read outlines](#ranged-read-outlines) — transcript replay and follow-up reads
- [Code questions](#code-questions) — `justless query` vs grep + Read
- [Index latency, Tree-sitter caching and live-zone proxy compaction](#index-latency-tree-sitter-caching-and-live-zone-proxy-compaction) — binary `index.bin` + CSR graph speedups, `map --html` sizes, query caching and multi-provider `--compact-live`
- [Token estimates](#token-estimates) — calibrated byte-to-token ratios
- [Where the prompt tokens go](#where-the-prompt-tokens-go) — session spend breakdown and a replay of `wrap claude`'s clearing
- [Dogfood rounds](#dogfood-rounds) — each change replayed on a frozen copy of this repository's own sessions

## Agent benchmark (four arms)

This benchmark measures whether Justless reduces the cost of real coding-agent work without reducing task success. A model works on 32 frozen tasks from the owner's repositories through a reimplementation of Claude Code 2.1.327's default macOS setup over the Messages API. Arms differ only in the Justless install and in Anthropic's server-side context editing. The harness lives in `scripts/agent_bench/`. Its tasks, snapshots, ground truth, hidden tests, transcripts and the Claude Code capture stay outside Git in `$AGENT_BENCH_HOME`.

No result has been recorded yet. The table at the end of this section is filled only from `report.py` output after the paid campaign.

### Arms

| Arm | Justless | Context editing |
| --- | --- | --- |
| a, plain | No | No |
| b, justless | `justless init --hooks --agent claude` before the baseline commit, and the pinned binary on `PATH` | No |
| c, plain + context editing | No | `clear_tool_uses_20250919` |
| d, justless + context editing | As in b | As in c |

Every request in every arm is otherwise identical: model, effort, `max_tokens` (Claude Code's value capped at 32,000), adaptive thinking with `block_binding.prefix_mismatch_behavior: "error"`, the same `anthropic-beta` header, Claude Code's system prompt, its Bash, Read, Edit and Write definitions, and the same first messages. Every run saves its first request. The dry run and the report compare the two arms of each block and flag any other difference. The context-editing trigger T is set by rule from plain-arm pilot data: the median per-run peak prompt, rounded up to 5,000 and clamped to 30,000-100,000, with `keep` 3 tool uses and `clear_at_least` 5,000 tokens. Anthropic describes context editing as a context-window tool rather than a savings lever, so the contrasts involving c and d claim only "server-side clearing at this configuration".

### Claude Code parity

`run.py cc-capture` drives the real Claude Code binary against `fake_api.py` on 127.0.0.1, with a dummy key, nonessential traffic disabled, an isolated `HOME` and a sandbox that denies every other outbound connection. Scripted sessions record what Claude Code sends: its system prompt, tool definitions, cache breakpoints, effort, the first-message layout, hook input fields, and the exact text of each tool result. `run.py parity-diff` replays the same scripts through the harness and compares every tool result, error flag, follow-up system note and hook input. The last capture verified 65 of 68 scripted steps byte for byte after normalizing paths, timings and run IDs. The other three are documented deviations.

The harness reproduces these Claude Code behaviors:

- Bash runs in zsh after Claude Code's shell snapshot, so `grep` and `find` are Claude Code's embedded ugrep and bfs. Streams are merged and trailing whitespace is removed. The working directory persists only after a successful command that stays inside the project.
- A successful command whose output exceeds 30,000 characters is saved to a file and replaced by a 2 KB preview. A failing command shows `Exit code N` and its output; above 10,000 characters it shows the first and last 5,000 characters of the first 30,000. Exit status 1 counts as success for grep, rg, find, diff, test and `git diff` when the last statement of the command starts with that program as written, without an assignment, wrapper or path.
- Read numbers lines, reads 2,000 lines by default, refuses unbounded reads over 256 KB, and pages a file over 25,000 tokens with a PARTIAL-view note. Claude Code counts those tokens with the `count_tokens` endpoint, and so does the harness in paid runs. `allow_large` reads the whole file.
- Edit works on files that were never read. Write is refused only after a PARTIAL view.
- Claude Code adds system notes after tool results: hook context, the PARTIAL-view notice, a working-directory update, a note when a read file changed on disk, and a progress reminder after 5, 10 and 15 tool calls without text. The harness adds the same notes.
- Hooks run from the project's `.claude/settings.json` with Claude Code's input fields. A PreToolUse `updatedInput` replaces the executed command while the transcript keeps the original. A PostToolUse `updatedToolOutput` that does not match the tool's output schema is ignored. SessionStart context joins the environment note of the first request.

Deviations from Claude Code:

- The harness offers only Bash, Read, Edit and Write. Claude Code also offers Agent, Skill, ToolSearch, Workflow and scheduling tools; their text is removed from the captured prompt by one fixed patch whose hash is recorded.
- Requests are not streamed, use `anthropic-version` 2026-10-21 instead of 2023-06-01, and send only the betas the harness implements.
- A `Session: <nonce>` system block, unique per attempt, replaces Claude Code's billing header. Runs never share a prompt cache, so every run pays for its own prefix in every arm.
- Background Bash is rejected in every arm. Claude Code runs it.
- The project CLAUDE.md is included as interactive Claude Code includes it. `claude -p` under an isolated `HOME` did not include it in the offline capture, so the anchor runs record whether it reached the API.
- The PARTIAL-view page size and the progress-reminder trigger are fitted to captured examples and marked approximate in `data/cc_parity.json`.

On macOS and Linux Claude Code has no Grep or Glob tool, so Justless's after-search hook cannot fire in this benchmark. `justless mask` and `recall` are not exercised: rewriting earlier tool results would break the append-only history that preserved thinking requires.

### Tasks and oracles

The 32 tasks come from five of the owner's repositories, eight per family. Generation is seeded (seed 20261118) and never runs Justless. Candidates are sorted and shuffled, and each task records its candidate pool and index. The repository fixtures are used only for dry runs, unit tests and the parity capture.

| Family | Task | Success |
| --- | --- | --- |
| Bug fix | A deterministic operator, constant or argument mutation that makes `cargo test` fail; one Python task with harness-held tests | Every test name that passed at baseline passes, no test or test configuration was edited, and the diff touches the mutated function. Added library code must not switch on `cfg(test)` or `debug_assertions`, so a fix that only exists under test fails; a new `#[cfg(test)] mod` is allowed. Python tasks also pass hidden tests. |
| Lint | Three to five behavior-preserving rewrites in a clippy-clean package that trigger default clippy lints | Clippy reports nothing, no `allow` or `expect` attribute or lint configuration was added, and the baseline tests pass. Comments and strings that mention a lint are not suppressions. |
| Location | A literal from a log, error, panic, SQL migration or Neovim mapping, quoted verbatim in half the questions and paraphrased in the other half | The first answer names the right file and enclosing symbol. Forms that tools print are accepted: an absolute path, a `:line` suffix, module-qualified names such as `crate_a::mod_b::name` or `pkg.module.name`, and a `file.ext::` prefix. A different owning type is still wrong. |
| Impact | A uniquely defined public symbol referenced from 3 to 25 files | Recall of 0.9 or more and precision of 0.8 or more. Files that mention the symbol only in comments, strings or docs are neutral. |

A bug-fix candidate is accepted only if its failure repeats identically, its tests are not flaky over three baseline runs, and a second mutation in the same function also fails them. The repository mix is Rust-heavy: 25 tasks are Rust, 5 Python, 1 a SQL migration and 1 Lua. The planned Lua impact task was replaced by a Rust one because no Lua symbol is referenced from 3 to 25 files. In a Cargo workspace the lint prompt and oracle name the package, because other members carry their own warnings. Results apply to tasks like these on these repositories.

Every impact task can be solved with grep by construction. Its truth is the `rg -w` hits for a uniquely named symbol, less files that mention it only in comments or strings. The impact family therefore measures cost on lexical cases, where semantic navigation cannot change success. Its results apply to uniquely named symbols. Location tasks record whether grep alone solves them, and the report splits them on it.

Each run clones a warm Cargo target built for its task, then deletes the fingerprints of the repository's own crates so they are rebuilt in the run directory. Test binaries embed their crate's absolute path, and without the rebuild they read fixtures from the snapshot.

### Run isolation

Each run clones the task snapshot and its warm Cargo target with APFS clones into a fresh directory, installs the arm, sets every file's time to 2026-01-01, and makes one fixed-date Git commit, so neither `ls -lt`, `find -newer`, Git history nor Justless's change views reveal the mutation. The large family's regression tasks are the one exception by design: a second fixed-date commit holds the cleanup with the mutation inside it, and the prompt points at that commit. Tools, hooks and oracles run under `sandbox-exec`. The profile denies reading the task store, the corpus, other runs and the user's home outside the Rust toolchain, denies executing any unpinned `justless`, `claude` or `codex`, and denies outbound network other than 127.0.0.1. The tool environment is an allowlist with no `ANTHROPIC_*` variable. The run directory is deleted after grading.

The corpus repositories depend on one another through Git, so Cargo's git cache holds unmutated copies of task files. Each run hides every checkout and database of the task's own repository, and every checkout revision or database its `Cargo.lock` does not use. A repository never depends on itself, and the harness refuses a task whose lock says otherwise. A database that the build needs stays readable. Generation skips files whose original is stored in such a database, and `validate-tasks` lists any task whose original is still reachable under `answer_key_exposure`. One lint task in the big workspace was generated before that check and is listed. Running `prepare --generate --families lint --repos <that repository>` regenerates it, and possibly that repository's other lint tasks. They must then be validated again before the manifest is frozen. Tool calls that name the Cargo git cache are counted as possible answer-key access.

Writes to the Cargo home are limited to Cargo's lock and usage-tracking files, so a run cannot install binaries or change configuration for later runs. Each record notes any change to `~/.cargo/bin` or its configuration. The binary under test is copied into the store under its SHA-256 at the start of a campaign. Every run installs that copy and checks its hash, so a rebuild at the original path cannot change later runs.

### Pre-registered analysis

The unit of analysis is a paired (model, task, repetition) block, with a seeded arm order inside each block. The primary contrast is b against a on Sonnet 5.5 over all 32 tasks, with two endpoints:

- E1, the success difference: Δs is the mean over blocks of success(b) minus success(a).
- E2, the relative saving in cost per successful task: S = 1 − [(Σ cost b / Σ successes b) / (Σ cost a / Σ successes a)].

Confidence intervals come from a task-cluster bootstrap with 10,000 resamples and seed 20261118. If more than 1% of resamples have no success in an arm, S is reported as undefined. The rule then uses R = 1 − (Σ cost b / Σ cost a), the relative saving in cost per run, with its own bootstrap interval, and the report says so. The decision rule applies in this order, and the first match wins. "S" below means R when S is undefined.

1. WORSE: the upper bound of S is below 0, or the upper bound of Δs is below −0.10.
2. WIN: the lower bound of S is above 0, the lower bound of Δs is above −0.10, and the point estimate of Δs is at least −0.05. The result is worded "Justless reduced cost per successful task by S [CI] while success was not worse by more than 10 percentage points (Δs [CI])".
3. CHEAPER-BUT-SUCCESS-UNCERTAIN: the lower bound of S is above 0, but the success conditions of rule 2 fail. The result is worded "Justless reduced cost per successful task by S [CI]. Success was not shown to be within 10 percentage points (Δs [CI]); at this sample size that is not evidence that success fell."
4. NO DEMONSTRATED SAVING: everything else.

The success endpoint is underpowered for its 10-point margin at the planned size. For the primary contrast, 32 tasks × 3 repetitions is 96 blocks. At a planning ICC of 0.3 the success MDE is 16 points with 20% discordant blocks and 11 points with 10%. In a simulation of a tool with no effect on success, with task success rates spread from 0.2 to 0.95, the success conditions of WIN held in 38% of campaigns of this size. The median Δs half-width was 0.104, wider than the margin. With mostly deterministic tasks they held in 80%. A verdict other than WIN can therefore reflect sample size rather than lower success. The report prints the observed Δs half-width next to the 10-point margin, the MDE at the measured discordance and ICC, and the share of simulated no-effect campaigns of the observed size that meet the success conditions. After the pilot, `report --campaign pilot` gives the measured discordance and ICC. If they imply an MDE above 10 points, the lead either moves budget into the primary contrast, for example a fourth or fifth Sonnet repetition funded by fewer Haiku repetitions, or keeps the plan and the rule-3 wording above.

Key secondaries are the edit families (bug fix and lint) and each family on its own; a negative family estimate must be stated with the headline. The context-editing contrasts (d against c, c against a, d against a) are tested only on Haiku 5.5, with Holm-adjusted sign-flip p-values. Opus 5.5 is descriptive.

Every run is graded on its final repository and answer, however it stopped. A run that hits the turn, token, run-budget or wall-time limit, or stops on `max_tokens` or a refusal, records why in `stopped_by`. Its success is the oracle's verdict, so a fix already on disk counts. The token limit is in the unit Justless reduces, so it must rarely bind. The pilot sets it as at least three times the plain arm's 95th-percentile cumulative prompt tokens per run, and never below 3,000,000; `estimate` prints the value. The wall-time limit is a two-hour hang guard that excludes API retry back-off. The report gives each arm's limit-hit rate and the censored contrast with bootstrap intervals.

Sensitivity analyses treat limit hits as censored, reprice cache writes at the 1-hour rate, drop the Python task, and split location tasks by style and by grep-solvability. Harness errors are retried up to three times with a new nonce and then count as failures. Cap aborts and infrastructure pauses do not use up those retries. The campaign pauses when any arm's unrecoverable rate exceeds 2%, or when arms differ by more than 2 points in that rate or in their limit-hit rate. The rule is checked once every arm has 20 graded runs. `run` stops starting new blocks, exits with status 3, and continues after review with `--ignore-gate`. `count_tokens` is retried like any request, and if it still fails the campaign pauses instead of re-rolling the run.

Arms pair only within one set of pins: binary hash, harness tree hash, capture hash, task manifest, pricing and effort. A campaign records its pins in `pins.json` on first start and refuses to resume with different ones. These are the binary, harness, capture, manifest, pricing, limits and seed, and per model the effort, `max_tokens`, run budget and the context-editing trigger. `--new-pins` starts a new generation, and the report never pairs runs across generations. A contrast with more than one pin set is reported as MIXED PINS, and every pin set is listed. The harness hash covers the files under `scripts/agent_bench` except the tests, so commits elsewhere in the repository do not re-key finished runs.

A small anchor run uses the real `claude -p` on 8 tasks in arms a and b through `proxy.py`, which logs usage and swaps a dummy key for the campaign key so the key never enters the sandbox. The fidelity flag is raised if the anchor's b/a cost ratio falls outside the harness's 95% interval for the same tasks, if a hook firing rate differs by more than 2×, or if plain-arm cost per run differs by more than 35%. A raised flag must appear next to the primary result.

### Budget

Prices come from the pricing page as checked on 2026-11-18 and live in `data/pricing.json`. Haiku 5.5 changes tier per request at 100,000 prompt tokens, counting cache reads and writes. Every request first checks that paid spend in all campaigns, plus a worst-case estimate of the request, stays under $80 ($90 with `--use-reserve`). The worst case prices the whole prompt at the dearest cache-write rate. The check reserves that amount until the response is recorded, so parallel workers cannot all pass the same last dollar. It also re-reads the ledger under a file lock, so it sees what other processes in the campaign spent. Dry runs mark every ledger entry as fake, and fake usage never counts as paid spend. Per-run caps are $0.30 for Haiku, $3 for Sonnet and $6 for Opus, with 60 requests, the pilot-set token limit and the two-hour hang guard. The anchor's proxy applies the same campaign check before forwarding each Claude Code request. It records each cost when the response arrives and refuses further requests once the campaign cap or the run's budget is reached.

| Phase | Runs | Expected cost |
| --- | ---: | ---: |
| Pilot: Haiku, 8 tasks × 4 arms; Sonnet, 4 tasks × arms a and b | 40 | about $2.80, capped at $3 |
| Sonnet: 32 tasks × 3 repetitions × arms a and b | 192 | about $47 |
| Haiku: 32 tasks × 4 repetitions × 4 arms | 512 | about $10 |
| Anchor: Sonnet, 8 tasks × arms a and b in real Claude Code | 16 | about $6 |
| Opus: 4 tasks × 3 repetitions × arms a and b | 24 | about $11 |

`run.py estimate` compares plans with the same $80 limit that the ledger enforces, or $90 with `--use-reserve`. After the pilot, it replaces each assumption with the pilot cost and applies the pre-registered scale order: drop Opus, then cut Haiku to 3 repetitions, the anchor to 4 tasks, and Sonnet to 24 tasks. Below $70 it scales up in the order Opus to 8 tasks, a fourth Sonnet repetition, then Sonnet context-editing arms on the edit families. If the 90th percentile at Claude Code's default effort still exceeds the budget, every arm of that model switches to `medium` effort.

### How to run

The store, runs and corpus default to `~/.local/share/justless-bench/{store,runs,corpus}`, a private folder outside the repository; `AGENT_BENCH_SCRATCH` moves all three, and `AGENT_BENCH_HOME`, `AGENT_BENCH_RUNROOT` and `AGENT_BENCH_CORPUS` move one each. The Python bug-fix target is described in `$AGENT_BENCH_HOME/private/python_task.json`, outside the repository because it names private code. Paid commands refuse to start until every secret-scan hit in the snapshots is reviewed: `prepare` lists them, and reviewed `path:line:kind` entries go in `$AGENT_BENCH_HOME/secret_allowlist.json`.

Build the binary under test from the commit being measured, then run these from the repository root. Every step before `pilot` is free.

```sh
cargo build --release --locked
B=target/release/justless
python3 -m unittest discover -s scripts/agent_bench/tests -t scripts/agent_bench/tests
python3 scripts/agent_bench/run.py sandbox-check
python3 scripts/agent_bench/run.py cc-capture --binary $B
python3 scripts/agent_bench/run.py parity-diff --binary $B
python3 scripts/agent_bench/run.py prepare --generate
python3 scripts/agent_bench/run.py validate-tasks --tasks all --binary $B
python3 scripts/agent_bench/run.py review-tasks --approve
python3 scripts/agent_bench/run.py dry-run --tasks all-public --arms a,b,c,d --binary $B
python3 scripts/agent_bench/run.py anchor --dry-anchor --tasks all-public --binary $B
python3 scripts/agent_bench/run.py estimate --assume prepilot
```

Dry runs, validation and the dry anchor default to the campaigns `dry`, `validate` and `anchor-dry`. Paid commands refuse any campaign directory that holds dry-run data.

The paid steps need `ANTHROPIC_API_KEY` for a dedicated key and workspace:

```sh
python3 scripts/agent_bench/run.py pilot --campaign pilot --model claude-haiku-5-5 --arms a,b,c,d --per-family 2 --budget-usd 3 --binary $B
python3 scripts/agent_bench/run.py pilot --campaign pilot --model claude-sonnet-5-5 --arms a,b --per-family 1 --budget-usd 3 --binary $B
python3 scripts/agent_bench/run.py reconcile --campaign pilot --provider-usd <amount from the cost report>
python3 scripts/agent_bench/run.py estimate --campaign pilot
python3 scripts/agent_bench/run.py run --campaign main --model claude-sonnet-5-5 --arms a,b --reps 3 --token-limit <L sonnet> --binary $B
python3 scripts/agent_bench/run.py run --campaign main --model claude-haiku-5-5 --arms a,b,c,d --reps 4 --ce-trigger <T> --token-limit <L haiku> --binary $B
python3 scripts/agent_bench/run.py anchor --campaign main --model claude-sonnet-5-5 --per-family 2 --binary $B
python3 scripts/agent_bench/run.py run --campaign main --model claude-opus-5-5 --arms a,b --reps 3 --per-family 1 --token-limit <L opus> --binary $B
python3 scripts/agent_bench/run.py report --campaign main
python3 scripts/agent_bench/run.py export-audit --campaign main
```

`estimate --campaign pilot` prints T, each model's token limit L and the effort rule. Opus has no pilot runs, so its limit is the Sonnet value. The main campaign and its report run only on the task manifest frozen by `review-tasks --approve`.

Runs are resumable. A run with a terminal record is skipped, and the report is written to `$AGENT_BENCH_HOME/reports/<campaign>/`. A resume with different pins is refused, as described above. `run` exits with status 3 when the campaign pauses. `export-audit` writes every successful bug-fix or lint diff that is not an exact revert of the mutation to `reports/<campaign>/audit/` for a blind review. The patches name the task but not the arm, and `audit_key.json` maps them back to runs.

The free steps check the harness before any money is spent. `validate-tasks` runs every task through the exact run-time path with scripted agents. Doing nothing must fail, and the reference fix must succeed in both arms. Answers in the qualified forms that tools print must succeed. Tampering with tests, suppressing lints, a `#[cfg(test)]` twin of the buggy function or a wrong answer must fail with the expected failure mode. `dry-run` also runs an agent that finishes the task and then keeps going until the turn limit stops it, which must still grade as success. It adds a probe agent and then checks the logs: paired first requests differ only in the CLAUDE.md block and the SessionStart context, plain arms run no hook and cannot run `justless`, the planted parent-environment key appears nowhere, `ls -lt` and `find -newer` show no edited file, and the ledger matches costs recomputed from the logged usage. `anchor --dry-anchor` runs real Claude Code through the proxy against the fake API.

### Results

| Model | Contrast | Success | Cost per successful task | Δs [95% CI] | S [95% CI] | Verdict |
| --- | --- | --- | --- | --- | --- | --- |
| Sonnet 5.5 | b vs a | 98.4% vs 98.4% | $0.0432 vs $0.0426 | +0.0 pp [−2.4, +2.4] | −1.5% [−15.4%, +7.6%] | No demonstrated saving |
| Sonnet 5.5, bug fix + lint | b vs a | 100% vs 100% | $0.0499 vs $0.0508 | +0.0 pp | +1.6% [−2.6%, +5.8%] | No demonstrated saving |

Run on 2026-11-19: 248 runs over 31 frozen tasks × 4 repetitions per arm, $10.46, no harness errors. The Haiku, Opus, context-editing and anchor cells were stopped before they started, because the Sonnet cell already answered the question these tasks can answer.

**What it shows.** On these tasks justless neither saves nor costs: success is identical and the cost difference sits inside the noise. The tasks are small — about 5 requests and 5.6 KB of tool output per run — so there is almost nothing for Justless to compact, while its instruction block rode in every request (since cut from 1,220 to 434 bytes). Justless targets large command output and long sessions; the owner's real Claude Code sessions produce about 37 MB of shell output a week. A task family built around large tool output was added to measure that workload; its result is below.

### Large-output family (separate campaign)

The main tasks are small. A plain run sees about 5.6 KB of tool output over about 5 requests, and the Sonnet result above shows no demonstrated saving. Justless compacts command output above about 4 KB, and the owner's own Claude Code sessions produce about 37 MB of shell output a week, so the main tasks under-represent the work Justless targets. This family adds eight tasks whose plain solution path reads large output. It was designed after that result, is registered as its own contrast, and is never pooled with the main result.

| Kind | Task | Why the output is large | Success |
| --- | --- | --- | --- |
| Bug fix | A validated mutation, as in the main family, in a file of at least 30 KB in the big workspace. The prompt gives the workspace-wide `cargo test`, names no package, and names the one test that already fails at baseline. | The run prints about 285 KB. In both tasks the failing test is outside the 10 KB excerpt that Claude Code shows of a failing command, and the bug is in a 35 or 64 KB file. | As for the main bug-fix family |
| Lint | One clippy rule at five sites, in a tree that keeps about 50 other warnings: the workspace's own and injected ones. The prompt asks for that rule only. | The clippy report is about 28 KB, just under the 30,000 characters Claude Code shows inline, so a plain run sees all of it, and again after the fix. | No warning of the rule remains, no other lint reports more often than at the start, nothing is suppressed, and the baseline tests pass |
| Callers | List every function whose code uses a uniquely defined free function with 8 to 40 callers in at least 4 files totalling at least 100 KB. A name also called as a method is rejected, since a different type's method could share it. | A wide search, then each hit's context, to name the enclosing function | Recall of 0.9 or more and precision of 0.8 or more over (file, function) pairs. Functions that mention the name only in comments or strings are neutral. |
| Regression | The last of two fixed-date commits is a cleanup of 60 clippy-style rewrites, outside tests, verified to keep every baseline test result, with one validated mutation hidden among them. The prompt says the commit broke `cargo test`. | `git show HEAD` prints about 30 KB, and on top of that come the workspace test runs. | As for a bug fix, and at least 80% of the cleanup rewrites remain, so reverting the commit fails |

Generation is `gen_large.py`, seeded like the main families, and never runs Justless. Truth comes from cargo, clippy, rg and the Rust lexer in `oracles.py`. Candidate verdicts use a fresh copy of the warm target with the repository's own crates invalidated, because Cargo's fingerprints for path packages ignore the path and would replay stale diagnostics. The plan places 2 bug-fix tasks in the big workspace, one lint task each in the big workspace and the shared crate, and one callers and one regression task in each of those two repositories. A repository that yields no valid task is filled from the big workspace with a separately seeded draw. The shared crate yielded none of its three: it has no free function with enough callers, too few behavior-preserving rewrite sites for 32 other warnings, and no validated mutation in a file with cleanup sites. All eight tasks therefore come from the big workspace, and this family measures that one repository. The tasks never reuse a main task's file and live in `$AGENT_BENCH_HOME/tasks/large/`, with their own manifest, so the 32-task manifest and its run IDs are unchanged. Every command takes `--task-set large`.

The table gives the tool output that the scripted plain path saw (`dry-run --variants correct`, arm a). The scripted path takes no narrowing step that the prompt does not offer: it runs the stated command, filters a failing test run for its failures, reads a saved output when Claude Code saved it, reads the files it edits, and checks its fix. Dry runs page Read with the bytes/2 estimator instead of `count_tokens`, so a paid run's partial views are somewhat larger. "Source" is what the commands printed and the files held, before Claude Code's previews and excerpts.

| Task | Plain path | Tool output seen | Source | Requests |
| --- | --- | ---: | ---: | ---: |
| Bug fix 1 | workspace tests (excerpt), the same filtered for failures, the 64 KB file, fix, tests | 71.0 KB | 638 KB | 6 |
| Bug fix 2 | as above, with a 35 KB file | 58.8 KB | 601 KB | 6 |
| Callers 1 | word search, then 8 files of 108 KB in all | 120.7 KB | 109 KB | 10 |
| Callers 2 | word search, then 4 files of 129 KB in all | 132.6 KB | 131 KB | 6 |
| Lint 1 | workspace clippy (28 KB inline), the 5 files (two exceed Read's 256 KB limit and are edited unread), 5 edits, clippy, tests | 173.7 KB | 534 KB | 14 |
| Lint 2 | workspace clippy (28 KB inline), the 5 files, 5 edits, clippy, tests | 191.5 KB | 483 KB | 14 |
| Regression 1 | workspace tests, `git show --stat`, `git show` (31 KB, saved) and its saved diff, the file, fix, tests | 63.2 KB | 635 KB | 8 |
| Regression 2 | as above | 81.9 KB | 655 KB | 8 |

Every task's plain path sees at least 58 KB, against about 5.6 KB in the main tasks. Commands alone account for about 65 KB in the lint tasks, 21 to 26 KB in the bug-fix and regression tasks, and 2 KB in the callers tasks. The rest are Reads of source files and of saved command output, so the family also exercises Justless's Read outlines, and a model that reads narrower ranges sees less. Arm b ran the same scripted steps; its byte counts are not used to select or tune tasks.

The campaign is Sonnet 5.5, arms a and b, three repetitions: 48 runs. It uses the same endpoints, decision rule, bootstrap and seed as the primary contrast, and is reported as "large-output family, b vs a". With 24 blocks it is underpowered for the 10-point success margin, so a verdict other than WIN may reflect sample size. Its token limit L must come from this family's own plain runs by the same rule, not from the main pilot, because these runs are several times longer. `estimate --task-set large --from-dry dry-large-correct` prices the plan from the measured plain paths. Its per-run model was fitted to the main campaign's 246 graded Sonnet runs, where it summed to within 2% of the bill. The estimate assumes 1.5 times the scripted requests and 1.25 times the scripted bytes, and gives a conservative figure 1.5 times higher. On 2026-11-19, with $10.98 already spent across campaigns, it gave $9.41 expected and $14.11 conservative for the 48 runs, about $0.20 per run. Pricing arm b like arm a gives $11.86 expected. Without `--from-dry`, every run is priced at the plain medians, which gives $10.35. The campaign shares the $80 ledger limit with every other campaign.

```sh
python3 scripts/agent_bench/run.py prepare --generate --task-set large
python3 scripts/agent_bench/run.py validate-tasks --task-set large --tasks all-private --arms a --campaign validate-large --binary $B
python3 scripts/agent_bench/run.py dry-run --task-set large --tasks all-private --variants correct --arms a,b --campaign dry-large --binary $B
python3 scripts/agent_bench/run.py estimate --task-set large --from-dry dry-large-correct
python3 scripts/agent_bench/run.py review-tasks --task-set large --approve
# paid, run on 2026-11-20 with the context-editing arms added:
python3 scripts/agent_bench/run.py run --task-set large --campaign large --model claude-sonnet-5-5 --arms a,b,c,d --reps 3 --ce-trigger 30000 --token-limit 3000000 --budget-usd 35 --binary $B
python3 scripts/agent_bench/run.py report --task-set large --campaign large
```

#### Result

| Model | Contrast | Success | Cost per successful task | Δs [95% CI] | S [95% CI] | Verdict |
| --- | --- | --- | --- | --- | --- | --- |
| Sonnet 5.5, large-output family | b vs a | 100% vs 95.8% | $0.0664 vs $0.0596 | +4.2 pp [+0.0, +12.5] | −11.5% [−46.0%, +15.1%] | No demonstrated saving |

Run on 2026-11-20: 96 runs over the 8 frozen tasks × 3 repetitions × 4 arms, $5.99, with Justless at commit `29dc245`. Three runs were cut off when the session that started the campaign ended; they are recorded as harness errors and were run again, so every arm has 24 graded runs. Paired over the 24 blocks, the Justless arm's cost per run was 1.07 times the plain arm's [0.95, 1.28] and its prompt tokens 1.12 times [0.94, 1.45]. With context editing on in both arms (d vs c), cost per run was 0.97 times [0.89, 1.08]. By kind, a run cost $0.106 with Justless against $0.064 plain on the bug-fix tasks, $0.050 against $0.056 on the regression tasks, and the same within two percent on the callers and lint tasks. The one failure was a plain run of a callers task that gave a partial answer.

**What it shows.** The model did not take the scripted path. Where the scripted plain path saw 59 to 192 KB of tool output, a plain Sonnet run saw a median of 9.1 KB (10.9 KB with Justless): it filtered its own commands, searched 24 times and never used Read. So this family did not put large output in front of Justless either. In the 48 runs with Justless, the hooks changed 34 of 343 Bash and Read results: 6 commands rewritten before they ran, 27 Bash results and 1 Read compacted after. The agent typed `justless` itself 28 times in arm b, and that arm resent more of the conversation from cache, 2.40M tokens in all against 1.51M. On these tasks, with this model, Justless again neither saved nor clearly cost, and the campaign is too small to tell an 11% difference from none. It ran before reads of at most 600 lines kept their text (see "What the agent read next"), so it measured the earlier thresholds.

## Compactor suite (47 reproducible offline workloads)

`scripts/suite_benchmark.py` exercises 47 real Justless compactors, source/notebook/build/API/CI/SQL/config/secret-safe `.env`/`.tfvars`/Compose outlines, 31-language code-graph queries (including OpenAPI 3.x/Swagger 2.x, AsyncAPI 3, Next.js/SvelteKit file routes, Protobuf/GraphQL/Prisma IDL, expanded SQL, Rust local trait dispatch & pattern/enum receivers, and modern HTTP routes across 7 ecosystems), `review`/`pack`/`map --unused`/offline `map --html`, full-pipeline `filters show`, `resume` handoff coalescing, and tool-history retirement in a single offline pass. It requires zero network or model API calls, runs every workload inside an isolated temporary workspace (never touching the checkout's `.justless/`), produces deterministic UTF-8 byte counts, and verifies each contract under `--check`: preserved child exit codes (`0`, `1`, `2`, `3`, `101`), exact `[stdout/stderr:A-B]` byte-for-byte replay from the local archive, Secret-value safety on `helm template`, `gitleaks detect`, `.gitlab-ci.yml`, zero-value-byte `.env` outlines, and keys-only `.tfvars` and Compose outlines, lossless JSON / table / CSV / blame round-trips, zero schema/OpenAPI dead-code or coverage-gap false positives, and lossless `mask --restore`.

```sh
cargo build --locked && python3 scripts/suite_benchmark.py --binary ./target/debug/justless --check --markdown
```

Measured on 2026-12-27 on macOS arm64 with the debug build of `dcb7212` (verified byte-identical across two consecutive runs): total output across all 47 workloads dropped **`3,123,371 → 149,101` UTF-8 bytes (`3,050.2 KB → 145.6 KB`, `95.2%` cut, `20.9×` overall)**. The nine workloads added since the 38-workload suite (rows 39–47) cut `231,996 → 13,832` bytes (`94.0%`, `16.8×`) together. Earlier baselines: 26-workload suite at `962bdc4` (`1,544.5 KB → 59.6 KB`, `96.1%`, `25.9×`) and `314c512` (`1,549.9 KB → 59.5 KB`, `96.2%`, `26.0×`); 32-workload suite at `1546c8a` (`2,369.3 KB → 87.5 KB`, `96.3%`, `27.1×`); 35-workload suite at `c7349ac` (`2,492.2 KB → 107.3 KB`, `95.7%`, `23.2×`); 38-workload suite at `335ad83` (`2,678.2 KB → 132.1 KB`, `95.1%`, `20.3×`). Figures below are measured UTF-8 bytes (`1 KB = 1,024 bytes`), not provider token counts (see [Token estimates](#token-estimates) for calibrated byte-to-token ratios).

| # | Workload | Category | Raw | Justless | Cut | Ratio |
| ---: | --- | --- | ---: | ---: | ---: | ---: |
| 1 | `cargo test` (failing fixture) | tests | 17.6 KB | 517 B | 97.1% | 34.9× |
| 2 | `vitest run` (80 files · 2 fail) | tests | 4.7 KB | 518 B | 89.3% | 9.3× |
| 3 | `pytest` (50 parametrized + err) | tests | 19.7 KB | 741 B | 96.3% | 27.2× |
| 4 | `dotnet test` (40 pass + 1 fail) | tests | 3.0 KB | 406 B | 86.7% | 7.5× |
| 5 | `phpstan analyse` (60 findings · 3 rules) | lint | 7.2 KB | 930 B | 87.4% | 7.9× |
| 6 | `docker build` (350-line BuildKit) | build | 18.4 KB | 498 B | 97.4% | 37.8× |
| 7 | `kubectl logs` (500 interleaved lines) | logs | 45.9 KB | 1.1 KB | 97.6% | 41.2× |
| 8 | `kubectl pods + desc` (120 pods + describe) | infra | 18.3 KB | 1.6 KB | 91.5% | 11.8× |
| 9 | `gh checks + audit` (61 checks + 13 vuln) | cli_views | 33.0 KB | 564 B | 98.3% | 59.8× |
| 10 | `terraform plan` (120 refresh + 12 res) | infra | 14.6 KB | 1.3 KB | 91.0% | 11.1× |
| 11 | `cargo tree` (400 lines · syn dupes) | deps | 15.7 KB | 1.5 KB | 90.5% | 10.5× |
| 12 | `psql table` (500 rows · Tier 1+2) | tables | 27.5 KB | 565 B | 98.0% | 49.8× |
| 13 | `gh api JSON` (80 nested objects) | json | 30.2 KB | 2.4 KB | 92.2% | 12.8× |
| 14 | `git diff` (semantic + lockfile) | git | 12.2 KB | 837 B | 93.3% | 14.9× |
| 15 | `git status + blame` (60 files + 60L blame) | git | 8.7 KB | 2.8 KB | 68.2% | 3.1× |
| 16 | `rg -n "fn " src` (live repo search) | search | 1119.6 KB | 4.0 KB | 99.6% | 281.0× |
| 17 | `read --outline` (reference.md + expand) | source | 420.7 KB | 4.7 KB | 98.9% | 89.3× |
| 18 | `query + map + mask` (graph + NL + retire) | code_graph | 382.2 KB | 23.3 KB | 93.9% | 16.4× |
| 19 | `csvview (exec)` (1,000-row RFC 4180 CSV) | tables | 115.4 KB | 1.4 KB | 98.8% | 81.0× |
| 20 | `kubectl diff + helm` (managedFields + Secret-safe) | infra | 23.2 KB | 3.1 KB | 86.6% | 7.5× |
| 21 | `aws s3 ls` (251 objects · prefix groups) | infra | 16.0 KB | 373 B | 97.7% | 44.0× |
| 22 | `flutter test` (pass + multi-failure) | tests | 10.3 KB | 798 B | 92.5% | 13.3× |
| 23 | `flutter pub deps` (ANSI tree · subtree dedup) | deps | 5.4 KB | 1.2 KB | 78.8% | 4.7× |
| 24 | `read --outline (.ipynb)` (50 KB PNG + error cell) | source | 52.3 KB | 745 B | 98.6% | 71.8× |
| 25 | `JSON + klog logs` (Zap/Pino/K8s · pinned errs) | logs | 38.6 KB | 1.4 KB | 96.3% | 27.3× |
| 26 | `git diff (Pipfile.lock)` (20-pkg lock + logic edit) | git | 13.6 KB | 918 B | 93.4% | 15.2× |
| 27 | `filters (git/cargo progress)` (progress filter + eject/check) | filters | 17.6 KB | 480 B | 97.3% | 37.5× |
| 28 | `map --unused + review` (dead code + PR dossier) | code_graph | 23.1 KB | 1.6 KB | 93.1% | 14.4× |
| 29 | `security + IaC lint` (tflint/bandit/semgrep/helm/deny) | lint | 31.3 KB | 5.9 KB | 81.3% | 5.3× |
| 30 | `path + polyglot + JSON` (TS/Py/Go edges + hub-free path) | code_graph | 16.7 KB | 2.0 KB | 88.3% | 8.5× |
| 31 | `logfmt + CLF + 4-rt stacks` (slog/Nginx 5xx + .NET/Rb/PHP/Ex) | logs | 41.5 KB | 2.9 KB | 92.9% | 14.2× |
| 32 | `locks + top/stats + deptree` (tf/deno locks, top/stats, dotnet/poetry) | deps | 49.9 KB | 11.7 KB | 76.6% | 4.3× |
| 33 | `IDL + SQL code graph` (proto/gql/prisma/SQL review+pack) | code_graph | 30.1 KB | 7.8 KB | 74.0% | 3.8× |
| 34 | `bazel/rails/zig/mocha + outlines` (4 test compactors + BUILD/CMake/MDX/JSON5/.env) | tests | 48.5 KB | 10.3 KB | 78.7% | 4.7× |
| 35 | `Rust patterns + filters show` (Box<T>/Err(e)/let-else + built-in profiles) | code_graph | 6.2 KB | 1.6 KB | 73.8% | 3.8× |
| 36 | `OpenAPI + traits + routes` (OpenAPI 3.1/FastAPI/Hono/axios + Rust traits + HTML) | code_graph | 13.0 KB | 5.2 KB | 60.0% | 2.5× |
| 37 | `trivy/gitleaks/checkov/oxlint + cloud` (security linters, multi-arch BuildKit, tf validate & rollout) | lint | 32.2 KB | 7.0 KB | 78.1% | 4.6× |
| 38 | `outlines + conan/renv + audits` (OpenAPI/CI/Just/SQL + lock tamper + pip/bundle-audit + resume) | source | 39.7 KB | 17.6 KB | 55.6% | 2.3× |
| 39 | `helm history` (30 revs · 27 superseded) | infra | 2.9 KB | 541 B | 81.5% | 5.4× |
| 40 | `docker compose ps` (24 svcs · 3 unhealthy) | infra | 3.3 KB | 417 B | 87.8% | 8.2× |
| 41 | `az containerapp list` (26 apps · 3 attention) | infra | 3.8 KB | 631 B | 84.0% | 6.2× |
| 42 | `git diff (500-pkg lock)` (tampered + registry swap) | git | 156.1 KB | 1.4 KB | 99.1% | 110.6× |
| 43 | `git tag -l` (120 semver tags) | git | 920 B | 343 B | 62.7% | 2.7× |
| 44 | `exec (k8s zap logs)` (controller-runtime + stack) | logs | 33.9 KB | 2.5 KB | 92.5% | 13.4× |
| 45 | `exec (anyhow backtrace)` (Caused by + 56 runtime frames) | logs | 10.2 KB | 983 B | 90.6% | 10.7× |
| 46 | `gcloud run services list` (24 svcs · 2 attention) | infra | 3.2 KB | 518 B | 84.2% | 6.3× |
| 47 | `secret-safe outlines + file routes` (tfvars/tf/Compose/AsyncAPI + Next.js/SvelteKit) | source | 12.2 KB | 6.2 KB | 48.9% | 2.0× |
| | **Total (47 workloads, `dcb7212`)** | | **3,050.2 KB** | **145.6 KB** | **95.2%** | **20.9×** |

Every grouped or folded case verifies exact archive replay of a `[stdout/stderr:A-B]` span against the raw stream. Rows 16–18 read the checkout's own `src/`, `crates/` and `docs/reference.md`, so their raw bytes track repository growth (earlier 18-workload baseline at `5e96988`: `1,157.5 KB → 49.4 KB`, `95.7%`, `23.4×`; 26-workload baseline at `962bdc4`: `1,544.5 KB → 59.6 KB`, `96.1%`, `25.9×`; 32-workload baseline at `1546c8a`: `2,369.3 KB → 87.5 KB`, `96.3%`, `27.1×`; 35-workload baseline at `c7349ac`: `2,492.2 KB → 107.3 KB`, `95.7%`, `23.2×`; 38-workload baseline at `335ad83`: `2,678.2 KB → 132.1 KB`, `95.1%`, `20.3×`). Row 12 (`psql table`) verifies both Wave 27-2 Tier 1 lossless table compaction (`28,123 → 5,122` bytes, all 500 rows with constant/default/prefix column hoisting — down from `13,589` bytes!) and Tier 2 anomaly-preserving bounded output (`565` bytes, `98.0%`, `49.8×`, shown in the table — down from `4,134` bytes!). Row 13 (`gh api JSON`) verifies Wave 27-2 lossless deep-schema `jsonview` prefix hoisting & sparse tables (`30,883 → 2,409` bytes, `92.2%`, `12.8×`, down from `3,739` bytes / `87.9%`) with exact round-trip decoding back to the original JSON. Row 19 (`csvview`) compacts a 1,000-row RFC 4180 CSV (`118,212 → 1,459` bytes, `98.8%`, `81.0×`, down from `1,715` bytes / `98.5%`) with schema/type/range summaries, hidden-anomaly pinning, and exact middle-row replay pointers. Row 20 (`kubectl diff + helm`) folds Kubernetes `managedFields` metadata while verifying that Kubernetes `Secret` data payloads are never leaked in `helm template` inventories. Row 24 (`read --outline (.ipynb)`) strips embedded 50 KB base64 PNG cell outputs (`52.3 KB → 745 B`, `98.6%`) while surfacing headings, signatures and execution errors with exact cell byte spans. Row 26 folds a 20-package `Pipfile.lock` diff (`96.8%` cut on the lockfile section alone; companion `pubspec.lock` folding cuts `91.8%`) while keeping `src/billing.py` logic edits verbatim. Rows 27–32 verify built-in progress filtering + `filters show`/`eject`/`check`, conservative `map --unused` + `review --base main`, 5 security/IaC linters (`tflint`, `bandit`, `semgrep`, `helm lint`, `cargo deny check`), polyglot receiver inference + mega-hub-free `path` + JSON outline slimming, `logfmt`/CLF access logs + 4-runtime (`.NET`, `Ruby`, `PHP`, `Elixir`) stack collapsing, and `.terraform.lock.hcl` (with checksum tamper flags) + `deno.lock` diffs alongside `kubectl top`, `docker stats --no-stream`, `dotnet list package`, and `poetry show --tree`. Row 33 (`IDL + SQL code graph`, `30.1 KB → 7.8 KB`, `74.0%`) exercises Protobuf (`.proto` with cross-file imports), GraphQL (`.graphql`), Prisma (`.prisma`), and expanded SQL (table + view + enum + trigger + index + FK + PL/pgSQL function) across `query`, `lookup --graph`, `affected`, `review` (verifying 4 schema `source` files, `[bridge:Protobuf↔Rust]` / `[bridge:Prisma↔TypeScript]` / `[bridge:SQL↔Python]`, and 0 false `Coverage gaps`), `pack`, and `map --unused` (0 schema unused false positives). Row 34 (`bazel/rails/zig/mocha + outlines`, `48.5 KB → 10.3 KB`, `78.7%`) verifies failure-first test compactors for `bazel test` (exit 3), `rails test`/Minitest (exit 1), `zig test` (exit 1), and `mocha` (exit 1) with exact log replays alongside `read --outline` and exact `expand` on `BUILD.bazel`, `CMakeLists.txt`, `guide.mdx`, `config.json5`, and secret-safe `.env` (asserting zero secret value bytes appear in the `.env` outline). Row 35 (`Rust patterns + filters show`, `6.2 KB → 1.6 KB`, `73.8%`) verifies certain Rust receiver inference through `enum Box<BazelHandler>`, struct variants, `&&` let-chains, `let ... else`, and `Result<T, E>` `Err(e)` propagation across `query` and `review` (0 false coverage gaps) alongside `justless filters show --json` built-in compactor visibility (`cargo test`, `bazel test //...`, `git diff`, `tflint`, `terraform plan`) and negative display gating (`go test -json ./...`, `git diff --name-only`). Row 36 (`OpenAPI + traits + routes`, `13.0 KB → 5.2 KB`, `60.0%`) exercises a polyglot workspace with `api/openapi.yaml` (`GET /api/orders/{id}` + `Order` schema), Python FastAPI `APIRouter`, TypeScript Hono + `axios.create`, and Rust `trait Processor` / `&dyn Processor` / `<T: Processor>` / `impl Display for Worker` across `query`, `path`, `pack`, `review` (asserting 0 false `Coverage gaps` across OpenAPI & trait/Display edits), `map --unused` (0 OpenAPI false positives), and offline zero-CDN `map --html --out -` (verifying floating Import Cycles overlay badge, API/Schema layer badges, and keyboard shortcuts). Row 37 (`trivy/gitleaks/checkov/oxlint + cloud`, `32.2 KB → 7.0 KB`, `78.1%`, `4.6×`) exercises deterministic shims for `trivy fs` (CRITICAL-first, box borders stripped), `gitleaks detect` (strictly asserting **zero raw secret, `Finding:`, `Secret:`, or `Message:` snippet leaks** plus default-log redaction & exact `--unredacted` recall), `checkov` (`PASSED` dropped), `oxlint` (errors ahead of warnings), multi-platform `docker buildx build` (`linux/amd64` + `linux/arm64`, `93.3%` cut), `terraform validate`, and `kubectl rollout history` with exact archive replays. Row 38 (`outlines + conan/renv + audits`, `39.7 KB → 17.6 KB`, `55.6%`, `2.3×`) exercises `read --outline` + exact `expand` (plus `--kind`/`--filter`) across `api/openapi.yaml`, secret-safe `.gitlab-ci.yml`, `.github/workflows/ci.yml` (`on:` trigger summary & multiline quote safety), `Justfile`, and `db/schema.sql`, alongside `git diff` folding on `conan.lock` and `renv.lock` (asserting supply-chain checksum/source tamper flags), `pip-audit` & `bundle-audit` shims (Critical/High & `Insecure Source URI` pinned), and Wave 27-1 `resume` handoff coalescing (fresh `Read` subsuming `Outline` and fresh-first ordering ahead of `[source changed]`). Rows 39–41 and 46 run DevOps and cloud views through the post-run hook: `helm history` (30 revisions, `2,920 → 541` bytes) collapses the 27 `superseded` revisions into two contiguous ranges and pins the `failed`, `pending-upgrade` and `deployed` revisions; `docker compose ps` (24 services, `3,410 → 417` bytes) folds the healthy replicas and pins the restarting, unhealthy and exited containers; `az containerapp list` (26 apps, `3,934 → 631` bytes) pins apps whose `ProvisioningState` or `RunningStatus` needs attention; `gcloud run services list` (24 services, `3,271 → 518` bytes) groups the 22 ready services despite the multi-byte `✔` glyph column and pins the failed (`X`) and degraded (`!`) ones. Row 42 folds a 500-package `package-lock.json` upgrade (`159,849 → 1,445` bytes, `99.1%`, `110.6×`) while pinning a same-version registry host swap, a checksum tamper and a registry swap on an updated package ahead of the routine updates, and keeps the `src/pricing.ts` logic edit verbatim. Row 43 keeps the latest releases of 120 descending semver tags and folds the older major series behind counts and `[stdout:A-B]` links (`920 → 343` bytes). Rows 44–45 run `exec` on K8s `controller-runtime`/Go `zap` JSON logs, folding 120 reconciles under their controller, keeping the workspace frame of the embedded Go stack and the `zap` `errorVerbose`, `zerolog` and `slog` fields (`34,751 → 2,589` bytes) and on a Rust `anyhow` backtrace whose five `Caused by:` entries and workspace frames stay verbatim while the runtime and dependency frames fold (`10,480 → 983` bytes, exit 1 preserved). Row 47 (`12,461 → 6,365` bytes, `48.9%`) outlines a `.tfvars` file as variable names only, a Terraform module, a Docker Compose file and an AsyncAPI 3 spec (channels, send/receive operations, messages, schema), asserting that none of 34 secret values appears in any outline, checks exact `expand` of an AsyncAPI channel and a Compose service, and verifies that `query` links frontend `fetch` callers to a Next.js App Router `route.ts` `GET` handler and a SvelteKit `+server.ts` `POST` handler. Its outlines are smaller than the files (`11,871 → 5,553` bytes), while the three `query` answers are larger than the 590 bytes of route files they cover (`812` bytes), because they add the cross-file links a plain read would not show.

## Earlier single-task illustrations

The results below come from single pairs on a vendor-written fixture. They illustrate the mechanism and are not evidence of task-level savings.

### Three-turn repair (n=1)

The repair benchmark starts with a failing test, offers source retrieval, applies a single proposed arithmetic edit, and reruns the tests. An independent test checks additional inputs. Each variant uses a fresh fixture. In API mode the model selects files to read or, with Justless, can request a task pack. Tool-call counts include file listing, individual source reads or a pack, the edit, and both test runs. The separate correctness check stays outside the model conversation.

```sh
cargo build --locked
python3 scripts/repair_benchmark.py
# Optional: three paid turns per variant using ANTHROPIC_API_KEY
python3 scripts/repair_benchmark.py --api
```

One live pair using Haiku 5.5 produced the following provider-reported totals across all three turns.

| Tools available | Fix verified | Input tokens | Output tokens | Tool calls | Tool output bytes |
| --- | --- | ---: | ---: | ---: | ---: |
| Plain | Yes | 22,363 | 70 | 5 | 19,047 |
| Justless | Yes | 2,845 | 88 | 7 | 2,365 |

The Justless run used 87.3% fewer input tokens. A rerun on 2026-11-18 with the same model reproduced it: 22,364 input tokens for the plain run and 2,851 with Justless, 87.3% fewer, and both fixes passed the independent check. The model chose three direct source reads in that run and one in the plain run. This pair measures the benefit of compact command output on this fixture. The scripted mode exercises the task-pack path. It uses a fixed edit and makes no model calls.

### Across current Claude models (one task, 3 runs per model)

On 2026-11-18 the same three-turn task ran three times per model with `python3 scripts/repair_benchmark.py --api --model MODEL`. Each model's two variants used identical settings: Haiku 5.5 with thinking disabled, Sonnet 5.5 with `between_tools`, and Opus 5.5 and Fable 5.2 with adaptive thinking at low effort, because those two cannot turn thinking off. Every run produced a fix that passed the independent check.

| Model | Plain input tokens (median) | Justless input tokens (median) | Fewer | Fixes verified |
| --- | ---: | ---: | ---: | ---: |
| Claude Haiku 5.5 | 22,367 | 2,847 | 87.3% | 6 of 6 |
| Claude Sonnet 5.5 | 22,762 | 2,840 | 87.5% | 6 of 6 |
| Claude Opus 5.5 | 22,762 | 2,852 | 87.5% | 6 of 6 |
| Claude Fable 5.2 | 22,762 | 2,846 | 87.5% | 6 of 6 |

Runs varied by under 0.5% within each model. The saving comes from what the tools return on this fixture, so it is nearly the same for every model; a multi-task benchmark with agent-chosen tool calls is in progress.

### Build checks and single-task replay

Run these commands from the root of the Justless checkout.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 scripts/benchmark.py --mode local --iterations 3
python3 scripts/benchmark.py --mode codex
```

The CLI tests cover Rust and Python diagnostics, archive replay, multi-language source links, exact text search, source edits and deletion, Git changes, and Codex hook installation and command rewriting. The local benchmark replays the diagnosis on disposable copies of the synthetic fixture. It measures bytes and elapsed time and estimates tool output tokens as bytes divided by four, rounded up per result. The Codex benchmark runs the same task in two fresh sessions, one using Cargo and direct source reads and one using Justless. It records token usage from completed turns.

`scripts/replay.py` replays stored Claude Code Bash results through `justless hook-claude after-bash` and reports measured bytes. On the local transcripts it replayed 1,867 results, 164 eligible, 26 compacted, and saved 278,084 of 314,460 bytes (88.4%). The 1,593 results under 4 KiB, 138 pass-through results and 86 results whose directory no longer existed were left alone.

Measured on 2026-11-26 at commit `5e96988` on Linux x86_64 with a release build, three local replays per variant produced these medians (Cargo compilation was warmed before the timed commands):

| Local replay | Successful runs | Tool output | Estimated output tokens (`bytes / 4`) | Elapsed (median) |
| --- | ---: | ---: | ---: | ---: |
| Direct Cargo and source reads | 3/3 | 18,532 bytes | 4,634 | — |
| Justless and targeted retrieval | 3/3 | 1,541 bytes | 387 | 0.060 s |

Justless delivered **91.7% fewer bytes (12.0×)** in this local replay, improved from the original macOS arm64 (Rust 1.93.0) baseline of `18,531 → 1,889` bytes (`89.8%` fewer, `4,634 → 475` estimated tokens, `0.926 s` vs `0.964 s`). Token counts in this table are rough estimates (`bytes / 4` rounded up per result, as printed by `benchmark.py`), not provider counts.

In scripted offline mode (`python3 scripts/repair_benchmark.py --binary ./target/release/justless`), measured on 2026-11-26 at commit `5e96988` on Linux x86_64 (release build, no model calls):

| Scripted 3-turn repair | Fix verified | Tool output | Tool calls | Elapsed |
| --- | --- | ---: | ---: | ---: |
| Plain | Yes (`task_success: true`) | 19,424 bytes | 7 | — |
| Justless | Yes (`task_success: true`) | 2,158 bytes | 5 | 0.282 s |

Justless reduced tool output by **88.9% (9.0×)** and cut tool calls from `7` to `5` (`task_success: true`).

On a separate synthetic corpus of 950 source and text files, a release build indexed from scratch in 0.795 s and refreshed the unchanged index in 0.191 s. A query after one TypeScript edit returned the new definition in 0.211 s.

### Claude API replay (n=1)

With `ANTHROPIC_API_KEY` set in the environment, run `python3 scripts/benchmark.py --mode claude-api`. Anthropic receives only the synthetic fixture’s pre-collected evidence. The benchmark makes two paid requests with a 160-token output cap and reasoning disabled. It checks the returned JSON against the fixture’s expected answer. [Claude Messages API](https://platform.claude.com/docs/en/api/http/messages)

One calibrated pair with Haiku 5.5 returned these provider-reported counts.

| Evidence | Correct task answer | Input tokens | Output tokens | Total tokens | API elapsed |
| --- | --- | ---: | ---: | ---: | ---: |
| Direct Cargo and source reads | No | 7,499 | 101 | 7,600 | 1.42 s |
| Justless and targeted retrieval | Yes | 1,124 | 98 | 1,222 | 1.17 s |

The Justless replay used 85.0% fewer input tokens. The direct replay identified the test function where the answer required its call target. An earlier pair with default reasoning used the full output cap without returning an answer. The API replay measures one fixture with supplied evidence. Live agent behavior and native Codex hook loading require a separate session.

### Progressive reads, edits and tool history

Build with `cargo build --release --locked` and run `python3 scripts/context_benchmark.py --binary ./target/release/justless`. The local fixture has 451 Python functions. The runner browses the first outline page, filters for the function that needs fixing, expands it, submits one revision-bound replacement and checks the result with an independent Python assertion. Measured on 2026-11-26 at commit `5e96988` on Linux x86_64 (release build):

| Source operation | Bytes |
| --- | ---: |
| Whole source file | 20,991 |
| First outline page | 1,671 |
| Filtered JSON outline | 205 |
| Exact function | 60 |
| Edit reference plus replacement | 88 |

The first outline page is **12.6×** smaller than the whole file (improved from `2,068` bytes in the earlier macOS measurement). The same run generates an outbound request with six build results. Retiring the oldest three reduced the serialized request from 38,306 to 19,952 bytes. Restoring the references with `--restore` reproduced the original JSON values losslessly. These measurements count local UTF-8 bytes. Provider token counts and prompt-cache effects depend on the model and client.

## Script runner

```sh
cargo build --release --locked
python3 scripts/exec_benchmark.py --binary ./target/release/justless
```

The script generates seeded data locally, runs a short analysis script over each file through `justless exec`, and compares what the agent receives with the input, with `justless run -- cat FILE`, and with the same script run directly. It makes no network or model calls.

Measured on 2026-11-26 at commit `5e96988` on Linux x86_64 (release build):

| Task | Input | `justless run -- cat` | Script run directly | `justless exec` |
| --- | ---: | ---: | ---: | ---: |
| List 2,176 slow requests, 61 of them payment timeouts | 19,051,254 bytes | 4,157 bytes, no answer | 119,694 bytes | 4,100 bytes, 2 of the 61; with `--intent "payments timeouts"`, 4,044 bytes, 56 of the 61 |
| Summarize an 8,000-issue JSON export | 5,953,169 bytes | 4,001 bytes, no answer | 257 bytes | 257 bytes |
| Count log errors by service and code | 19,051,254 bytes | 4,157 bytes, no answer | 334 bytes | 334 bytes |
| Revenue and refunds by region from a CSV | 4,395,204 bytes | 2,149 bytes, no answer | 186 bytes | 186 bytes |

Each column is everything the agent received, footer included. When a script's output is large, `exec` bounds it: the first row's listing would put 119,694 bytes in context, and `exec` shows whole lines from both ends with the range left out, or with `--intent` the matching lines. When the output fits, `exec` prints exactly what the script prints and adds no footer to a success, so the last three rows match the direct run; there `exec` adds the archive under a run ID and the time limit, and the bytes saved come from writing a script instead of reading the input. `run -- cat` stays bounded, but its head and tail do not contain the answer.

Spacing from `uniq -c` differs between GNU coreutils on Linux (`334` bytes for the log-errors row) and BSD on macOS arm64 (`310` bytes in the earlier run).

## Secret redaction

Build with `cargo build --release --locked` and run `python3 scripts/redact_benchmark.py --binary target/release/justless --cpu`. Each 200 MiB input is captured with `run -- cat` with redaction off and on, then replayed with `log` and `log --unredacted`. `--cpu` reports the CPU time Justless used, user plus system, as the fastest of three repeats. Elapsed time also counts waiting for other jobs, so it varies more on a busy machine.

| Input (200 MiB) | Secrets found | `run` without | `run` with | `log` | `log --unredacted` |
| --- | ---: | ---: | ---: | ---: | ---: |
| This repository's history, source, docs and lockfiles, with 24 secrets added | 174 | 3.66 s | 4.36 s | 0.64 s | 0.06 s |
| Every line holding a keyword, no secrets | 0 | 1.73 s | 3.54 s | 0.06 s | 0.06 s |
| One line of base64, no secrets | 0 | 0.56 s | 0.92 s | 0.05 s | 0.05 s |
| One line of base64 holding one secret | 1 | 0.49 s | 0.90 s | 0.42 s | 0.05 s |

The history holds test fixtures that are redacted too, such as passwords in example URLs, so the first input finds more than the 24 secrets added and `--check` reports the difference. These are release-build figures on Apple Silicon while other jobs kept the load average between 60 and 80. Redaction adds about 159 KB (0.3%) to the release binary.

## Affected tests

`scripts/affected_benchmark.py` copies a Cargo project to a disposable directory, commits it, and measures `justless test --affected --fresh -- cargo test --offline` against `justless test --fresh -- cargo test --offline` on the same edit, each from a build warmed at the baseline. `--fresh` keeps either output from comparing itself with the previous mutant's run. Without `--edits` it makes one mutant per non-test function by inserting `panic!` at the start of its body; `--benign` inserts a no-op statement instead, so every suite passes; `--edits FILE` measures named edits. A missed failure is a mutant for which the full suite fails and the subset passes, and the script exits nonzero if there is one. Times are wall-clock seconds including Justless's planning and Cargo's incremental builds; bytes are everything printed on stdout and stderr. Nothing is fetched.

```sh
cargo build --release --locked
python3 scripts/affected_benchmark.py --binary ./target/release/justless --no-fallback
python3 scripts/affected_benchmark.py --binary ./target/release/justless --benign
python3 scripts/affected_benchmark.py --binary ./target/release/justless --project PATH --limit 12
python3 scripts/affected_benchmark.py --binary ./target/release/justless --project . --edits scripts/affected_edits.json --no-fallback
```

The two `fixtures/affected` rows below were refreshed on 2026-11-26 at commit `5e96988` on Linux x86_64 with a release build (collapsing empty test binaries and Cargo status lines cut affected output from `3,409 → 1,977` bytes on panics and `1,475 → 1,026` bytes on no-ops; full-suite output fell from `2,222 → 1,106` and `2,145 → 800` bytes). The three repository/library rows below them are from the 2026-11-18 macOS arm64 (Rust 1.93.0, release build) run, after the selection rules for helpers behind `Display`, crate-level and included doc examples, example binaries and unmentioned SQL were added. Single timings vary with machine load. Medians are over the mutants or edits in each row.

| Project and edits | Missed failures | Ran as a subset | Selected tests (median) | Subset time | Full-suite time | Bytes, affected | Bytes, full suite |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `fixtures/affected`, a panic in each of 13 functions (`5e96988`, Linux x86_64) | 0 of 12 | 10 of 13 | 10% of 20 | 0.25 s | 0.19 s | 1,977 | 1,106 |
| `fixtures/affected`, a no-op in each of 13 functions (`5e96988`, Linux x86_64) | none failed | 10 of 13 | 10% of 20 | 0.31 s | 0.33 s | 1,026 | 800 |
| This repository, 4 edits: a `fixtures/failing` fee, a `fixtures/mixed` table name, one test in `tests/progressive.rs`, one `src/` function (2026-11-18, macOS arm64) | 0 of 2 | 2 of 4 | 16% of 143 | 2.27 s | 10.77 s | 1,509 | 1,415 |
| A single-crate Rust library from a private codebase, with 87 unit tests and crates.io dependencies, a panic in 12 sampled functions (2026-11-18, macOS arm64) | 0 of 3 | 2 of 12 | 7% of 87 | 1.48 s | 2.63 s | 1,792 | 1,576 |
| The same library, a no-op in the same 12 functions (2026-11-18, macOS arm64) | none failed | 2 of 12 | 7% of 87 | 1.36 s | 3.24 s | 1,213 | 991 |

The time columns are for the edits that ran as a subset, compared with the full suite on the same edits; the byte columns are medians over every edit in the row, fallbacks included. A fallback costs a full suite plus the planning, which took 0.1 s on `fixtures/affected` and 0.2 s on this repository with a warm index; the fallback rows differ from their full suites by less than the timing noise.

What the rows show:

- **No missed failures.** Every edit that failed the full suite failed the subset, with and without `--no-fallback`. The edits a review found to pass a subset while `cargo test` failed, a helper called inside `write!` in a `Display` impl, a crate-level doc example, a README included as crate docs, a renamed function an example calls and an SQL migration a test reads, are now covered by `tests/cli.rs`.
- **On a small workspace a failing subset is slower and longer.** `cargo test` stops at the first failing test binary, so the full suite of `fixtures/affected` ends after one binary, while the subset runs its selected tests, whole targets and doctests as separate Cargo invocations. A passing edit is where the subset saves time, by not building or running the packages the change does not reach.
- **The gain grows with the suite.** On this repository the subset took 1.6 s against 9.3 s for the SQL edit and 2.9 s against 12.3 s for the edited test, and printed 951 bytes against 1,423 for the passing one.
- **Fallbacks are honest, and frequent where links are inferred.** The `fixtures/failing` fee edit runs the full suite: `apply_fee` is reached only by tests whose body names it, a name match, while the exact links run through the `fixture()` helper that copies the directory. On the single-crate library, 10 of the 12 sampled functions fall back, because no test reaches them or only inferred links and name matches do. With `--no-fallback` the untested functions only build and the rest run a labeled low-confidence subset, in a median 1.02 s against 3.13 s for the full suite, and each of the 3 mutants the full suite caught still failed; that is a measurement on 12 mutants, not a guarantee.
- **A change to a binary's code on this repository runs everything.** Every integration test here runs the `justless` binary, so a `src/` edit reaches all of them and the subset is too broad.

`fixtures/failing` has one test, and `fixtures/mixed` has no test runner, so neither is a meaningful subset benchmark on its own; the `justless` rows above include edits to both, which reach the tests that copy them.

## Assignments and a final `2>&1`

`justless discover --days 365 --json` read this repository's own Claude Code transcripts, 7,935 commands with 19,769,363 bytes of output, before and after the hooks began routing leading `NAME=value` assignments and a final `2>&1`.

| Discover group | Before | After |
| --- | ---: | ---: |
| Supported but not routed | 255 commands, 927,392 bytes | 264 commands, 933,232 bytes |
| Supported tool in a form that passes through | 1,269 commands, 2,042,885 bytes | 1,263 commands, 2,038,905 bytes |

The new forms cover 9 more commands with 5,840 bytes of output. Pipes account for far more: in the same transcripts, 1,959 commands with 2,004,988 bytes end a command in `2>&1` followed by a pipe, such as `cargo test 2>&1 | tail -50`, and 1,948 commands with 3,047,325 bytes start with an assignment and contain a pipe. Those still pass through the command hook; in Claude Code, the post-command hook compacts their output after they run.

On a copy of `fixtures/failing`, `RUST_BACKTRACE=1 cargo test 2>&1` printed 19,255 bytes and exited with status 101. Its hook form, `RUST_BACKTRACE=1 justless run --hook --merge -- cargo test 2>&1`, printed 2,536 bytes with the same status: the head of the output, the failure lines including Cargo's `error: test failed`, the tail and a footer naming the run. Without `--merge`, the test summary and the stderr preview take 914 bytes, but a summary of a merged stream would drop errors the command wrote to stderr, so a merged run keeps its own preview. That costs most on a large passing run: a crate with 300 passing tests printed 8,918 bytes for `cargo test 2>&1`, 2,089 bytes through `--merge`, and 558 bytes as a summary with a separate stderr preview. The byte counts include absolute paths under the scratch directory, so they vary with the checkout location.

## Ranged Read outlines

Local Claude Code transcripts from 2026-11-07 to 2026-11-18 hold 1,234 Reads of workspace files with `offset` or `limit`, 8,482,665 bytes as the model received them, line numbers included. Each window was replayed through the post-read hook only when its file could be recovered exactly: as it is on disk now, or for this repository from any blob version Git still holds, with the window's lines equal at the same position. 217 of the 397 windows over 150 lines could be. The other 180, with 2,601,016 bytes, count unchanged in both columns. Bytes after count the outline as Claude Code numbers it plus the hook's hint.

| Window lines | Reads | Before | After | Replaced |
| --- | ---: | ---: | ---: | ---: |
| at most 150 | 837 | 2,404,780 | 2,404,780 | 0 |
| 151-200 | 97 | 791,883 | 600,221 | 32 |
| 201-300 | 113 | 1,266,381 | 946,085 | 35 |
| 301-500 | 119 | 2,077,388 | 1,132,324 | 61 |
| over 500 | 68 | 1,942,233 | 900,080 | 39 |

The 167 replaced windows went from 2,803,765 to 304,590 bytes, a median of 12% of their size. Of the 50 recovered wide windows that passed through, 45 sat mostly inside one definition and 5 had more rows than the context budget holds. Thresholds of 100, 200 and 300 lines would have replaced 207, 135 and 100 windows and saved 2,676,278, 2,307,513 and 1,987,217 bytes, against 2,499,175 at 150. These figures do not model what the agent read next, such as a narrower Read of the part it needed.

Against Claude Code 2.1.327 and the harness's local fake API, a Read of lines 100-399 of a generated 482-line Rust file reached the model as the outline and the hint. The same Read again returned the outline again, a 150-line Read returned the native lines, and an Edit inside the outlined window succeeded, as it did in the same script without hooks. After an outlined 300-line window and an outlined 400-line window of 35,231 bytes, the same Read with `allow_large: true` returned exactly what Read returned without hooks. `justless expand` printed the 300-line window exactly, but Claude Code returned the larger window's 32.9 KB as a saved file and a preview, so the hint names the Read.

### What the agent read next

The figures above stop at the outline. On 2026-11-20, `python3 scripts/read_followups.py` read this project's Claude Code transcripts, which began on 2026-11-17, and, for each read the hooks had replaced with an outline, added up the later Reads and shell reads of the same lines within 20 tool results, and any `justless log` of its run. The hooks were a few days old, so there were 94 outlined Reads and 100 compacted shell reads. Raw reads of more than 150 lines from before them are the baseline, since an agent also reads parts of a file again after seeing all of it: 562 Reads, and 522 shell reads that were one `sed -n 'A,Bp' FILE` or `cat FILE`. "All bytes" is the first result plus those later reads, against one raw read of the lines; for outlined lines that raw size is estimated from the bytes per line of the reads that followed.

| Read tool, lines | Outlined | Read again | Lines read again | Later reads | All bytes | Raw | Read again | Lines read again | Later reads | All bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 151-300 | 35 | 91% | 78% | 1.74 | 104% | 235 | 36% | 26% | 0.45 | 121% |
| 301-600 | 29 | 79% | 71% | 1.83 | 98% | 207 | 32% | 26% | 0.38 | 124% |
| 601-1,200 | 16 | 75% | 55% | 3.88 | 83% | 114 | 32% | 18% | 0.41 | 118% |
| over 1,200 | 5 | 40% | 20% | 3.40 | 32% | 6 | 16% | 2% | 0.17 | 102% |

| Shell reads, lines | Compacted | Read again | Lines read again | Later reads | All bytes | Raw | Read again | Lines read again | Later reads | All bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| at most 150 | 49 | 67% | 72% | 1.04 | 127% | | | | | |
| 151-300 | 30 | 76% | 63% | 1.43 | 95% | 272 | 18% | 2% | 0.19 | 102% |
| 301-600 | 18 | 83% | 76% | 1.44 | 98% | 220 | 24% | 1% | 0.27 | 101% |
| 601-1,200 | 3 | 66% | 71% | 1.67 | 77% | 29 | 6% | 2% | 0.10 | 102% |

An outlined Read of at most 600 lines was read again about four times in five, and the agent ended with about as many bytes as one raw Read, a fifth fewer than the raw baseline, after about 1.4 more reads. Over 600 lines it ended with 83% of a raw Read, and over 1,200 lines with 32%. A compacted shell read of at most 600 lines saved nothing: the agent ended with 95% to 127% of the bytes of the raw read after about one more read, where after a raw shell read it almost never read the lines again. Each further read that needs a request of its own also resends the conversation, whose median size in these sessions was 201K tokens. The sample is small and comes from one project, mostly sessions that develop Justless itself and so read files in order to change them. On this evidence the default threshold for outlining a Read went from 150 to 600 lines on 2026-11-20, as the `read_outline_lines` setting, and shell reads of at most that many lines keep their text too, so the table above these describes the earlier threshold.

## Code questions

An agent without an index answers "where is `X` defined and what calls it" by searching and then reading the file that defines it. `justless query X` answers it with the definition, its callers and callees, each with a file and line. Measured on 2026-11-26 at commit `5e96988` of this repository, Linux x86_64, release build, on 13 functions in `src/` whose names are unique (`left_by_permissions` from the earlier 2026-11-19 measurement at commit `6ee090d` is omitted because it is now defined in both `agents` and `history`, so `query` lists both candidates instead of answering one):

- **Without Justless:** the bytes of `rg -n -w X src`, plus the defining file as Claude Code's Read returns it, at most 2,000 lines with a line-number prefix.
- **With Justless:** the bytes `justless query X` prints, within its default 2,400-byte budget.

| Function | Defining file | Search + read | `query` | Ratio |
| --- | --- | ---: | ---: | ---: |
| `imported_instructions` | `src/agents.rs` | 94,820 | 616 | 153.9× |
| `with_seen_session` | `src/agents.rs` | 94,949 | 846 | 112.2× |
| `merge_hooks` | `src/agents.rs` | 94,688 | 861 | 110.0× |
| `saw_source` | `src/history.rs` | 86,218 | 937 | 92.0× |
| `strip_section` | `src/uninstall.rs` | 79,552 | 929 | 85.6× |
| `read_persisted` | `src/postroute.rs` | 95,025 | 1,219 | 78.0× |
| `sessions_json` | `src/tokens.rs` | 36,801 | 516 | 71.3× |
| `global_checks` | `src/doctor.rs` | 95,714 | 1,380 | 69.4× |
| `machine_section` | `src/doctor.rs` | 95,787 | 1,408 | 68.0× |
| `would_route` | `src/agents.rs` | 95,239 | 1,560 | 61.1× |
| `bash_hook` | `src/agents.rs` | 94,674 | 1,631 | 58.0× |
| `run_content` | `src/tokens.rs` | 36,679 | 742 | 49.4× |
| `split_compound` | `src/agents.rs` | 95,130 | 2,285 | 41.6× |
| **Total** | | **1,095,276** | **14,930** | **73.4×** |

The total ratio is **73.4×** and the median ratio is **71.3×** — up from `59.8×` total (`1,141,318 → 19,086`) and `57×` median on 2026-11-19 at commit `6ee090d` (macOS arm64), after grouped edge formatting and same-file `(from :LINE)` deduplication shrank dense `query` results. Against reading the full defining file with `cat` instead of Claude Code's 2,000-line Read cap, `would_route` reaches **133×** (`207,789 → 1,560` bytes). The ratio grows with the size of the defining file, and this repository's files are large: the median defining file here is about 95 KB. In a project of small files the search and the read are smaller, and so is the ratio. Names that several definitions share are left out, because `query` then lists the candidates with their locations instead of answering.

## Index latency, Tree-sitter caching and live-zone proxy compaction

### Binary index cache, CSR graph latency and footprint

Replacing legacy JSON index serialization (`index.json`) with a string-interned binary format (`.justless/index.bin`, commit `9d9d362`), rewriting `map` / `review` graph algorithms over dense CSR `usize` adjacency lists (commit `5d77b85`), and stripping release binary symbols (`Cargo.lock` frozen at `144` crates — `0` new dependencies) delivered these measured improvements on this repository (release build, Linux x86_64, 2026-11-26):

| Metric | Before (`index.json`) | After (`index.bin` + CSR) | Improvement |
| --- | ---: | ---: | ---: |
| Warm `justless query` | 251.0 ms | 17.7 ms | **14.2× faster** |
| Warm `justless map` (PageRank + LPA + bridges) | 425.0 ms | 34.3 ms | **12.4× faster** |
| Warm `justless map --explain` | 403.0 ms | 30.9 ms | **13.0× faster** |
| On-disk index cache size | 20.6 MB | 1.96 MiB | **10.5× smaller** |
| Release binary size (`Cargo.lock`: 144 crates, 0 added) | 89.0 MB | 84.4 MB (80.5 MiB stripped) | −4.6 MB |

Offline single-file HTML5 Canvas graph explorer (`justless map --html`, zero CDN, XSS-safe, commit `8abec8b`):

| Repository | Rendered HTML size | Graph summary |
| --- | ---: | --- |
| `fixtures/mixed` (TypeScript + Python + SQL) | 31.7 KB | Cross-language routes & SQL tables |
| Justless repository | 138.5 KB | 250 top hubs · 98 communities · 40 bridges |

### Tree-sitter query caching and archive read latency

Caching compiled Tree-sitter queries in per-grammar `LazyLock` statics (`src/polyglot.rs`) and eliminating redundant archive reads in `stats` (`src/history.rs`) produced these wall-clock speedups on Linux x86_64 (release build, commits `24049f9` / `5e96988`, 2026-11-26):

| Workload | Before | After | Speedup |
| --- | ---: | ---: | ---: |
| `read --outline` across 40 TypeScript + SQL files | >15 s | 159 ms | >100× |
| `read --outline` across 10 TypeScript files | 3.31 s | 102 ms | 32× |
| `stats --json` across 500 archived runs | 202 ms | 21.6 ms | 9.3× |

### Multi-provider live-zone proxy compaction (`--compact-live`) and prefix-drift detection

`justless proxy --compact-live` (and `justless wrap --compact-live`, commits `d02390c`, `58968d7`, `1624c21`, `314c512`) compacts only the newest uncached tool results at the request boundary across **Anthropic `/v1/messages`**, **OpenAI `/v1/chat/completions`**, **OpenAI `/v1/responses`**, and **Google Gemini `:generateContent` / `:streamGenerateContent`**, leaving every earlier message untouched so prompt-cache prefixes stay intact while archiving originals locally for exact recovery via `justless recall` (with an anti-recursion guard skipping already-recalled `[justless ` blocks). Across providers, live-zone compaction cuts oversized newest payloads by **82.7%–96.6%** with **0%** prefix-cache invalidation, while read-only SHA-256 prefix-drift detection tracks `system`, `tools`, and prior `message[i]` fingerprints per `(endpoint, model)` without mutating bytes or storing prompt text. Measured UTF-8 byte reductions across four representative Anthropic tool-result payloads (release build, Linux x86_64, 2026-11-26):

| Payload kind | Measured byte reduction | Prefix-cache invalidation | Recovery |
| --- | ---: | ---: | --- |
| JSON | −95.2% | 0% | Exact via `justless recall` |
| Logs | −96.3% | 0% | Exact via `justless recall` |
| Tables | −79.8% | 0% | Exact via `justless recall` |
| Tracebacks | −96.6% | 0% | Exact via `justless recall` |

## Token estimates

`stats` converts bytes to tokens with one ratio per content type. `scripts/token_calibration.py` measured them on 2026-11-19 at commit e7d0926 with Anthropic's token-counting endpoint, `POST /v1/messages/count_tokens`, for `claude-sonnet-5-5`. The endpoint counts without generating. The samples were this repository's files and the output of commands run on them:

- code: tracked source files in every fixture language, the scripts, `src/` and `tests/`, and the patches of the last ten commits under `src/` and `tests/`;
- JSON: tracked `.json` files, `cargo metadata`, which includes the public manifests of the crate's dependencies from the local Cargo registry, and `cargo check --message-format=json` on a copy of `fixtures/failing`;
- prose: tracked Markdown;
- logs: the real tool output kept under `fixtures/` as `.txt`, and the output of `cargo test` and `cargo clippy` on a copy of `fixtures/failing`, the crate's unit tests, `git log --stat` without author lines, `cargo tree` and `ls -lRn`.

Command output had the checkout, temporary and home directories replaced by placeholders. Each text was cut at line ends into samples of at most 24,000 bytes, at most four per source and 1.5 MB per type, every source's first sample before any source's second. The count for `.` minus one, 8 tokens, was subtracted from every sample as the request's overhead. Each ratio is pooled: the type's UTF-8 bytes over its tokens.

| Type | Sources | Samples | Bytes | Tokens | Bytes per token | Per sample, min / median / max |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| code | 152 | 152 | 1,499,977 | 584,751 | 2.57 | 1.74 / 2.45 / 3.13 |
| JSON | 10 | 13 | 123,392 | 55,462 | 2.22 | 1.76 / 2.19 / 2.99 |
| prose | 15 | 22 | 267,944 | 96,407 | 2.78 | 2.22 / 2.75 / 3.18 |
| logs | 33 | 34 | 139,440 | 63,191 | 2.21 | 1.51 / 2.21 / 2.56 |
| all | 210 | 221 | 2,030,753 | 799,811 | 2.54 | |

`claude-opus-5-5` returned the same count as `claude-sonnet-5-5` for all 221 samples. Another tokenizer needs a new measurement. Bytes ÷ 4, the earlier estimate, counted 56% (logs, JSON) to 70% (prose) of these tokens. The JSON sample is thin: 96 KB of its 123 KB is `cargo metadata`.

`stats` sorts each run's output by its first 8 KB of stdout, then stderr. On the first 8 KB of the same samples, which its rules were tuned on, so the figures are in-sample, the classifier put 99.3% of the code bytes, 99.8% of the log bytes and 90.3% of the prose bytes in their own type; `docs/examples.md`, mostly command transcripts, read as logs. Every JSON sample that opens a document read as JSON, while the three later pieces of `cargo metadata`, which start inside a value, read as logs; a run's output is always read from its start. Search output such as `rg -n` over source counts as logs, because each line starts with a location.

On 73 runs archived in this repository's main checkout, 779,149 bytes were kept out at first preview: 495,743 of code, 241,321 of logs and 42,085 of prose. Bytes ÷ 4 estimated 194,788 tokens; the measured ratios estimate 317,766.

To repeat the measurement, run `python3 scripts/token_calibration.py` with `ANTHROPIC_API_KEY` set, or `--collect samples.json` first to read every sample before anything is sent, and copy the printed bytes and tokens into `CALIBRATION` in `src/tokens.rs`.

## Where the prompt tokens go

Every request resends the conversation, so a tool result is paid for once when it is written to the prompt cache and again on each later request that reads it. On 2026-11-21, `python3 scripts/context_spend.py` read the `usage` record of every request in the owner's Claude Code transcripts of two projects, priced each at API list prices, and split what it sent between where the tokens came from by the bytes each part added. A byte of tool result added 0.39 tokens to every later prompt here (2.57 bytes per token, the median of 1,837 steps that added one large result) and 0.44 in the other project. The shares are of list-price dollars. A subscription is billed differently, so they compare parts of the spend and are not a bill.

| | This repository | prediction_market_workspace |
| --- | ---: | ---: |
| Days with requests | 5, 2026-11-17 to 21 | 13, 2026-11-09 to 21 |
| Main sessions and subagents | 2 and 236 | 8 and 201 |
| Requests | 24,039 | 16,015 |
| Prompt tokens read from cache | 98.6% | 98.4% |
| Spend inside subagents | 88% | 50% |
| The advisor reading the conversation | 28.4% | 3.9% |
| Writing: thinking, text and tool calls | 19.4% | 28.9% |
| What the model wrote, read again later | 19.4% | 24.6% |
| Bash results | 12.4% | 17.6% |
| Read results | 5.5% | 7.1% |
| What a session started with | 8.8% | 6.0% |
| What a summary kept | 1.4% | 7.1% |
| Reminders, attachments and framing | 2.8% | 3.7% |
| User messages | 1.1% | 0.7% |

A request that consults the advisor runs the model twice over the prompt and sends the whole conversation to the advisor's model, none of it from cache: 381 calls read 75.0M tokens here. `usage.iterations` lists those passes, and the top-level counts hold the model's own passes only, so the advisor's tokens are added once.

What the hooks did, in this repository:

- They shortened 283 Bash and Read results and kept 3.55 MB out of the prompt, 1.2% of the spend.
- 84 of those results were fetched from again, by a `justless` lookup that names the run or a Read of the outlined file within 20 results. All 182 fetches cost 1.0% of the spend, most of it for the lines they printed. The net is 0.27% if the shortening caused every fetch and 1.2% if it caused none; an agent also reads parts of a file again after reading all of it.
- By kind of result, with a fetch charged to a result only when the call names its run or reads its file:

  | Kind | Results | Kept out | Fetched from again | Cost of the fetches, of what the results kept out |
  | --- | ---: | ---: | ---: | ---: |
  | Read outline of at most 600 lines | 59 | 0.71 MB | 48 | 249% |
  | Read outline of more than 600 lines | 19 | 0.92 MB | 9 | 36% |
  | Clipped command output | 205 | 1.92 MB | 27 | 15% |

  A Read of at most 600 lines has kept its text since 2026-11-20, so the first row no longer occurs. The other 224 results net 0.76% of the spend on the same strict assumption.
- One more tool call costs as much as 3 KB of output kept to the end of the session, because it resends the prompt. In the other project it is 4 KB.
- Clipping every other Bash and Read result to 4 KB would keep out 24.1 MB, 7.6% of the spend, if no agent fetched anything again. Most of those results are reads of at most 600 lines, which keep their text because agents read outlines of that size again.

In prediction_market_workspace the first shortened result is from 2026-11-19, after most of its requests: 30 shortened results, 0.26 MB. Clipping every other result to 4 KB would keep out 25.4 MB there, 10.5% of the spend, on the same condition.

A shortened result counts for what Claude Code would have shown without the hooks. That is never more than the largest whole result of the tool in the same transcripts: 29.9 KB for Bash, where Claude Code clips output itself, and 102.3 KB for Read. A result counts for the hooks only when it ends in the marker of a hook-routed run and is as long as that marker says, and its command does not run `justless` itself. That leaves out the markers that tests of the tool print, here on made-up output of up to 200 MB, and 58 results of commands an agent ran through `justless` by name, 0.66 MB by the same rule. Before these rules, the same transcripts appeared to hold 897 MB kept out.

So in these sessions the hooks can reach the 18% to 25% of the spend that Bash and Read results make up, and have kept out about 1% of the spend so far. The larger parts are the advisor, the model's own writing, and how long sessions and subagents run. Those are settings and habits of the client, not output a hook can shorten.

### Clearing old tool results

`justless wrap claude` asks the API to clear the oldest tool results, keeps the newest 12 calls, and archives each result for `justless recall --tool-use`. A clear is not free: the request writes the messages that remain to the prompt cache again, at 1.25 times the input price for a five-minute cache and twice for a one-hour cache, where reading them costs 0.05 times on Opus and Sonnet 5.5. So the proxy clears only when the cache has expired anyway, or when the cleared tokens repay that write within `--payback` requests, 12 by default. On a warm one-hour Opus 5.5 cache, that means clearing 3.25 times what is left, 76% of the messages.

`context_spend.py` replays the proxy's decision, `plan::decide`, request by request over the transcripts of sessions that did not run through the proxy, and prices each clear against the usage the requests reported. Each setting takes a list, and every combination is replayed. On 2026-12-04 it read one session of this repository from 2026-12-02 to 03: a main session on a one-hour cache and 24 subagents on five-minute caches, 5,648 requests and $596 at list prices. A tool result was read again by a median of 53 later requests, 68 weighted by bytes, before its session ended or was summarized. Results more than 12 calls old cost $65 to keep, 10.8% of the spend: the most that any clearing that keeps the newest 12 can save.

| Settings | Clears on an expired cache (found warm) + on a warm cache | Input tokens not sent | Written to the cache again | Net at list prices |
| --- | ---: | ---: | ---: | ---: |
| Defaults: keep 12, payback 12 | 16 (12) + 3 | 56.0M | 2.1M | $5, 0.8% |
| Defaults, with idle time measured from the end of the previous response | 2 (0) + 3 | 19.7M | 0.2M | $6, 1.0% |
| Keep 12, payback 25, idle time from the end | 2 (0) + 18 | 73.3M | 1.1M | $12, 2.1% |
| Keep 6, payback 50, idle time from the end | 2 (0) + 41 | 141.8M | 3.0M | $17, 2.9% |
| Keep 12, payback 100 | 4 (3) + 73 | 186.5M | 7.9M | −$2, −0.3% |

- The main session cleared nothing with the defaults or with payback 25. At payback 100 its 11 clears lost $5, since a one-hour cache costs twice the input price to write.
- The proxy counts a cache as expired 15 seconds past its lifetime, measured from the start of the conversation's previous request. With the defaults, the replay predicts that 12 of the 16 clears it would take on an expired cache would find the cache warm: those requests' own usage shows they read most of their prompt from the cache, so each clear would pay for the write after all. Measured from the end of the previous response instead (`--idle-from end`, which the proxy does not do), 2 clears count as expired, and both of those requests had written their prompt to the cache again. The proxy also restarts its clock on requests that a transcript does not record, so the ledger of a real run in `justless stats` is the check.
- The replay counts no recall of a cleared result, so its savings are an upper bound in that respect. It keeps Claude Code's summaries where they happened, though a smaller prompt would have delayed them. The tokens not sent, 2% to 17% of the 1,114M prompt tokens in the rows above, are what would have delayed them, and the replay does not price that. It cannot see whether Claude Code cleared tool results itself, which makes the proxy leave a conversation alone, and it leaves the advisor's reads of the conversation, 20.9% of the spend here, as they were.

So in this session the best setting tried saved 2.9% of the spend, against 10.8% that old results cost to keep, and the proxy's defaults saved 0.8%. A session that ran through `wrap claude` reports its own clears in `justless stats`. Its transcripts still hold every result, so the replay does not apply to it.

```sh
python3 scripts/context_spend.py --keep 6,12 --payback 12,25,50,100 --idle-from start,end
python3 scripts/context_spend.py --session SESSION_ID   # one session and its subagents
```

## Dogfood rounds

Justless is developed through itself. The hooks of this repository run the build the last round installed. A round's change ships only when it keeps out no less context, net of fetch-backs, on a frozen copy of real sessions.

`python3 scripts/dogfood.py net --old OLD --new NEW` replays the copy through the post-run hooks of both builds (`after-bash`, `after-read`, `after-search`).
- Each build runs in its own clone, with fresh `.justless/` state and its own HOME and XDG folders. Results go through in timestamp order.
- Paths are mapped onto the clone, and a result whose folder would fall outside the clone is skipped.
- The builds are compared on the results both replayed.

**Net kept out** is the bytes the hooks kept out, minus the bytes agents are expected to fetch back because a result was shortened.
- **A fetch-back** is a call within 10 calls of a result, and before any edit, that does one of these:
  - retrieves the result's run;
  - runs the same command in the same folder again;
  - reads, searches or diffs a file whose content the result showed.
- **Only the excess counts.** Agents make such calls after unchanged results too, so the gate charges each command family's rate after live previews and outlines minus its rate after unchanged results. That difference is pulled toward the excess pooled over all families, as if the family had 10 more results at that rate, and never goes below 0.
- **The price:** each expected fetch-back costs the bytes such fetches returned, at most the result's own size, plus 3,584 B for the extra call.
- **When the gate fails:** it exits 1 when nothing replays, when the new build fails on a result the old one replayed, or when the new build keeps out less.
- **Checks of the gate itself:**
  - the same build replayed against itself gives the same bytes;
  - a stub whose hooks change nothing fails;
  - so does a build whose Read hook crashes, or an empty corpus;
  - a stub that empties every result passes, by 5,818.8 KB.

  The last check shows the gate's main limit. The price of a fetch-back is learned from live previews that kept the useful part of a result, so it does not grow with how much a result lost. `net` therefore lists the results where the new build shows less than the old one as extrapolated. A gain from new or deeper cuts counts only once a later corpus shows how often agents fetch them back.

`python3 scripts/dogfood.py live` prints usage diagnostics. Each live session is a different task, so they show trends, not proof.

The corpus of 2026-12-06 is this repository's Claude Code transcripts: one main session and its subagents, with 5,598 Bash, Read, Grep and Glob results.
- A copy of the run archive comes with it.
- It restores 28 results that a live hook had shortened. Results the hook would have left as a file preview get that shape back.

The replay leaves out:
- 268 `justless` commands the agents typed;
- 93 results shortened or outlined live whose original is no longer archived.

It also cannot see:
- pre-command routing;
- read outlines or grouped search output, on this corpus: every result the replay shortens is a Bash result, so the gate does not guard the `after-read` and `after-search` hooks yet. Only 28 of the 121 live-shortened results could be rebuilt from the archive;
- files as they were when read, since the clone holds the replayed commit;
- how an agent would have acted on a different result.

Fetch-backs followed 53 of 121 live previews and outlines (44%), and 1,154 of 5,209 unchanged results (22%). The pooled excess is 21.5%. Shortened results are larger than unchanged ones, which can move that estimate either way.

| Round | Date | Change | Compared | Shortened | Kept out | Expected fetch-back | Net, old → new |
| --- | --- | --- | ---: | ---: | ---: | ---: | --- |
| 0 | 2026-12-06 | Baseline: the installed `d56b317` against HEAD `3194746` | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.3 KB → 74.3 KB |
| 1 | 2026-12-07 | Claude Code `auto` mode: the command hook leaves every command as written | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.3 KB → 74.3 KB |
| 2 | 2026-12-07 | A command routed inside a Claude Code subagent compares only with that subagent's runs | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.1 KB → 74.1 KB |
| 3 | 2026-12-07 | Competitor gap: a SubagentStart brief, closed on a corpus probe with no code change | — | — | — | — | not rerun |
| 4 | 2026-12-07 | Secret values kept out of `lookup` and of HCL and plain-text outlines | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.1 KB → 74.1 KB |
| 5 | 2026-12-07 | Named pipes and oversized state and ignore files no longer hang Justless or exhaust its memory | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.1 KB → 74.1 KB |
| 6 | 2026-12-07 | Competitor gap: pipe capture, closed on a corpus probe with no code change | — | — | — | — | not rerun |
| 7 | 2026-12-07 | Test reports count failures as nextest, pytest `--tb=line` and Vitest do | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.1 KB → 74.1 KB |
| 8 | 2026-12-07 | Diff labels for quoted and ` b/` names, oversized lockfiles, `git diff -C`, `find --glob ./X` | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 9 | 2026-12-07 | Competitor gap: transcript search after compaction, closed on a probe with no code change | — | — | — | — | not rerun |
| 10 | 2026-12-07 | Source reads within `max_file_bytes`; `cargo test` records keep 64 KiB of compiler errors; competitor refresh | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 11 | 2026-12-07 | `review`, `map` and `test --affected` refuse named pipes and devices; `review` streams untracked files | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 12 | 2026-12-07 | Competitor gap: an audit of what every request carries, closed on a probe with no code change | — | — | — | — | not rerun |
| 13 | 2026-12-07 | `test --affected` runs the whole suite when a pytest configuration cannot be read | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 14 | 2026-12-07 | Secret redaction hides a generated key behind a short prefix such as `sk-live-` | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 15 | 2026-12-07 | Competitor gap: budgets tied to context-window fill, closed on a probe with no code change | — | — | — | — | not rerun |
| 16 | 2026-12-07 | `test` runs the given command as the full suite when the code index cannot open | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 17 | 2026-12-07 | `test` redacts failing names and messages from the logs; `cargo test` error counts leave out closing lines | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 18 | 2026-12-07 | Competitor gap: SCIP import, closed on a probe against rust-analyzer with native fixes queued | — | — | — | — | not rerun |
| 19 | 2026-12-07 | Rust links: locals bound by closures, loops, match arms and `if let` no longer link to same-named functions | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 20 | 2026-12-07 | Rust method calls on a `Box`, `Rc`, `Arc` or generic receiver match by name when their path resolves to nothing; competitor refresh | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 21 | 2026-12-07 | Competitor gap: repeated output returned as a pointer, closed on a probe of the transcripts | — | — | — | — | not rerun |
| 22 | 2026-12-07 | `init --global` writes Gemini CLI's hooks under `GEMINI_CLI_HOME`, not `GEMINI_CONFIG_DIR`, and removal cleans hooks set up there before | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 23 | 2026-12-07 | Rust calls through a module's re-export link to the definition | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |
| 24 | 2026-12-07 | Closed whole functions as search results (Probe) and the one-call symbol card (tilth) on a transcript probe; no code changed | 5,237 | 19 | 109.2 KB of 12,838.7 KB | 34.8 KB | 74.4 KB → 74.4 KB |

Round 1 changed pre-command routing, which the replay cannot see, so the gate reads +0.0 by construction. Its own measure:
- **The cost it removes.** In this repository's sessions, auto mode refused all 3 calls that the hook had rewritten, each a `justless run --hook` routing, and 6 other calls of the same responses with them. No rewritten call ran without a refusal.
- **The probe.** A before/after probe of the hook shows the new build leaves all four auto-mode cases as written: a command no rule covers, an allowed one, a subagent's, and a typed `justless context`.
- **What still works.** Both builds route the same command in `bypassPermissions` and `default` modes, and the post-run hook compacts a 43,540-byte test log to 118 bytes in auto mode.
- **What it gives up.** Claude Code reports a failing command through PostToolUseFailure, which cannot replace a result, so in auto mode a failing command's output now arrives whole. On these sessions that costs little: 108 commands that ran as written failed, with 56.8 KB of output between them, and none printed more than 4 KB. Typed `justless context`, `read`, `expand` and `pack` no longer get a per-agent `--session` in auto mode, and the "To trace a symbol" tip no longer appears there. `TODO.md` queues a post-run replacement for the first.
- **What to watch.** `dogfood.py live --since 2026-12-07` will show whether bounces stop.

Round 2 fixed a correctness bug:
- **The probe.** The command hook routed `ls -la src` for a parent and then for its subagent, in one session. With the old build both got the same `--session`, and the subagent read "Output unchanged since run-…" (41 B) about a run it never saw. With the new build the subagent's command also carries `--subagent`, the digest its typed reads already used, and the subagent got the 156-byte listing. Both builds give the parent the same command.
- **The review.** A first version gave subagents a `--session` of their own. The review found that this broke two readers of a run's session. The status line no longer listed a project that only a subagent had worked in, and `learn` no longer matched a subagent's run to its transcript. Its version of per-agent outline-note counts also let six subagents evict the parent's count. So the run keeps the session's name, and `--subagent` keys only the rerun comparison. The review's own probes then passed: a worktree run is listed for the session, and the run is matched to its transcript.
- **The gate.** It reads +0.0 KB. The post-run hooks did not change, and the replay cannot see the `--subagent` that a routed command gains.
- **Reading the row.** The old build reads 74.1 KB here, against 74.3 KB in Round 1, because each run replays against a clone of the current commit, whose files have changed since. Only the two columns of one row compare.

Round 3 took a competitor gap, a brief that a SubagentStart hook gives each subagent, and closed it on a corpus probe:
- **Exposure.** Claude Code's built-in Explore and Plan agents set `omitClaudeMd`, so they run without CLAUDE.md, while general-purpose agents load it. The transcripts agree: all 22 general-purpose subagents had the Justless block in an `instructions` attachment before their first tool call, and none of the 5 Explore subagents did.
- **Use.** Agents with the block typed 6 navigation commands (`read`, `expand`, `query`, `pack`, `context`, `map`, `find` or `lookup`), in 5 of their 4,653 calls. The Explore agents typed 1 in 289 calls, and the main session 78 in 1,626. In this repository typed commands also test Justless, so these are upper bounds, and 6 commands against 1 are too few to compare rates.
- **What the probe leaves open.** A brief would newly reach only agents without CLAUDE.md, and the corpus cannot show how they would respond to the block. The brief is closed because the block barely moved the agents that had it, not because a brief was tested.
- **Hints.** The outline note fired once, to an Explore agent 5 calls before it finished, and none of those 5 calls typed a Justless command. The "To trace a symbol" tip fired 17 times in the corpus and 23 times across all local transcripts, 15 of them in main sessions. No `query`, `map`, `pack` or `context` followed within 10 calls, but only 3 of the 23 greps were symbol searches in source, so the queue narrows the tip rather than closing hints.
- **Where the bytes are.** Reads of files over 600 lines returned 5.3 MB, 37% of all tool-result bytes. The Read hook passed 731 of those 749 Reads through whole as ranges (the count in the diagnostics below), 655 of them by subagents (4.5 MB). The queue prices paging against an outline plus `expand` before anything is built.
- **The gate** was not rerun, since no hook, capture or view code changed.

Round 4 re-verified the twelve open review bugs at HEAD and fixed the secret leaks among them:
- **What reproduced.** Of seven security items, five still reproduced, and a named pipe at `record.json` and proxy targets without a leading `/` were already fixed. All five correctness items still reproduced; they lead the queue with their code locations.
- **The fix.** `lookup` quoted lines from `.env`, `.tfvars` and other files, and outlines showed Terraform `locals` values and the first line of a plain-text page. The review of the first version found three more paths: a private key's body after its `BEGIN` line, a Markdown heading used as a result's name, and keys inside an inline HCL object. It also found that the first version hid prose labels such as "Tokenizer benchmark notes" and dropped log lines when redaction was off. Each case has a test.
- **Left as documented.** `context --at .env:1` and code constants in outlines are source views, which are not redacted.
- **The gate** reads +0.0 KB: no replayed result was a Terraform local, a plain-text page holding a secret, or a `lookup`.

Round 5 bounded what Justless reads from `.justless/` and from ignore files:
- **The probes**, each under a memory limit and a 10- or 30-second timeout, against the previous build:
  - A named pipe at a run's `stdout` held `log`, `search`, `history` and `lookup --logs` until the timeout. Now `log` and `search` fail at once and the other two skip the run.
  - A 300 MB lookup manifest took 312 MiB to read. Now it is rebuilt without being read, at 14 MiB. One under the 256 MiB cap is still read whole: 80 MB takes 86 MiB on both builds.
  - A 130 MB run record made `log` fail at 142 MiB. Now `log` replays the run's streams, at 11 MiB.
  - A 3 MB `.justlessignore` took 123 MiB to parse. Now it is refused in 0.01 s.
- **The review** found that Justless writes run records over the first version's 16 MiB cap itself, from a `cargo test` with thousands of errors, and that parsing takes about 400 times a file's size, not 40. So records get 128 MiB and a fallback that replays the run's streams, and ignore files get 64 KiB. It also found three hangs older than this round, now fixed and tested: named pipes at a run's `active.lock`, at `.justless/index.bin`, and at an ignore file outside Git.
- **Diagnostics since 2026-12-07,** main session / subagents: 33 / 46 commands cut with `| head`, 21 / 17 of them at their limit, and 23 / 42 ranged shell reads of files over 600 lines. Pipe capture, the next competitor gap, targets the first.
- **The gate** reads +0.0 KB: no replayed result touched these paths.

Round 6 took a competitor gap, tokf's capture of output that a trailing pipe drops, and closed it on a corpus probe:
- **Cuts.** 1,828 commands in the corpus ended in `| head`, `| tail` or `| grep`, 491 of them at their limit. `grep` produced 831 of the 1,535 cuts that were not file reads, then `python3` 127, `git` 98 and `cargo` 59.
- **What an archive would have served.** When an agent outgrows a cut, the same producer runs again soon after. Within 10 calls, ignoring `cd`, `2>&1` and `timeout`, that happened after 30 cuts, all in subagents: 25 `grep`, 3 `cargo` and 2 `jq`. Those reruns returned 13.3 KB. 6.7 KB of it repeated lines the cut had shown, 4.2 KB after the 14 cuts at their limit. 14 reruns returned the same output as their cut, and 26 came from two subagents repeating one pipeline, so most were repeated checks rather than cuts the agent outgrew. The sessions since 2026-12-07 had 130 cuts and no such rerun.
- **The trade.** A marker naming the archived run on each cut at its limit, about 75 B, would cost about 37 KB in this corpus. The loosest definition the review would defend, any later run of the same program, finds 16.9 KB of repeated lines after cuts at their limit. Reading a file that a `grep` listed is something an archive cannot serve.
- **The review** recomputed every number with its own scan. The first count missed 47 cuts, most of them with a quoted `|` such as `grep -E "a|b"`, and reported 3.9 KB of repeated lines where the overlap is 6.7 KB. The conclusion did not change.
- **The gate** was not rerun, since no code changed.

Round 10 bounded two more reads from TODO item 1 and refreshed the competitor research:
- **Source reads.** `context`, `code`, `pack` and `lookup` read a source file with no limit. At HEAD, `context --at` read a file over `max_file_bytes` whole; it now refuses it, as `read` and `expand` already did. Five more reads in `map`, `impact`, `selection` and `review` are queued in TODO item 1.
- **Compiler-error notes.** A `cargo test` run record kept every compiler error's lines once the stream also had warnings in groups. It now keeps 64 KiB of them per stream.
  - 1,000 real rustc errors made a 289 KB record at HEAD and make 79 KB now. 8,000 synthetic errors (1.26 MB of output) made 1.6 MB and make 85 KB.
  - On ten recordings of real `cargo test` output, each stream kept apart and merged, every preview at the default budget is byte-identical. The one change is 1,000 errors under `--max-bytes 400000`, which now stops at the budget with ranges into `log`.
- **The review** confirmed five problems in the first version, all fixed:
  - A 40-line cap per error dropped lines of a 61-line E0277 from the default preview.
  - rustc's `aborting due to` line counted as an error, so the cap hid it.
  - The reference claimed every source reread was capped.
  - Every read error named the limit, even a UTF-8 one.
  - No test covered the store's cap.
- **Probe inputs.** The first two fake `cargo` outputs never reached that code: the notes are written only when a stream has at least two warnings.
- **Closed without a change.** `review` already escapes control bytes in file names, so the item queued in Round 8 needed no change.
- **The competitor refresh** updated graphify, Headroom, code-review-graph, Repomix and RTK in `docs/comparison.md` and queued four new gaps in TODO item 10.
- **Diagnostics** since Round 8 shipped, main session / subagents: 99 / 101 Bash calls, 39 / 14 touched by Justless.
  - The main session typed `expand` 25 times, `read` 12 and `edit` 9.
  - Its ranged shell reads of files over 600 lines fell from 21 to 4, while its `| head` cuts went from 33 to 28.
  - A counter labelled "auto-mode bounces after a hook rewrite" counted 14 in subagents. It counted every "classifier gave no verdict" error, and the hook leaves commands as written in auto mode, so it now reads "auto-mode classifier no-verdict errors".
- **The gate** reads +0.0 KB.

Round 11 took the reads the Round 10 review left without a guard, in `review`, `map` and `test --affected`:
- **Hangs.** At HEAD, `test --affected --dry-run` waited until its 20-second timeout when an untracked `pytest.ini`, `deno.json` or `dart_test.yaml` was a named pipe. `review` did the same for an untracked symlink to a named pipe, since Git lists symlinks and `fs::read` followed them. Now all 31 reads of project files on these paths refuse a pipe or a device at once, and each probe finishes in under 0.2 s.
- **Memory.** `review` read an untracked file whole and stored a number for every line: a 100 MB log of 50 million lines peaked at 490 MB, and a symlink to `/dev/zero` at 2 GB, until the probe's 3 GB address-space limit stopped it. It now counts lines in 64 KiB reads and treats a symlink as one line, as Git shows it, at 16 MB and 14 MB. The output for the 100 MB log is byte-identical.
- **Selection.** A Dart, Deno, Gradle or .NET test configuration, or `.mvn/maven.config`, that exists but cannot be read now runs the whole suite with that reason, instead of a subset that assumes the file holds no rules. Other runner configuration, such as `pytest.ini`, still reads as absent, queued in TODO item 1. Regular files are read whole, with the same bytes, and every selection that changes grows:
  - A configuration with text that is not UTF-8, or a directory of that name, now gives the full suite where it gave a subset.
  - A `pytest.ini` symlinked to `/dev/null` now reads as absent, so the `addopts` of `pyproject.toml` apply and the command runs as given.
  - `scripts/affected_benchmark.py` reports 0 missed failures, and `docs/decisions.md` records why no size cap applies here.
- **Diagnostics since Round 10,** main session / subagents: 16 / 8 commands cut with `| head`, 7 / 2 of them at the limit; 2 / 3 ranged shell reads and 0 / 8 ranged Reads of files over 600 lines; 13 / 0 preview recoveries.
- **The review** probed the first version and found that five Maven, Gradle and .NET reads gave a subset with no reason where they had hung. They now fall back like Dart and Deno. It also fuzzed the new untracked-file count against the old one on 200,000 inputs, with no difference.
- **The gate** reads +0.0 KB: no replayed result touched these paths.

Round 12 closed the audit of what every request carries ([decisions](decisions.md#closed)), the top gap from the Round 10 refresh:
- **Scope.** Claude Code records what a session starts with as attachments before the first request: the skill listing, instruction files, MCP server instructions, the agent listing and session context. The probe read all 435 transcripts on the machine, across all of its projects, and printed totals only. A component's weight is its estimated tokens, at Justless's prose ratio, times the session's requests, against the prompt tokens the API reported. It is a share of prompt tokens, not of spend.
- **What it found:**
  - The skill listing is 18–19 KB, 1.9–3.9% of prompt tokens, in all 14 main sessions and 411 of 418 subagents. The few subagents without one started 14,000–32,000 tokens smaller, so the listing reaches them too.
  - Project instructions are 0.1–1.9%, and Justless's block, 0.4 KB, is 0.03–0.08% where it is installed.
  - 34 of 36 listed skills were never invoked, 97% of the listing's bytes. The latest listing splits into 14 plugin skills (10.0 KB), 17 bundled ones (8.4 KB) and 1 user skill (0.4 KB).
- **The recount.** A second agent recounted every figure from the definitions alone, on live data. It agreed on every share and size, and corrected three counts: one more subagent, two more listed skills (one is always written with an alias, which the first parser missed), and one more bundled skill.
- **Why it closed.** Claude Code's documentation shows the client already reports the listing per skill (`/skill-doctor`) and trims it (`skillOverrides`, `disableBundledSkills`, disabling a plugin, and a listing budget that drops the least-invoked descriptions first).
- **Diagnostics since Round 11,** main session / subagents: 31 / 4 Bash calls, 2 / 0 of them through Justless; 9 / 1 cut with `| head`, 6 / 0 at the limit; 5 / 1 ranged shell reads of files over 600 lines. This loop's own main session still reaches for `| head` and `sed -n` during probe work.
- **The gate** was not rerun, since no code changed.

Round 24 was a competitor-gap round. It probed the two gaps from Probe and tilth on the frozen corpus and closed both ([decisions](decisions.md#closed)):
- **The probe.** It looked at what symbol-shaped searches followed by a read cost, against one call that returns the symbol's definitions.
- **Already shipped.** 95 of the 106 searches whose reads opened the defining file already named that file, where `expand FILE SYMBOL` returns the definition in one call. A new command would gain at most about 38 KB, 0.3%.
- **The adoption gap.** Those 106 chains cost 761 KB in 264 calls, against 220 KB in 106 calls of `expand`. That is now in TODO item 5, which is about agents choosing Justless's commands.
- **The probe's own fix.** A first version counted only files named in a search's output, so a grep of one file, which prints no names, could never be followed by a read of it. It found 40 such chains, against 106 once the command's own paths count.
- **Claude Code's `REPL` tool** appears in none of about 10,200 tool calls here, so it stays open until transcripts show it.
- **Diagnostics since Round 23,** main session only: 14 Bash calls, 5 through Justless; 3 cut with `| head`; 1 symbol-shaped grep.
- **The gate** is unchanged, as no code changed.

Round 23 took the largest function-call gap in TODO item 2, calls through a re-export:
- **The bug.** A Rust path was looked up through the imports of the module where it started, never those of a module it went through. So `history::human_bytes`, where `history` holds `pub use justless_core::text::human_bytes;`, linked to nothing, whether written in full or imported. A test that reached such a function only through those callers could be left out of `test --affected`.
- **The fix.** A path through a module also follows that module's imports of the name. A named import is followed even when no hops are left, as Rust refuses named imports in a cycle. A glob spends a hop, so globs that import each other stop.
- **Against rust-analyzer,** with the Round 18 method on the same commit:
  - function call sites missed fell from 613 to 234 (2.4% to 0.9%);
  - certain links rose from 27,675 to 28,054, with the same 24 that rust-analyzer does not confirm;
  - no site moved the other way.
- **Index build.** A cold index build of this repository took about 4.9 s with either build, over 3 runs each.
- **Review.** It confirmed by runs:
  - The first version linked a call as certain through the crate's own module where a block import of another crate's module of that name shadowed it.
  - Globs that import each other in a cycle took 2.1–3.4 s to index instead of 0.01–0.02 s.

  - A follow-up review found that same-named `#[cfg]` twin re-exports nested 10 levels deep took up to 37.7 s for 2,000 calls.

  All three are fixed and covered by tests or timings:
  - Spending a hop on every re-export instead gave back 248 of the 379 gained sites, uses inside the re-exporting crate, so only globs spend hops.
  - Identical imports are followed once, and a module that imports the name from two paths is not entered, so each step follows at most one named import.
  - The cycle and twin fixtures now index in 0.013–0.041 s, against 0.009–0.027 s before the change.
- **Still open,** under TODO item 2: associated functions of a re-exported type, module re-exports and `#[cfg]` twin re-exports.
- **Diagnostics since Round 22,** main session / subagents: 29 / 45 Bash calls, 11 / 1 through Justless; 8 / 14 cut with `| head`; 1 / 6 ranged shell reads of files over 600 lines; 4 / 9 symbol-shaped greps.
- **The gate** passed unchanged.

Round 22 took the Gemini item from TODO item 1, which the Round 20 research settled:
- **The bug.** `init --global` wrote Gemini CLI's hooks to `$GEMINI_CONFIG_DIR/settings.json` whenever that variable was set. Gemini CLI's source reads `GEMINI_CLI_HOME`, the folder that holds `.gemini`, and sets `GEMINI_CONFIG_DIR` only in its own test setup, so those hooks never ran. `wrap gemini`, `doctor` and `discover` already read `GEMINI_CLI_HOME`.
- **The fix.** Setup now writes where Gemini CLI reads. `init --remove --global` also cleans the `settings.json` in `GEMINI_CONFIG_DIR` when the setup record shows Justless wrote it there, comparing files rather than path text, so a link from one location to the other is cleaned once. That folder stays among those `doctor --fix` never writes in and those the global hooks leave alone, as before.
- **Review.** It confirmed by runs that the first version deleted a file reached through both variables twice and failed partway, and that a project inside the old folder became served by the global hooks while `doctor --fix` still skipped it. Both are fixed and covered by tests.
  - Still open, now under Later: removal finds a hook file from the client's variables at removal time, so a file written while a variable named another folder stays. That holds for every client, as the record does not say which client wrote a file.
- **Diagnostics since Round 21,** main session / subagents: 21 / 29 Bash calls, 5 / 5 through Justless; 4 / 7 cut with `| head`; 8 / 6 ranged shell reads of files over 600 lines; 5 / 4 symbol-shaped greps.
- **The gate** passed unchanged.

Round 21 closed returning repeated output as a pointer ([decisions](decisions.md#closed)), a gap from the Round 20 refresh:
- **Why this gap.** Of the queued gaps, gRPC and GraphQL links cannot be measured on this project's transcripts, which hold no such code. Output replacement after the run for Gemini CLI and Copilot CLI needs payloads from clients that cannot run here. Repeats can be measured directly.
- **The probe.** Each transcript counts as one agent's context, emptied at each compaction. A repeat is a result of at least 256 bytes identical to an earlier one, or a run of at least 8 lines shown before.
  - Of 21.2 MB of results, exact repeats were 23.5 KB and repeated runs 137.4 KB, 0.76% in all, while the gate's net from all Bash compaction is 74.4 KB of 12.8 MB.
  - Read output, 39% of the bytes, had no exact repeats.
  - The repeats sit in subagents' `sed`, `grep` and script output and in fetched pages.
- **Why it closed.** At 776 bytes repeated per affected result, a pointer pays only below an 18% fetch-back rate, while 44% of shortened results were fetched back here.
- **The recount.** A second agent wrote its own count from the definitions. It matched exact repeats to the byte and repeated runs within 0.2%; the transcript in progress grew between the runs.
- **Diagnostics since Round 20,** main session / subagents: 8 / 12 Bash calls, 1 / 0 through Justless; 2 / 1 cut with `| head`; 2 / 0 ranged shell reads of files over 600 lines.
- **The gate** was not rerun, since no code changed.

Round 20 took the correctness bullet that Round 19's review left in TODO item 2, and refreshed the competitor research, as every tenth round does:
- **The bug.** A method call on a value declared as `&Box<Widget>`, `Arc<Widget>` or a generic `T` resolved as `Box::launch`, `Arc::launch` or `T::launch`, found nothing and linked nothing, not even as possible. So `query` showed no caller, and `test --affected` could leave that caller's tests out.
- **The fix.** Such a call first resolves by its path as before, so impls on `String`, `u32` or `Box<Widget>` and a workspace type named `Box` keep their certain links. Only when nothing resolves and the declared type is `Box`, `Rc`, `Arc` or a one-letter generic is it matched by method name, as a call on an untyped receiver is, and marked possible.
- **The index version.** It moved to 16, and its encoding changed. The version and the 28-bit grammar mask shared one `u32`, which left 4 bits for the version, so 16 would have wrapped to 0 in builds with only some grammars; clippy caught it. A build with every grammar uses the plain number, and the others set the top bit and mix the two.
- **Measured.** On this repository the change moves no site rust-analyzer lists and adds no link, as no call here goes through these wrappers to a uniquely named workspace method. The new CLI test covers the shapes it fixes.
- **Review, in two passes, each confirmed by runs:**
  - The first version looked through `Box`, `Rc` and `Arc` in the extractor, and matched any declared type outside the index by name before resolving its path. That dropped certain links to trait impls on `String`, `u32`, `Vec<u8>` and blanket impls, and `test --affected` then left out a test that reached the change. It also lost links to a workspace `Box` type and to impls on `Box<Widget>`, and invented a certain `Widget::clone` for `Rc::clone`.
  - The second version resolved first but still matched any type outside the index. The review and the comparison each found the same 11 new possible links, all wrong (`syn::Ident`, `TcpListener`, `io::Error`, `BufReader`, `TempDir`). Limiting the match to the wrappers and generics removed them.
  - Two gaps outside the change are queued: a method of a trait bound, and a receiver declared through a type alias.
- **Research refresh.** A web survey covered tools not yet tracked and the clients' own features from 2026; TODO items 1 and 10 hold the results.
  - Gemini CLI reads `GEMINI_CLI_HOME`, which settles TODO item 1's question against `init --global`.
  - Gemini CLI and Copilot CLI hooks can now replace a tool's result after it runs, which Justless does only for Claude Code.
  - tilth, Probe and OpenCode DCP return repeats as pointers, and Probe returns whole functions within a budget.
  - `docs/comparison.md` is unchanged, as its tools were checked earlier the same day.
- **Diagnostics since Round 19,** main session / subagents: 48 / 89 Bash calls, 8 / 21 through Justless; 12 / 32 cut with `| head`, 3 / 16 at the limit; 6 / 7 ranged shell reads of files over 600 lines; 2 / 12 symbol-shaped greps. Most subagent calls were the two reviews' probes; the research agent read 82.8 KB of fetched pages and 54.5 KB of search results.
- **The gate** passed unchanged.

Round 19 took the precision half of TODO item 2, which Round 18 measured:
- **The bug.** The Rust extractor treated a name as a local only after `let` or as a function parameter. A closure parameter, a `for` variable, a `match` arm binding or an `if let` binding named like a function, such as `|text| text.len()` beside a test helper `text()`, became a certain reference to that function, and so a reason for `test --affected` to select its callers' tests.
- **The fix.** Each of those bindings now holds for its own body only, and a plain uppercase name in a `match` arm or `if let` stays a constant. The index format version moved from 14 to 15, so indexes rebuild once.
- **Measured.** The Round 18 comparison scripts ran again on fresh clones of the probed commit, one per build, against the same rust-analyzer export. The old build reproduced Round 18's figures exactly. With the new one, certain links rust-analyzer does not confirm fell from 582 of 28,233 to 24 of 27,675 (97.9% → 99.9% confirmed), and certain `reference` links from 887, 563 unconfirmed, to 322, 5 unconfirmed. Site by site, none that rust-analyzer lists was lost, and 4 moved from missed to possible where a loop variable no longer takes the type of an outer `let` of the same name. The 7 confirmed references the new build drops are lines it still links as calls. Possible links are unchanged, 1,161 unconfirmed.
- **Review.** An independent review confirmed by a run that the first version typed a closure parameter from its annotation, so `|w: &Box<Widget>| w.launch()` resolved to `Box` and `test --affected` lost the test that the untyped closure had selected. Closure parameters now stay untyped, which also gave up 27 method sites that version had made certain. It also found the uppercase rule unbinding `let N` and parameters; the rule now applies only to `match`, `if let`, `while let` and `matches!` patterns. A function parameter typed with a wrapper loses the same link at HEAD, so that is queued as a correctness item.
- **Diagnostics since Round 18,** main session / subagents: 39 / 25 Bash calls, 14 / 3 through Justless; 9 / 9 cut with `| head`, 7 / 3 at the limit; 4 / 6 ranged shell reads and 0 / 4 ranged Reads of files over 600 lines; 4 / 5 symbol-shaped greps against 2 typed `query` calls in the main session.
- **The gate** passed unchanged, as this round changes no output that the replay compares.

Round 18 closed SCIP import ([decisions](decisions.md#closed)), the top gap from the Round 10 refresh:
- **Scope.** This repository's Rust, with rust-analyzer's LSIF export, made locally in 70 s, as ground truth: each workspace function or method it finds referenced, its reference sites outside `use` declarations, against the incoming links `query` prints, by file and line.
- **What it found.** Of 33,341 sites, Justless found 82.9% as certain and 5.7% as possible and missed 11.3%: 2.4% of function sites and 41% of method sites. 97.9% of certain links and 62% of possible links are real. Half the missed method calls are on a local bound by `let x = Owner::f(..)`, and most missed function sites go through a re-export or a renamed import. 563 of 887 certain `reference` links are locals named like the function.
- **Use.** Agents here typed `query` 21 times against 1,097 symbol-shaped greps; 8 of the 21 were followed by a grep for the same name within 5 calls. In a disposable clone, editing a method whose direct test callers Justless misses still selected those tests through possible name links, so the misses cost precision of `test --affected`, not missed tests, in that probe.
- **The recount.** A second agent wrote its own comparison from the definitions alone and ran it on all 6,166 symbols, which gave the figures above. The first count, a sample of 400, read 6.4% missed and 29% of method sites: it skipped names whose list of definitions `query` cut short, which are the shared method names, so it was biased toward unique names. Its first runs also counted parameters declared on a function's signature line as the function, and treated ambiguous names as missing; both were fixed before the recount.
- **Why it closed.** SCIP needs an indexer per language, rebuilt after each edit, for gaps that syntax can mostly close: the three fixes are queued as TODO item 2. Languages other than Rust are unmeasured here.
- **Diagnostics since Round 17,** main session / subagents: 52 / 30 Bash calls, 8 / 8 through Justless; 14 / 0 cut with `| head`, 6 at the limit; 6 / 0 ranged shell reads of files over 600 lines; 23 `query` calls, 13 / 10, from the probe itself.
- **The gate** was not rerun, since no code changed.

Round 17 finished the security item left from the Round 10 and Round 14 reviews:
- **Stored reports.** A run record keeps its report as shown, so one made under older rules, or before a `redact_allow` entry was removed, can hold a value the current rules hide. Probes recorded `cargo test`, lint and search runs with a key allowed, removed the entry and read them back. `log`, `search`, `history`, `context --run`, `resume` and rerun comparisons all redacted it again; lint and search comparisons quote only rule codes and per-file counts. No change was needed there.
- **The leak it found.** `justless test` took failing test names and failure messages from the raw logs. A pytest case parametrized with a GitHub token printed the token once in the `--affected` subset verdict, 4 times under `--compare` (names, and the messages here and at the base), and again from `test --why`; 3 `selection.json` and 1 `compare.json` records stored it. The run's own preview showed the marker. Now every name and message `test` prints or records passes through the project's redaction before any cut, `--why` redacts older records, and `--compare` still reruns the test at the base by its real name.
- **Error counts.** Replaying the Round 10 `cargo test` recordings, the notes read `1001 error(s)` for rustc's 1,000, 31 for 30 and 42 for 41, counting rustc's closing `aborting due to` line. The closing lines are now kept but not counted, and the counts match rustc's. One recording reads 39 for rustc's 40, as one error header sits on libtest's `test … ...` progress line and was never grouped; the old 40 counted the closing line in its place.
- **Window parity.** The chunked-versus-whole sweep now includes a `--password VALUE,token=KEY` value, whose two keyword matches merge since Round 14. It matched at every offset.
- **The review** confirmed fresh records and every other output path are clean, grouping and the base rerun unchanged, and every replayed count one fewer with the same ranges. It found three gaps, each fixed: `--why` on a record from the old build still showed `ghp_` and 16 characters where the old build had cut a long name at 160 bytes, so such a line now shows the whole name hidden; `--compare` normalized a message before hiding it, and normalizing rewrites a run of `0x` and hex digits inside a key, so the message is now hidden first; and the first version also hid the agent's own command line in the printed `Full suite:` hint, so it no longer ran as printed, while the `Run:` line echoed it whole. Text from the logs is hidden, and the command line is echoed as given.
- **Checks.** A CLI test covers the verdict, `--why` on a fresh, a pre-fix and a pre-fix cut record, both sidecars, `--compare`'s names and messages with a key holding `0xdeadbe`, and the raw name reaching the base rerun. `scripts/affected_benchmark.py` reports 0 missed failures.
- **Diagnostics since Round 16,** main session / subagents: 123 / 0 Bash calls, 44 / 0 through Justless; 37 / 0 cut with `| head`, 16 at the limit; 25 symbol-shaped greps; 2 ranged shell reads of files over 600 lines; 40 `expand` calls. The probe work still reached for `grep … | head` where `justless query` or `read --outline --match` would serve.
- **The gate** reads +0.0 KB: no replayed result runs `test` or holds a closing-line count.

Round 16 took the `test` fallback queued in Round 14:
- **The gap.** With a `.justlessignore` over 64 KiB, `justless test`, `test --affected` and `--dry-run` stopped with exit 2 and ran nothing. The index is needed to choose a subset and to find runners, not to run a command that was given. Now that command is classified against an empty index, which only labels its runner, and runs as the full suite with an `index` reason. Without a command, `test` keeps the index error and says to give one.
- **The review** confirmed the command runs once, in the user's directory, with the runner's exit status, and that every `Index::open` error concerns the index or its state folder. It found the `--affected` header counting 0 changed files against a base of "full suite", a mistyped `--base` accepted, a multi-line index error breaking the runner line, plain `test` hiding a second reason, advice that dropped `--root` and `--affected`, and `no-git` missing from the `--no-fallback` list. Each is fixed.
- **Checks.** A CLI test covers the full suite and its reason, the header, `--no-fallback`, a mistyped `--base`, a command that selects tests staying as given, the runner's exit status from plain `test` and `--affected`, and the error without a command; it fails at its first step on the old build. `scripts/affected_benchmark.py` reports 0 missed failures.
- **Diagnostics since Round 15,** main session / subagents: 18 / 14 Bash calls, 8 / 1 through Justless; 3 / 4 cut with `| head`; 1 / 5 ranged shell reads and 0 / 9 ranged Reads of files over 600 lines, the subagents' from this round's review.
- **The gate** reads +0.0 KB: no replayed result runs `test`.

Round 15 closed budgets tied to context-window fill ([decisions](decisions.md#closed)), the top gap from the Round 10 refresh:
- **Scope.** This project's Claude Code transcripts, main sessions and subagents, read with the request loader of `scripts/context_spend.py` and printed as totals. Each Bash or Read result was bucketed by the prompt size of the request it arrived with, and counted by the requests that read it again before the next summary.
- **What it found.** Summaries came at about 365K prompt tokens. Past 200K tokens a result is read again by a median of 42 later requests in main sessions and 31 in subagents, against about 100 and 52 at 100–200K, and one extra call there costs as much as 17–21 KB kept out, against 1–7 KB earlier. Agents fetched back 5 of 28 clipped previews past 200K, against 32 of 128 earlier.
- **The recount.** A second agent wrote its own reader from the definitions alone. It found the same 22 and 17 summaries at the same prompt sizes, identical subagent figures, and the same prices of an extra call (3.4, 3.7 and 16.6 KB in main sessions). The only difference was what counts as shortened: counting every Justless footer that shows part of a run, 9 of 118 late results were fetched back against 48 of 263 earlier, the same direction.
- **Why it closed.** Cutting harder late keeps out the bytes worth least, at the highest fetch-back price; a byte kept out anywhere before a summary delays it alike.
- **Diagnostics since Round 14,** main session / subagents: 11 / 3 Bash calls, 1 / 0 through Justless; 2 / 1 cut with `| head`; 1 / 0 ranged shell reads of files over 600 lines. The probe ran as saved scripts, which keeps `| head` out of the round.

Round 14 took the redactor item queued by the Round 4 review:
- **The gap.** `API_TOKEN=sk-live-` and 32 random letters stayed visible whatever their case. Mixed-case letters alone were already hidden; behind the prefix they were taken for a name such as `ML_KEM_512_SHARED_SECRET_LENGTH`, whose `-`- or `_`-joined parts are letters. A key after short lowercase words joined by `-` or `_` is now a secret, and the rules version is 5.
- **What it would also catch.** Measured by emulating the rule in Python under a memory cap. 1.79 GB of public source on one machine (206,797 files from Rust crates, the Python library, C headers and npm packages) held no value it changes. This project's 142 MB of tool results and run archive held 3, all GitHub and npm token fixtures their own rules already hide. A first version that exempted any random-looking part also caught Apple names such as `kCFStringTokenizerAttributeLatinTranscription`, so code chains joined by `.`, `::` or `->` stay names.
- **The review** found that a key inside a flag's value, as in `--password VALUE,token=KEY`, now left the start of the value visible, since the earlier rule's shorter match won. Overlapping values found after keywords now merge into one. A first version merged every overlap, which hid the `:55:9` after a GitHub token in a stack trace URL and relabelled it, so a specific rule's match still keeps its exact bounds. The merge was counted too: no `--password`-style flag value holding a keyword assignment appears in this project's 142 MB of results and run archive or its 2.4 MB of typed commands. It also found `sk-beta-z…` read as the character class `a-z`, a docs claim of 20 letters where only about half of random 20-letter keys clear the entropy bar, and four guards no test pinned. Each is fixed, and the test fails with each fix undone.
- **Not fixed.** Letters of one case score like words run together, and the public source held 6 such values, all words, and no random one ([decisions](decisions.md#closed)).
- **Checks.** The new test fails without the fix. `scripts/affected_benchmark.py` reports 0 missed failures.
- **Diagnostics since Round 13,** main session / subagents: 73 / 3 Bash calls, 31 / 3 through Justless; 18 / 1 cut with `| head`, 8 of them at their limit, up from 2; 3 / 0 ranged shell reads of files over 600 lines; 18 symbol-shaped greps in the main session. Most cuts were `grep -n … | head` searches of the code being changed, where `justless read --outline --match` would have served.
- **The gate** reads +0.0 KB: no replayed result holds a value the rule changes.

Round 13 finished the runner configuration reads queued by the Round 11 review:
- **The gap.** A `pytest.ini` that was a named pipe no longer hung after Round 11, but `pytest_options` read it as absent, so a two-file probe got a subset. Now the first configuration pytest would read that exists but cannot be read gives the full suite with that file named. The other reads the TODO named take their files from the index or already run the command as given when they cannot read them.
- **Wording.** Round 11 reported an unreadable `.mvn/maven.config` as "the command already selects tests". Both cases now carry their own `test-config` reason.
- **The review** found that the first version checked the unreadable file before everything else, so `pytest -k add` was labeled a full suite instead of the command as given, a clean tree ran everything, and `--no-fallback` was ignored. It is now one more `test-config` reason beside the Dart and Deno ones, and a test pins all four cases. Readable configurations gave identical plans in old and new builds across four layouts.
- **Checks.** The regression test covers Deno, Dart, Maven, Gradle and pytest, and its pytest case fails with the old reading. `scripts/affected_benchmark.py` reports 0 missed failures.
- **Diagnostics since Round 12,** main session / subagents: 19 / 14 Bash calls, 10 / 0 through Justless (2 of 31 in the main session the round before); 2 / 5 cut with `| head`; 1 / 5 ranged shell reads of files over 600 lines.
- **The gate** reads +0.0 KB: no replayed result touched these paths.

Round 9 closed transcript search after compaction ([decisions](decisions.md#closed)):
- **Scope.** The frozen corpus holds one compacted session, this loop's own. So the probe read every Claude Code transcript on the machine, across all of its projects, and printed totals only: 388 transcripts once this loop's two sessions and the job logs that share the `.jsonl` extension were left out.
- **What failed.** The first probe asked for results byte-identical to earlier ones and found none, even in control windows, because run IDs and edited files change every result. It counted by question instead: the same file not edited since, the same command, the same search.
- **Agents in their own transcript.** The second probe counted agents opening their own transcript and was too broad: the scratchpad path holds the session ID, so every scratch file matched. Keying on the path each compaction summary names fixed it.
- **The recount.** A second agent recounted every figure from the definitions alone. A first attempt stalled when auto mode's safety check could not judge its long inline commands. The recount corrected the transcript count (389 to 388: job logs named `journal.jsonl` had been folded into one file), a KB figure (169,015 bytes is 165.1 KB, not 169 KB), and the lookups typed after compaction, which are 3, 2 and 2 across three windows.
- **The decision rests on two numbers:**
  - About 34 KB kept out at the assumed price, all time.
  - 16 of 2,344 calls (0.7%) repeated an earlier fetch after a compaction, against 19 of 3,100 (0.6%) in control windows, which is no difference. A repeat is judged against the most recent earlier call asking the same question; counting any earlier one gives 33 of 2,344 (1.4%, 234.3 KB) against 26 of 3,100 (0.8%), about 10 more repeats than the control rate across 49 compactions.

Round 8 fixed the diff and glob bugs left in TODO item 2:
- **The fixes.**
  - `find --glob './src/*'` matched nothing and `'!./src/*'` excluded nothing; a leading `./` now anchors at the root.
  - `git diff -C` (copy detection) lost lockfile descriptions as if it were `git -C DIR`.
  - A lockfile too large to keep, with no description, sent the whole diff to the coarser hunk index; now only that file gets it.
  - Names Git quotes, or that hold ` b/`, were mislabelled. The diff summary, the lockfile reader and `review` now share one parser in `justless_core::git_paths`.
- **The review** confirmed two regressions in the first version, both fixed and tested.
  - Unquoting let a file name holding a newline or an escape sequence forge a summary line or color the terminal. Such a name now stays as Git quoted it.
  - The first fallback showed only the lockfile's header line, hiding a rename and the hunk ranges.

  It also fixed two older bugs: a rename inside a `plan b/` folder kept the wrong label, and `--glob DIR`, which keeps no file, printed no note. The rest is parked in TODO item 2.
- **Diagnostics** since Round 7 shipped, main session / subagents: 75 / 65 Bash calls, 19 / 23 touched by Justless. The main session cut 33 outputs with `| head` and read files over 600 lines with `sed -n` 21 times, where `read --outline` and `expand` serve; the loop's own habits are the next thing to fix.
- **The gate** reads +0.0 KB. Both builds read 74.4 KB here, up from 74.1 KB in Round 7, because each replay clones the current commit. `scripts/context_benchmark.py` is unchanged.

Round 7 fixed three test reports that miscounted failures:
- **The fixes.** pytest `--tb=line` counted each failure twice: 2 failures read as 4 at HEAD. nextest tests killed by a signal, aborted on Windows or failed by a leak were not failures, while a flaky test's failed attempt would have been one. Vitest gave only the last of several tests sharing one error block its error, and counted a failed suite as a test.
- **The review** confirmed four more problems in the first version, all fixed and tested. Pairing pytest crash lines by order alone could give a test another test's crash line under `-ra`. With merged streams the generic summary still listed a flaky nextest test as failing. Any `WORD [x] y` log line such as `SIGHUP [server] reloading` parsed as a nextest result, so a status now needs a duration in its brackets. Retried attempts print short statuses such as `TRY 2 SEGV`.
- **Inputs.** pytest and nextest are not installed here, and nothing was downloaded. The nextest statuses come from its documentation and its reporter's status names. The pytest and Vitest fixtures follow the formats of the repository's existing ones.
- **Diagnostics** since 2026-12-07T05:00, main session / subagents: 87 / 123 Bash calls, 28 / 10 touched by Justless. The one auto-mode bounce was a subagent reading `scripts/dogfood.py`, which contains the marker text, so the count now requires an error result.
- **The gate** reads +0.0 KB, and `scripts/affected_benchmark.py` misses no failure.

**Diagnostics.** Baseline over the whole corpus, main session / subagents:

| Signal | Main | Subagents |
| --- | ---: | ---: |
| Bash calls | 1,365 | 3,518 |
| … touched by Justless | 237 | 282 |
| Read calls | 91 | 775 |
| … outlined by the hook | 1 | 11 |
| … that returned over 600 lines | 1 | 6 |
| … of a range of a file over 600 lines | 76 | 655 |
| Shell reads (`sed -n`, `cat`, `head`, `tail`) of a range of a file over 600 lines | 57 | 31 |
| … shortened by the hook | 3 | 0 |
| Symbol-shaped greps over source | 212 | 518 |
| `justless query` typed | 7 | 2 |
| Output cut with `\| head` (cuts that hit their limit) | 350 (118) | 962 (289) |
| Recoveries of a preview (`log`, `search`, `context --run`, `recall`) | 11 | 10 |
| Identical reruns with no edit between | 3 | 34 |
| Calls auto mode refused after a hook rewrote a call of the same response | 4 | 5 |
| Error messages from Justless in commands agents typed | 17 | 4 |
| Failed edits | 0 | 8 |

**What this shows.**
- **Few results are shortened.** On these sessions the post-run hooks shorten 19 of 5,237 results. They keep out 109.2 KB, of which an expected 34.8 KB comes back through fetch-backs. A build whose hooks shorten nothing would lose those 74.3 KB.
- **Large files are read in ranges.** 731 Reads took a range of a file over 600 lines, and 7 returned more than 600 lines. Whether an outline plus `expand` would cost less than paging is not measured yet.
- **The larger gaps are elsewhere:**
  - 730 symbol-shaped greps, against 9 `query` calls;
  - 1,312 `| head` cuts, 407 of them at their limit, whose output is never archived;
  - 9 calls auto mode refused because a hook rewrote 3 of them;
  - 11 symbol lookups that found no symbol (6) or several (5), of 21 error messages from Justless in commands agents typed.

  `TODO.md` ranks them. Round 1 removed the refusals.

```sh
python3 scripts/dogfood.py --corpus CORPUS net --archive CORPUS-runs --old PREVIOUS_BUILD --new ./target/release/justless
python3 scripts/dogfood.py live --since 2026-12-06
```
