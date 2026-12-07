# Decisions

Ideas and limits that were considered and closed, with the reason. Each reason comes from a measurement of the owner's local Claude Code transcripts on 2026-11-19 (462 transcripts, 35,333 tool results, 103.4 MB: Bash 72.0 MB, Read 27.9 MB; MB = 10⁶ bytes; labels and byte counts only) or from the code. Reopen an item when new data contradicts its reason.

## Do not build

LLM summarization or retrieval, telemetry, client-side rewriting of earlier requests (it invalidates thinking on current Claude models; the opt-in proxy uses server-side context editing instead), networked graph databases, bundled embedding models, and fetching filters from the network. Each breaks the local, deterministic, zero-network promise in the README.

## Already covered by shipped features

| Idea | Covered by |
| --- | --- |
| pytest, go test, jest, vitest and nextest summaries | `summary.rs` test parser and the JavaScript test profile in `filters.rs` |
| Lint and typecheck formatters | `lint.rs` groups by rule for rustc, Clippy, ruff, mypy, pyright, eslint, tsc, golangci-lint, go vet, staticcheck, flake8, pylint, shellcheck, rubocop, swiftlint, hadolint |
| Wrapper coverage | `src/wrappers.rs`; the pre-command hook never unwraps a wrapper on purpose |
| Tree and listing compaction | the listing profile groups find, `ls -R`, tree, fd, `rg --files` and `git ls-files` by directory |
| `discover --plan` | `discover --plan` |
| Search cap per file | the search report's per-file counts, first matches, `+N more in file` and `[stdout:A-B]` tags |
| Build progress and timing lines | the lint report summarizes non-finding output by line range |
| Compiler warning dedupe | `lint.rs` groups rustc and Clippy findings by rule |
| File-level-only diffs | `context --changes` names mode, binary, symlink and submodule changes |
| OpenCode native read-only tool | the OpenCode `justless` tool |
| Paged recall | `recall --from/--to/--grep` |
| Per-family cut thresholds | `adaptive.rs` per-family budgets (2–16 KB), shown in `stats` |
| Transcript replay harness | `scripts/replay.py` |
| OpenCode after-tool compaction | OpenCode `tool.execute.after` for successful results |

## Closed

