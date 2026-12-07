# TODO

Open work only. Finished work is in [CHANGELOG.md](CHANGELOG.md) and the Git history; ideas that were measured and closed, and what not to build, are in [docs/decisions.md](docs/decisions.md).

## Dogfood queue

Justless is developed through itself. Each round:
1. takes the top item, after re-ranking: correctness and security first, then the measured cost the item touches;
2. reproduces it at HEAD;
3. ships only when `scripts/dogfood.py net` shows no loss against the previous build.

A pass means no loss, not a gain. Where the new build shows less than the old one, the fetch-back price is extrapolated from live previews. A gain from new or deeper cuts counts only once a later corpus shows how often agents fetch those results back. Changes to pre-command routing get a before/after hook probe of their own, since the replay cannot see routing.

Every third round takes the top competitor gap. Rounds are logged in [docs/benchmarks.md](docs/benchmarks.md#dogfood-rounds).

1. **Wrong summaries from the review** (re-verified 2026-12-07; the test-runner ones were fixed in Round 7, the diff and glob ones in Round 8).
   - Left by the Round 8 review, minor:
     - `find --glob ./` alone becomes `/`, where `query --exclude ./` is an error.
     - `.\` on Windows is not anchored.
     - Headers written with `--no-prefix` or `diff.mnemonicPrefix` (`i/`, `w/`) are still split at the last ` b/`.
     - The lockfile reader (`lockdiff::diff_section_path`) does not take the `rename to` correction, so a lockfile renamed inside a folder named like `plan b/` gets no description. This fails safe.
2. **Rust links that syntax can still resolve** (measured against rust-analyzer in Round 18; [decisions](docs/decisions.md#closed), SCIP import). Check cache invalidation when the extracted facts change.
   - Calls that still link to nothing (Round 20 review): a method of a trait bound, `fn f<T: Launch>(w: &T) { w.fire() }`, as the trait's declaration and its impl make two candidates; and a receiver declared through a type alias, `type Handle = Arc<Widget>`, as the alias is indexed and so not matched by name.
   - A method call on a local bound by `let x = Owner::f(..)`: 1,651 of the 3,163 missed method-call sites. Link it as certain where `f`'s indexed signature returns `Self` or `Owner`, and as inferred otherwise; `Type { .. }` bindings already link.
   - Calls through a re-export that still link to nothing (Round 23 review, after the re-export fix): an associated function of a re-exported type, `history::Thing::build()`, as only the last segment is looked up in the re-exporting module; a module re-export, `history::text::human_bytes()` after `pub use base::text;`; and `#[cfg]` twins, `#[cfg(unix)] pub use base::unix::spawn;` beside the `windows` one, which read as ambiguous where twin definitions give two possible links.
   - Precision: 72% of the 1,161 unconfirmed possible links go to `Index::path`, `Group::code` and `Project::success`, named like standard-library methods, which can widen `test --affected` subsets. (Same-named locals, the other source of wrong links, were scoped in Round 19.)
3. **Hook overhead.**
   - **Problem.** 95% of pre-command hook calls change nothing. In the transcripts the hook took 233 s in total, with lock waits up to 6.1 s. Wrapping `cargo fmt`, `git add`, `cp` or `sed -i` saves nothing.
   - **Fix.** Answer a no-op without the activity lock, and leave alone commands that change files or print nothing.
4. **Ranged Reads of large files.**
   - **Problem.** Reads of files over 600 lines returned 5.3 MB in the corpus, 37% of all tool-result bytes. The Read hook passed 731 of those 749 Reads through whole as ranges, 655 of them by subagents (4.5 MB).
   - **Measure first.** Price paging against an outline plus `expand` on the corpus. Subagents that had the Justless block in context barely used it ([decisions](docs/decisions.md#closed)), so whatever is built should work without the agent choosing it.
5. **Narrow the "To trace a symbol" tip.** It fired 23 times in the local transcripts and was never followed by `query`, `map`, `pack` or `context` within 10 calls. 20 of the 23 greps were not symbol searches in source. Add it only to symbol-shaped greps of source, without per-agent state and with a test, and treat `agy_maybe_queue_grep_hint` alike. What it could reach (Round 24, frozen corpus): 106 symbol-shaped searches were followed by reads of the file that defines the symbol, 761 KB in 264 calls, where `expand FILE SYMBOL` would have returned the definitions, 220 KB in 106 calls; 95 of those searches already named the file.
6. **Budgets that learn from targeted recoveries.**
   - **Problem.** Agents recover clipped previews with `log --from/--to` or `search` on the next call, but budgets grow only on full reopenings.
   - **Fix.** Count targeted replays too. Keep whole hunks for `git show`, and give per-file counts for grep.
7. **Honest `stats`.**
   - Add `--session` and `--since`.
   - Label temporary `--root` runs, and show referenced file sizes as sizes.
   - Add the spend split from the usage the provider reports (competitor gap: spend audit).
8. **Tests for custom filters** (competitor gap, tokf and squeez): `justless filters test`, with fixture expectations and a run-twice determinism check.
9. **Opt-in terse-prose instruction block** (competitor gap, Caveman and the Headroom output shaper). It stays off by default.
10. **Competitor gaps from the 2026-12-07 refresh** (see `docs/comparison.md`), ranked by the context they could save. Measure each on the corpus first.
    - **gRPC, GraphQL and pub-sub call links** (codebase-memory-mcp): Justless links HTTP routes and SQL, and only outlines Proto and GraphQL schemas.
    - From the Round 20 refresh (each source checked on 2026-12-07):
      - **Output replacement after the run for Gemini CLI and Copilot CLI.** Both hooks can now replace a tool's result (Gemini's AfterTool `tailToolCallRequest`, Copilot's postToolUse `modifiedResult`), where Justless only rewrites their commands. As with Claude Code's `updatedToolOutput`, this would reach reads, searches and piped commands. Needs recorded payloads, since the clients cannot run here.
      - Claude Code's experimental Code Mode runs tools from a `REPL` tool, which hooks that match only Bash and Read do not see. None of about 10,200 tool calls in this project's transcripts used it (Round 24), so it cannot be measured here; revisit when transcripts show it.
      - Not taken: narsil-mcp's neural search and GitNexus's wiki and chat, which need embeddings or an LLM.
    - Not taken: Caveman's shorter replies, which change how the agent writes and sit outside Justless's scope (item 9 is the opt-in version).
11. **Later.**
    - `query --deps`, for symbols in installed dependencies.
    - `init --remove --global` finds a client's hook file from the client's variables at removal time, so a file written while `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GEMINI_CLI_HOME` or the old `GEMINI_CONFIG_DIR` named another folder stays. Record which client wrote each file so removal can clean it from the record (Round 22 review).
    - SCIP import for the languages other than Rust, unmeasured: no indexer for them is installed here (Round 18).
    - Capture of background commands.
    - Run IDs given without the `run-` prefix.
    - `map --cycles` combined with `--html`.
    - Error messages from Justless in commands agents typed: 21 in the corpus, 11 of them symbol lookups that found no symbol (6) or several (5). Check that each names the command to try next. Accept `--view def` as `definition`.
      - `expand FILE L585-612` on a 606-line file fails with "line range outside file", where `sed -n` prints to the end of the file. Clamp the range, or name the last line.
      - `expand --help` lists no selector forms, and `expand FILE:771-835` fails with only "unknown symbol or selector".
    - A command line that carries a credential, such as `test -- pytest --api-key=VALUE`, is withheld from `record.json` (`privacy::withhold_command`) but kept in `selection.json` (`runner.base`, step `argv`) and echoed by `test`'s `Run:` line. It is the agent's own input, so this only matters for the archive; pick one policy for `test`'s records (Round 17 review).
    - `justless rewrite "justless context …"` never shows the `--session` the hook adds, in any mode, since its input carries no `session_id`.
    - The outline note counts a session's range reads together with its subagents', so a subagent can earn its parent the note, or get one for reads it never made. Keying the count by agent needs an eviction that keeps the parent: `HINT_SESSIONS` keeps the 6 newest sessions, and six subagents with one range read each push the parent out, so it hears the note again.
    - Typed `justless` reads in `auto` mode. The command hook no longer adds `--session` there, so a view read again prints whole. The post-run hook could replace it with the unchanged-since note, keyed on the `session_id` and `agent_id` of the PostToolUse payload.
    - More clients.

## Needs owner

- **MCP server findings.** These are reported only, because `crates/justless_hooks/src/mcp.rs` is changed by the owner alone:
  - commands it starts have no timeout and no output limit;
  - one read-only call writes stats files;
  - run IDs from other registered projects are accepted;
  - an `initialize` message is accepted inside a batch.
- **Proxy idle clock.**
  - The proxy measures idle time from the start of the previous request. A replay of the measured session suggests measuring from the end of the previous response instead, which saves 0.2 to 2 points more.
  - Confirm it with a real `justless wrap claude` session before changing `plan.rs`.
- **Terse-prose block in this repository.** Turning it on here changes how agents write to the owner, so it waits for the owner's decision.

## Next

### Spend the hooks do not reach
- **Why.** On 2026-11-21 `scripts/context_spend.py` priced every request in the owner's Claude Code transcripts of two projects. Bash and Read results are 18% to 25% of the spend at list prices, and the hooks have kept out about 1% of the spend in this repository; clipping every other result to 4 KB would keep out 7.6% to 10.5% before any fetch. The advisor (28% here), the model's own writing (39% to 54%) and subagents (88% here) are larger. Results are in docs/benchmarks.md.
- **Next.** Rerun the script in prediction_market_workspace once the hooks have run there for a week; its first shortened result is from 2026-11-19, and by 2026-11-21 there were 30. Decide whether `discover` should print this split, so a user sees what a client setting costs next to what the hooks keep out.

### A benchmark that reaches large output
- **Why.** Both agent campaigns found no demonstrated saving: the main one on small tasks (Sonnet, 248 runs, −1.5% [−15.4%, +7.6%]), and on 2026-11-20 the large-output family (Sonnet, 96 runs, $5.99, −11.5% [−46.0%, +15.1%], success 100% vs 95.8%). In the second the model filtered its own commands and a plain run saw a median of 9.1 KB of tool output where the scripted path saw 59 to 192 KB, so the hooks changed 34 of 343 results. Results are in docs/benchmarks.md.
- **Next.** Decide what would put large output in front of the hooks in a controlled run: long sessions that accumulate context, a model or effort level that reads more, or replaying the owner's own sessions, where Claude Code returns about 37 MB of shell output a week. A rerun of the same family on the current thresholds would likely show the same, since so little output reached Justless.

### Read shapes the hook does not verify
- **Why.** Reads and `grep` of files outside the workspace, the variables a line sets, globs and awk line ranges are verified since 2026-11-20, and output of scripts, loops and unknown tools is clipped over the preview budget. Since reads of at most 600 lines keep their text in Claude Code, these matter only above that size or for results Claude Code saved to a file. Counting results that merely qualify for a hook overstated their value: on this project's transcripts since 2026-11-17 the post-run hook would compact 1,134 results (8.5 MB) with the threshold, against 1,973 (17.4 MB) without it.
- **Next, by size.** Reads piped into `grep` or `sed`, other `awk` programs, and `ls`, `wc` and `pwd` in a folder outside the workspace, each under 0.5 MB in those transcripts before the threshold. Loops are not worth unrolling: 1 of 82 loop results would verify as a read list. Measure above 600 lines before building any of them.

### Read thresholds after more sessions
- **Why.** Reads and shell reads of at most 600 lines keep their text since 2026-11-20 (`read_outline_lines`), after `scripts/read_followups.py` showed that smaller outlines were read again two to four times in five for no saving in bytes. The samples were 94 outlined Reads and 100 compacted shell reads from one project, mostly sessions that develop Justless. On 2026-11-21 `scripts/context_spend.py` priced the same sessions: later reads of the file cost 249% of what the 59 outlines of at most 600 lines kept out, and 36% for the 19 larger ones.
- **Next.** Rerun the script once sessions with the new threshold accumulate, here and in prediction_market_workspace, and check the 601 to 1,200 line bucket, which had 16 Reads and 3 shell reads. `stats` counts a `justless log` replay as a reopening, but not a later Read or a narrower `sed` of the same file, so its net figure overstates what a compacted read saved; consider counting those.
