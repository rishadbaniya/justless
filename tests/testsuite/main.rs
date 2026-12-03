//! Integration suites for single features, built as one test binary so they link
//! once and their tests run in parallel. `cargo test --test testsuite mcp::` runs one.

mod affected_fixes;
mod cargo_reports;
mod codex;
mod codex_lists;
mod common;
mod compaction;
mod compare;
mod delta;
mod diff_compact;
mod discover;
mod discover_all;
mod git_views;
mod global;
mod grep_lists;
mod hook_fixes;
mod js_reports;
mod known_commands;
mod lookup;
mod map_views;
mod mcp;
mod mixed_lists;
mod move_file;
mod nested_reads;
mod output_fixes;
mod outside_reads;
mod piped;
mod q19_audit;
mod read_batch;
mod read_fixes;
mod read_shapes;
mod redact;
mod rename_fixes;
mod report_fixes;
mod retirement;
mod source_upgrades;
mod stacktrace;
mod wave2_wiring;
mod worktree_stats;
mod wrap_clients;

mod review_source;