| Idea | Reason |
| --- | --- |
| An audit of what every request carries (token-optimizer, tokless) | Probed on 2026-12-07 over the 435 Claude Code transcripts on one machine, across all of its projects (14 main sessions and 418 subagents with requests). The attachments a transcript records before its first request show what the session starts with. The largest is the skill listing, 18–19 KB (about 6,700–6,900 tokens at Justless's prose ratio), in all 14 main sessions and 411 of the 418 subagents. Weighted by each session's requests, it is 1.9–3.9% of the prompt tokens the API reported, a share of prompt tokens and not of spend. Project instruction files are 0.1–1.9%, and Justless's own block, 0.4 KB, is 0.03–0.08% where it is installed. On this machine 34 of 36 listed skills were never invoked in those transcripts, 97% of the listing's bytes. Claude Code already measures and controls this. `/skill-doctor` shows each skill's listing cost and use. `skillOverrides` (`name-only` or `off`) and `disableBundledSkills` trim bundled and user skills, and disabling a plugin removes its skills. The listing also has a budget, 1% of the context window by default, that drops the descriptions of the least-invoked skills first. An audit in Justless would repeat the client's own, so Justless keeps its own share small instead. |
| Budgets tied to context-window fill (squeez) | Probed in Round 15 (2026-12-07) on this project's Claude Code transcripts, totals only. Claude Code summarized the conversation when the prompt reached about 365K tokens, 22 times in main sessions and 17 in subagents. A Bash or Read result that arrives with the prompt at 200–400K tokens is read again by a median of 42 later requests before the next summary in main sessions and 31 in subagents, against about 100 and 52 at 100–200K. A byte kept out anywhere before a summary delays it alike, so a late byte is worth less, while a call that fetches output back resends a larger prompt: past 200K tokens one extra call costs as much as 17 KB (main) to 21 KB (subagents) kept out, against 1–7 KB earlier in the window (prompt ÷ later reads, at 2.58 bytes a token, counting cache reads only). Cutting harder as the window fills would buy each byte at the highest price. Cutting less there has little to gain either: agents fetched back fewer shortened results past 200K tokens than earlier, 5 of 28 clipped previews against 32 of 128 (9 of 118 against 48 of 263 counting every Justless footer that shows part of a run), so a late cut that keeps out more than about 4 KB still pays. An independent recount from the definitions agreed on the summaries, the medians and the prices. |
| SCIP import (jCodeMunch) | Probed in Round 18 (2026-12-07) on this repository's Rust against rust-analyzer's LSIF export, made locally in 70 s. Of the 33,341 reference sites of the 6,166 workspace functions and methods that rust-analyzer finds referenced, Justless's links found 82.9% as certain and 5.7% as possible and missed 11.3%: 2.4% of function sites but 41% of method sites, 54% where the method's name is shared within the repository against 3.6% where it is unique. 97.9% of its certain links and 62% of its possible ones are real; 72% of the unconfirmed possible links go to three methods named like standard-library ones (`path`, `code`, `success`). Agents here typed `query` 21 times against 1,097 symbol-shaped greps, and in a probe the tests that called a method directly, which Justless missed, were still selected by `test --affected` through possible name links; a method with no linked test runs the full suite. SCIP import would close the method gap only where users run an indexer for each language and rebuild it after edits, while 52% of the missed method calls are on a local bound by `let x = Owner::f(..)` and 345 of the 613 missed function sites come through a re-export or a renamed import, which syntax can resolve. Those fixes are queued instead (TODO). The Tree-sitter languages are unmeasured: no indexer for them is installed here. An independent recount over the whole population gave these figures; a first sample of 400 read 6.4% missed, as it left out names whose list of definitions was cut short. |
| Redacting letters of one case after a secret keyword | Probed in Round 14 (2026-12-07) for a review finding, `API_TOKEN=sk-live-` and 32 letters with no digit. In 142 MB of this project's tool results and run archive, no value after a keyword held a run of 20 or more letters of one case. In 1.79 GB of public source on one machine (206,797 files from Rust crates, the Python library, C headers and npm packages), 6 did, all dictionary words run together, with entropy between 3.5 and 4.0 bits a letter; none looked random. Random letters of one case score the same: a run of 20 has a median of 3.7 bits, and a run of 32 reaches 4.0 only 63% of the time. A rule would hide words as readily as keys, for keys this corpus never held, so letters of one case stay visible. The mixed-case form behind a short prefix such as `sk-live-` was fixed instead, and changed no value in either corpus outside the GitHub and npm token fixtures their own rules already hide. |
| A size cap on the files `test --affected` and `review` read | Round 11 (2026-12-07) made these reads refuse named pipes and devices, which hung or grew without bound, and left regular files read whole. A cap at `max_file_bytes` would change which tests run: a refused configuration or source file reads as absent at most call sites, so a larger file could narrow the selection. A regular file is bounded by the disk, and `review` counts an untracked file's lines in a stream, so the case that grew memory fastest (8 bytes per line of a large untracked log) is bounded already. |
| Compacting failed or stderr-bearing results | Claude Code's `PostToolUseFailure` accepts only `additionalContext`, so a failed result cannot be replaced; failed Bash results are about 1% of Bash bytes. |
| Rerun delta | 60 repeats, 0.11 MB of 14.6 MB; routed runs already print `Output unchanged since`. |
| Session excerpt dedupe in pack, lookup and context | Superseded by changed-since-last-read; all their output is 0.56 MB. |
| Parameterized failure dedupe | 5 results with 10 or more failing tests, 0.01 MB. |
| Exception folding | Python tracebacks 0.33 MB, other stacks a handful; the generic floor covers the rest. |
| Severity sampling for CI logs | 34 results, 0.08 MB; the logs profile keeps errors with context and folds repeats. |
| `git blame` | 4 results, 0.01 MB. |
| Tabular text from database and cloud CLIs | 8 results, under 0.01 MB. |
| `git log --stat` and `range-diff` views | 35 results with `git log -p`, 0.05 MB; `--stat` is already a summary. `git show` and `git log -p` patches now get the commit summary. |
| Log prefix and timestamp normalization | 34 results, 0.08 MB. |
| Non-CR progress folding | 14 results, 0.03 MB. |
| HTML to text for curl, wget and gh | None of 471 results contained an HTML page. |
| Non-git diffs | 192 results, 0.39 MB, mostly small. |
| Dependency-tree folding | 184 results, 0.24 MB; 0.06 MB over 4 KB. |
| Duplicate blocks inside one result | 0.03 MB. |
| Per-result footer overhead | About 78 B, under 1% of routed output, and the footer carries the only retrieval hint. |
| MCP tool-description overhead | `tools/list` is 7,979 B, but MCP is opt-in. |
| Scoped maps | 73 calls, 0.05 MB, already budgeted. |
| Adaptive budgets for pack, context and lookup | 432 calls, 0.56 MB. |
| Post-run compaction for piped JSON | 0.04 MB; unpiped JSON arrays are handled by the JSON table view. |
| YAML and TOML views | 8 results, 0.01 MB. |
| XML, SOAP and HAR views | 14 results, 0.01 MB. |
| Generated, minified and vendored files | 0.08 MB minified; dependency directories are already out of the index. |
| Moved-block detection in diffs | 0.5% of large-diff bytes. |
| Task-aware diff clipping | A hook sees the command, not the task, so it would guess and could hide the hunk the agent needs; `pack` already selects by task. |
| Test collection output | 5 results. |
| Package-manager resolution logs | 14 results, 0.03 MB. |
| Docker build step folding | 0 results. |
| `kubectl describe` | 4 results. |
| OpenCode retirement tuning | 7 recalls of 345 archived results; nothing to tune from. |
| Proxy clear-threshold tuning | No proxy ledgers locally; measure in the benchmark's context-editing arm instead. |
| Antigravity read-outline parity | No local sessions; the shell `cat` rewrite already outlines large workspace files. |
| Binary-output detection | 8 results; previews already reject NUL and replacement characters. |
| Pointer summaries | Cost bytes on every later request; recalls are 2% of archived results. |
| Range navigation in footers | Replays were 35.7 KB of 847 KB routed; grouped previews already carry `[S:A-B]` tags. |
| Formatter-level adaptive widening | `adaptive.rs` already widens on reopenings, and there were 3 reopenings in 73 runs. |
| OpenCode pre-command routing | Rewriting would make OpenCode's permission patterns see `justless run …`, the problem fixed for Claude Code; the after-tool path already compacts successful results. |
| Command parity (terraform, gh views, compose logs, Maven/Gradle, dotnet, swift, rspec, phpunit) | 102 results, 0.17 MB of 72 MB (0.24%); the generic floor covers the rest. |
| Post-run compaction for Copilot CLI and Gemini CLI | No local sessions, and whether their after-tool hooks can replace output is unverified. |
| Compaction for MCP and WebFetch results | 0 MCP results; WebFetch results are already model-written answers, so only lossy trimming would remain. |
| Richer and user-global filters | `[[filters]] omit` exists and no in-house tool appears in the measured families. |
| Structural search and graph analytics | Neither saves tokens nor fixes correctness, and "possible" links make dead-code reports unreliable. |
| Read deduplication | Unchanged re-reads are 0.12 MB, 0.35% of Read bytes, over the 14 days to 2026-11-19 (509 transcripts, 3,821 Reads, 33.0 MB; within each session or subagent, before compaction): 5 exact repeats (1.6 KB), the rest identical lines in overlapping windows. Changed-since-last-read covers rereads of changed symbols. |
| Quiet doctest steps and generic or trait-impl fallbacks in `test --affected` | Both fall back safely to broader testing and are documented. |
| Unlinked external paths and macro callers after a deletion | Labelled "possible", and the report already names mentions outside indexed definitions. |
| Claude Code's UI label for routed searches | Display only; the model sees the correct result and no hook output can change the label. |
| Perl grammar | 93 Perl-related Bash results in 472 transcripts, 0.11 MB, and no Perl source reads among the large results. |
| `.mm` files as Objective-C | 209 of 357 real Objective-C++ files (59%) parse with errors in the Objective-C grammar; on average 6.4% of a file's bytes sit in error nodes. |
| `nl -ba FILE \| sed -n` reads | 0 results in 472 transcripts. |
| Cargo.lock descriptions inside `git log -p` | Two git lookups per lockfile section per commit; `git log -p` is 0.05 MB in total. |
| Compacting lists that mix `git show` with other git commands after they run | 29 results, 0.11 MB; `git diff` lists already pass through the same way. |
| Prebuilt release binaries | The owner decided on 2026-11-19 that every install builds from source with Cargo; the installer, release workflow and Homebrew formula were simplified to match. |
| Halving the test code | Cut on 2026-11-19 without deleting any protected check: integration tests 34671 → 29470 lines, unit tests 8,368 → 8,063 (before the day's bug fixes added their own regression tests), the ten small suites built as one binary. The rest is unique regression, safety and fixture data, plus rustfmt's 60-column wrapping; `use_small_heuristics = "Max"` would remove several thousand more lines without dropping a check, a formatting choice left to the owner. |
| The floor for heredoc scripts, `ssh` output, loops and lists after running | Replayed on 2026-11-19 over the owner's Claude Code results above 4 KB that the post-run hook leaves alone: the floor saved 28 KB of 10.7 MB (justless, 7 days) and 12 KB of 17.7 MB (prediction_market_workspace, 30 days), and no such result over the 9.6 KB threshold saved 25%. Folding lines identical apart from their digits (timestamped logs) would save about 0.5 MB of those 30 days and is the next candidate if logs grow. On 2026-11-20 the owner chose a clipped preview for such output instead, as `justless run` gives any command, except lines that may print file content: 168 results over 4 KB (1.4 MB) in 30 days of justless transcripts qualify. |
| SubagentStart brief | In the 2026-12-06 corpus (Claude Code 2.1.334–2.1.336), all 22 general-purpose subagents had the Justless block in context before their first call, yet typed navigation commands in only 5 of their 4,653 calls. A brief would add the block for agents that load no CLAUDE.md, such as the built-in Explore and Plan agents (5 of the 27 subagents, with 1 such command in 289 calls), and nothing shows it would move them more than it moved the others. At up to 1 KB, it would cost up to 5 KB sent only to those agents, or 27 KB sent to all 27, against the 74.1 KB the hooks net on that corpus. The counts are upper bounds from Justless's own development, where typed commands also test it, and the brief's other half, the parent's recent run IDs, was not measured. Reopen on a corpus from another repository. |
| Pipe capture: archiving what a trailing `head`, `tail` or `grep` drops (tokf) | In the 2026-12-06 corpus, 1,828 commands ended in such a cut, 491 of them at their limit, and `grep` produced 831 of the 1,535 cut outputs that were not file reads. The same producer ran again within 10 calls after only 30 cuts, all in subagents, ignoring `cd`, `2>&1` and `timeout`. Those reruns repeated 6.7 KB of lines the cut had shown, 4.2 KB of it after the 14 cuts at their limit, and 14 of them returned the same output as the cut. The sessions since 2026-12-07 had 130 cuts, 46 at their limit, and no such rerun. A marker of about 75 B on each cut at its limit would add about 37 KB. Even counting any later run of the same program as a rerun, cuts at their limit repeated only 16.9 KB. |
| Transcript search after compaction | Probed on 2026-12-07 over every Claude Code transcript on one machine, across all of its projects: 388 transcripts (16 main sessions, the rest subagents), with this loop's own two sessions left out. 10 sessions compacted 49 times, and every summary named the transcript to read for details. 3 of the 10 opened it, in 30 calls returning 90.3 KB, all `grep | head` or Python scripts over the JSONL. A bounded search result, priced at 300 B a line up to 4 KiB a call, would have returned 56.7 KB, about 34 KB less at that price across all of them, and would save no call if each search replaced one `grep`. Agents re-fetch little after a compaction. In the 50 calls after each compaction, 16 of 2,344 (0.7%) asked the same question as their most recent earlier Read, command or search, against 19 of 3,100 (0.6%) in control windows: fixed 50-call windows that follow no compaction. Counting any earlier call, it is 33 (1.4%) against 26 (0.8%), about 10 calls above the control rate across 49 compactions. Those post-compaction repeats were 165.1 KB, 164.5 KB of them Reads of files, where the file is the source a transcript search would only copy. One session's context carried Justless's "activity from before compaction" text, which first appeared right after its 8th compaction. In the 50 calls after that compaction and each of the 2 after it, the session typed `history`, `search`, `log` or `context` 3, 2 and 2 times, against none after any of its 7 earlier compactions. That is one session of Justless's own development, where typed commands also test it and use grew over time, so it only suggests that text, not a new command, is where a pointer would go if the need grows. |
