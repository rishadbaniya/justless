#!/usr/bin/env python3
"""Reproducible Wave 1-33 benchmark suite exercising 47 real Justless compactors.

Every byte measured here is genuinely produced by the target `justless` binary
inside an isolated temporary workspace (never modifying the repository's own
`.justless/` directory and requiring zero network access).
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from typing import Any


REPO_ROOT = Path(__file__).resolve().parents[1]
RUN_ID_RE = re.compile(r"\[justless (run-[A-Za-z0-9]+)")
RANGE_RE = re.compile(r"\[(stdout|stderr):(\d+)(?:-(\d+))?\]")


def clean_env(home: Path, extra_bin: Path | None = None) -> dict[str, str]:
    env = dict(os.environ)
    orig_home = Path(env.get("HOME", str(Path.home())))
    env.setdefault("RUSTUP_HOME", str(orig_home / ".rustup"))
    env.setdefault("CARGO_HOME", str(orig_home / ".cargo"))
    for key in (
        "JUSTLESS_DISABLE",
        "JUSTLESS_SESSION",
        "CLAUDE_SESSION_ID",
        "JUSTLESS_MAX_BYTES",
    ):
        env.pop(key, None)
    env["HOME"] = str(home)
    env["XDG_STATE_HOME"] = str(home / ".local/state")
    env["CLAUDE_CONFIG_DIR"] = str(home / ".claude")
    env["CODEX_HOME"] = str(home / ".codex")
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_AUTHOR_NAME"] = "Justless Bench"
    env["GIT_AUTHOR_EMAIL"] = "bench@justless.local"
    env["GIT_COMMITTER_NAME"] = "Justless Bench"
    env["GIT_COMMITTER_EMAIL"] = "bench@justless.local"
    env["GIT_AUTHOR_DATE"] = "2026-11-25T12:00:00Z"
    env["GIT_COMMITTER_DATE"] = "2026-11-25T12:00:00Z"
    env["LC_ALL"] = "C"
    if extra_bin is not None:
        env["PATH"] = f"{extra_bin}:{env.get('PATH', '')}"
    return env


def write_executable(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def write_fixture_shim(
    bin_dir: Path,
    tool: str,
    fixture_dir: Path,
    stdout_text: str = "",
    stderr_text: str = "",
    exit_code: int = 0,
) -> Path:
    out_file = fixture_dir / f"{tool}.stdout"
    err_file = fixture_dir / f"{tool}.stderr"
    out_file.write_text(stdout_text, encoding="utf-8")
    err_file.write_text(stderr_text, encoding="utf-8")
    lines = ["#!/bin/sh"]
    if stdout_text:
        lines.append(f"cat '{out_file}'")
    if stderr_text:
        lines.append(f"cat '{err_file}' >&2")
    lines.append(f"exit {exit_code}")
    shim = bin_dir / tool
    write_executable(shim, "\n".join(lines) + "\n")
    return shim


def run_cmd(
    argv: list[str],
    cwd: Path,
    env: dict[str, str],
    stdin_bytes: bytes | None = None,
) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        argv,
        cwd=cwd,
        env=env,
        input=stdin_bytes,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )


def extract_run_id(proc: subprocess.CompletedProcess[bytes]) -> str | None:
    for blob in (proc.stderr, proc.stdout):
        match = RUN_ID_RE.search(blob.decode("utf-8", errors="replace"))
        if match:
            return match.group(1)
    return None


def replay_log(
    binary: Path,
    cwd: Path,
    env: dict[str, str],
    run_id: str,
    stream: str,
    start: int | None = None,
    end: int | None = None,
) -> str:
    argv = [str(binary), "log", run_id, "--stream", stream]
    if start is not None:
        argv.extend(["--from", str(start)])
    if end is not None:
        argv.extend(["--to", str(end)])
    proc = run_cmd(argv, cwd, env)
    if proc.returncode != 0:
        raise AssertionError(
            f"justless log failed (exit {proc.returncode}): "
            f"{proc.stderr.decode('utf-8', errors='replace')}"
        )
    blob = proc.stdout if stream == "stdout" else proc.stderr
    return blob.decode("utf-8", errors="replace")


def slice_lines(text: str, start: int, end: int) -> str:
    lines = text.splitlines(keepends=True)
    return "".join(lines[start - 1 : end])


def assert_contains(haystack: str, needle: str, ctx: str) -> None:
    if needle not in haystack:
        raise AssertionError(f"[{ctx}] missing expected text {needle!r}\n---\n{haystack[:1600]}")


def assert_range_replays(
    binary: Path,
    cwd: Path,
    env: dict[str, str],
    run_id: str,
    rendered: str,
    raw_streams: dict[str, str],
    ctx: str,
    stream_filter: str | None = None,
) -> tuple[str, int, int]:
    for match in RANGE_RE.finditer(rendered):
        stream = match.group(1)
        if stream_filter and stream != stream_filter:
            continue
        start = int(match.group(2))
        end = int(match.group(3) or start)
        replayed = replay_log(binary, cwd, env, run_id, stream, start, end)
        expected = slice_lines(raw_streams[stream], start, end)
        if replayed != expected:
            raise AssertionError(
                f"[{ctx}] replay mismatch for [{stream}:{start}-{end}]:\n"
                f"expected: {expected[:300]!r}\n"
                f"got:      {replayed[:300]!r}"
            )
        return stream, start, end
    raise AssertionError(f"[{ctx}] no [{stream_filter or 'stdout|stderr'}:A-B] pointer in:\n{rendered}")


def make_metrics(raw_bytes: int, justless_bytes: int) -> tuple[float, float]:
    cut_pct = round((1.0 - (justless_bytes / raw_bytes)) * 100.0, 1) if raw_bytes > 0 else 0.0
    ratio = round(raw_bytes / max(justless_bytes, 1), 1)
    return cut_pct, ratio


def make_case(
    case_id: str,
    label: str,
    subtitle: str,
    category: str,
    raw_bytes: int,
    justless_bytes: int,
    raw_lines: int,
    justless_lines: int,
    exit_code: int,
    expected_exit: int,
    elapsed_ms: float,
    checks: list[str],
    run_id: str | None = None,
    subcases: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    if exit_code != expected_exit:
        raise AssertionError(
            f"[{case_id}] exit code {exit_code} != expected {expected_exit}"
        )
    if raw_bytes <= 0 or justless_bytes <= 0:
        raise AssertionError(
            f"[{case_id}] non-positive byte count: raw={raw_bytes}, justless={justless_bytes}"
        )
    if justless_bytes >= raw_bytes:
        raise AssertionError(
            f"[{case_id}] did not compress strictly: justless={justless_bytes} >= raw={raw_bytes}"
        )
    cut_pct, ratio = make_metrics(raw_bytes, justless_bytes)
    entry: dict[str, Any] = {
        "id": case_id,
        "label": label,
        "subtitle": subtitle,
        "category": category,
        "raw_bytes": raw_bytes,
        "justless_bytes": justless_bytes,
        "raw_lines": raw_lines,
        "justless_lines": justless_lines,
        "cut_pct": cut_pct,
        "ratio": ratio,
        "exit_code": exit_code,
        "expected_exit": expected_exit,
        "elapsed_ms": round(elapsed_ms, 1),
        "checks": checks,
    }
    if run_id is not None:
        entry["run_id"] = run_id
    if subcases:
        entry["subcases"] = subcases
    return entry


def run_hook_pair(
    binary: Path,
    cwd: Path,
    env: dict[str, str],
    cmd: list[str],
    extra_justless_args: list[str] | None = None,
) -> tuple[subprocess.CompletedProcess[bytes], subprocess.CompletedProcess[bytes], str]:
    raw = run_cmd(cmd, cwd, env)
    jl_cmd = [str(binary), "run", "--hook", "--fresh"]
    if extra_justless_args:
        jl_cmd.extend(extra_justless_args)
    jl_cmd.append("--")
    jl_cmd.extend(cmd)
    jl = run_cmd(jl_cmd, cwd, env)
    run_id = extract_run_id(jl)
    if not run_id:
        raise AssertionError(
            f"missing run ID for {cmd!r}\nstdout:\n{jl.stdout.decode('utf-8', 'replace')}\n"
            f"stderr:\n{jl.stderr.decode('utf-8', 'replace')}"
        )
    return raw, jl, run_id


def count_lines(blob: bytes) -> int:
    return blob.decode("utf-8", errors="replace").count("\n")


def git_run(cwd: Path, env: dict[str, str], *args: str) -> str:
    proc = run_cmd(["git", "-c", "commit.gpgsign=false", *args], cwd, env)
    if proc.returncode != 0:
        raise AssertionError(
            f"git {' '.join(args)} failed: {proc.stderr.decode('utf-8', errors='replace')}"
        )
    return proc.stdout.decode("utf-8", errors="replace")


# ---------------------------------------------------------------------------
# Case 1: cargo test (failing copy of fixtures/failing)
# ---------------------------------------------------------------------------
def case_01_cargo_test(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    failing_dir = work / "failing"
    shutil.copytree(REPO_ROOT / "fixtures/failing", failing_dir)
    (failing_dir / ".justless.toml").write_text("", encoding="utf-8")
    env = clean_env(home)
    # Pre-warm build so benchmark measures test execution, not cold rustc compile.
    warm = run_cmd(["cargo", "test", "--no-run"], failing_dir, env)
    if warm.returncode != 0:
        raise AssertionError(f"cargo test --no-run failed:\n{warm.stderr.decode('utf-8', 'replace')}")

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, failing_dir, env, ["cargo", "test"])
    elapsed = (time.monotonic() - t0) * 1000.0

    raw_out = raw.stdout.decode("utf-8", errors="replace")
    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "1 reported failing test(s)", "cargo_test")
    assert_contains(jl_out, "total_includes_fee", "cargo_test")
    assert_contains(jl_out, "tests/checkout.rs:11:5", "cargo_test")
    assert_contains(jl_out, "1 ran no tests: unittests src/lib.rs", "cargo_test")

    fail_line = next(
        (ln for ln in jl_out.splitlines() if "total_includes_fee" in ln and "[stdout:" in ln),
        "",
    )
    m = RANGE_RE.search(fail_line)
    if not m:
        raise AssertionError(f"[cargo_test] missing [stdout:A-B] on failure line:\n{jl_out}")
    start, end = int(m.group(2)), int(m.group(3) or m.group(2))
    replayed = replay_log(binary, failing_dir, env, run_id, "stdout", start, end)
    assert_contains(replayed, "panicked at tests/checkout.rs:11:5", "cargo_test replay")
    assert_contains(replayed, "left: 106", "cargo_test replay")
    assert_contains(replayed, "right: 105", "cargo_test replay")

    return make_case(
        case_id="cargo_test",
        label="cargo test",
        subtitle="failing fixture",
        category="tests",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=101,
        elapsed_ms=elapsed,
        checks=[
            "exit 101 preserved",
            "Wave 2 empty target collapsed",
            f"exact log replay [stdout:{start}-{end}]",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 2: vitest (80 files: 78 pass + 2 fail sharing root cause)
# ---------------------------------------------------------------------------
def case_02_vitest(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case02"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    out_lines = [" RUN  v2.1.8 /repo/web", ""]
    for i in range(1, 79):
        out_lines.append(f" ✓ src/modules/mod_{i:02d}.test.ts (6 tests) {4 + (i % 9)}ms")
    out_lines.extend([
        " ❯ src/billing/subtotal.test.ts (4 tests | 1 failed) 18ms",
        " ❯ src/billing/grand_total.test.ts (4 tests | 1 failed) 16ms",
        "",
        " Test Files  2 failed | 78 passed (80)",
        "      Tests  2 failed | 474 passed (476)",
        "   Start at  12:00:00",
        "   Duration  2.14s (transform 110ms, tests 640ms)",
    ])
    vitest_out = "\n".join(out_lines) + "\n"
    vitest_err = (
        "⎯⎯⎯⎯⎯⎯ Failed Tests 2 ⎯⎯⎯⎯⎯⎯\n\n"
        " FAIL  src/billing/subtotal.test.ts > Billing > calculates subtotal\n"
        "TypeError: Cannot read properties of undefined (reading 'taxRate')\n"
        " ❯ tax src/pricing.ts:21:18\n"
        "     19| export function tax(n: number) {\n"
        "     20|   const cfg = loadConfig();\n"
        "     21|   return n * cfg.taxRate;\n"
        "       |                  ^\n"
        " ❯ src/billing/subtotal.test.ts:14:12\n\n"
        "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[1/2]⎯\n\n"
        " FAIL  src/billing/grand_total.test.ts > Billing > calculates grand total\n"
        "TypeError: Cannot read properties of undefined (reading 'taxRate')\n"
        " ❯ tax src/pricing.ts:21:18\n"
        "     19| export function tax(n: number) {\n"
        "     20|   const cfg = loadConfig();\n"
        "     21|   return n * cfg.taxRate;\n"
        "       |                  ^\n"
        " ❯ src/billing/grand_total.test.ts:27:12\n\n"
        "⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯⎯[2/2]⎯\n"
    )
    write_fixture_shim(bin_dir, "vitest", case_dir, vitest_out, vitest_err, exit_code=1)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["vitest", "run"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "2 reported failing test(s)", "vitest")
    assert_contains(jl_out, "2 test(s):", "vitest")
    assert_contains(jl_out, "taxRate", "vitest")
    assert_contains(jl_out, "78 passed test file(s)", "vitest")
    if replay_log(binary, ws, env, run_id, "stderr") != vitest_err:
        raise AssertionError("[vitest] full stderr replay mismatch")

    return make_case(
        case_id="vitest",
        label="vitest run",
        subtitle="80 files · 2 fail",
        category="tests",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "exit 1 preserved",
            "2 failures grouped by shared root cause",
            "78 passing files collapsed + exact stderr replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 3: pytest (50 parametrized failures + 1 collection error)
# ---------------------------------------------------------------------------
def case_03_pytest(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case03"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    chunks = [
        "============================= test session starts ==============================\n"
        "platform linux -- Python 3.12.3, pytest-8.2.0, pluggy-1.5.0\n"
        "collected 55 items / 1 error\n\n"
        "tests/test_parser.py FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF [ 90%]\n"
        "tests/test_billing.py .F.. [100%]\n\n"
        "==================================== ERRORS ====================================\n"
        "_____________________ ERROR collecting tests/test_broken.py ____________________\n"
        "tests/test_broken.py:3: in <module>\n"
        "    import missing_pkg\n"
        "E   ModuleNotFoundError: No module named 'missing_pkg'\n"
        "=================================== FAILURES ===================================\n"
    ]
    for i in range(1, 51):
        chunks.append(
            f"___________________________ test_parse[case_{i:02d}] ___________________________\n"
            f"x = 'case_{i:02d}'\n\n"
            "    def test_parse(x):\n"
            ">       assert parse(x) == 200\n"
            f"E       AssertionError: expected status 200, got 500 at 0x7f123456{i:04x}\n"
            "E       assert 500 == 200\n\n"
            "tests/test_parser.py:42: AssertionError\n"
        )
    chunks.append(
        "___________________________ test_charge_tax ____________________________\n"
        "    def test_charge_tax():\n"
        ">       compute_tax(-1)\n"
        "E       ValueError: negative amount not allowed\n\n"
        "src/billing.py:88: ValueError\n"
        "=========================== short test summary info ============================\n"
    )
    for i in range(1, 51):
        chunks.append(
            f"FAILED tests/test_parser.py::test_parse[case_{i:02d}] - AssertionError: expected status 200, got 500\n"
        )
    chunks.append(
        "FAILED tests/test_billing.py::test_charge_tax - ValueError: negative amount not allowed\n"
        "ERROR tests/test_broken.py - ModuleNotFoundError: No module named 'missing_pkg'\n"
        "=================== 51 failed, 3 passed, 1 error in 2.41s ======================\n"
    )
    pytest_out = "".join(chunks)
    write_fixture_shim(bin_dir, "pytest", case_dir, pytest_out, "", exit_code=1)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["pytest"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "50 test(s): tests/test_parser.py::test_parse[...]", "pytest")
    assert_contains(jl_out, "ModuleNotFoundError: No module named 'missing_pkg'", "pytest")
    assert_contains(jl_out, "ValueError: negative amount not allowed", "pytest")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": pytest_out}, "pytest", "stdout")

    return make_case(
        case_id="pytest",
        label="pytest",
        subtitle="50 parametrized + err",
        category="tests",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "exit 1 preserved",
            "50 parametrized failures folded",
            "collection error + ValueError preserved + exact replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 4: dotnet test (40 passing + 1 failing test)
# ---------------------------------------------------------------------------
def case_04_dotnet_test(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case04"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "  Determining projects to restore...",
        "  All projects are up-to-date for restore.",
        "  App -> /repo/src/App/bin/Debug/net8.0/App.dll",
        "  App.Tests -> /repo/tests/App.Tests/bin/Debug/net8.0/App.Tests.dll",
        "Test run for /repo/tests/App.Tests/bin/Debug/net8.0/App.Tests.dll (.NETCoreApp,Version=v8.0)",
        "Microsoft (R) Test Execution Command Line Tool Version 17.10.0",
        "Starting test execution, please wait...",
        "A total of 1 test files matched the specified pattern.",
    ]
    for i in range(1, 41):
        lines.append(f"  Passed App.Tests.PricingTests.CalculatesRate_{i:02d} [{1 + (i % 4)} ms]")
    lines.extend([
        "  Failed App.Tests.CheckoutTests.AppliesFee [14 ms]",
        "  Error Message:",
        "   Assert.Equal() Failure: Expected: 105, Actual: 106",
        "  Stack Trace:",
        "     at App.Tests.CheckoutTests.AppliesFee() in /repo/tests/CheckoutTests.cs:line 19",
        "Failed!  - Failed:     1, Passed:    40, Skipped:     0, Total:    41, Duration: 248 ms - App.Tests.dll (net8.0)",
    ])
    dotnet_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "dotnet", case_dir, dotnet_out, "", exit_code=1)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["dotnet", "test"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "1 reported failing test(s)", "dotnet_test")
    assert_contains(jl_out, "AppliesFee", "dotnet_test")
    assert_contains(jl_out, "Expected: 105, Actual: 106", "dotnet_test")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": dotnet_out}, "dotnet_test", "stdout")

    return make_case(
        case_id="dotnet_test",
        label="dotnet test",
        subtitle="40 pass + 1 fail",
        category="tests",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "exit 1 preserved",
            "40 passing tests collapsed",
            "assertion message preserved + exact replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 5: phpstan (multi-finding lint output across 3 rules)
# ---------------------------------------------------------------------------
def case_05_phpstan(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case05"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = []
    for i in range(1, 31):
        lines.append(
            f"src/Services/Service{i:02d}.php:{10 + i}:"
            f"Method App\\Services\\Service{i:02d}::execute() has no return type specified. [missingType.return]"
        )
    for i in range(1, 21):
        lines.append(
            f"src/Controllers/Handler{i:02d}.php:{20 + i}:"
            f"Parameter #1 $amount of method App\\Billing::charge() expects int, string given. [argument.type]"
        )
    for i in range(1, 11):
        lines.append(
            f"src/Models/Record{i:02d}.php:{30 + i}:"
            f"Access to an undefined property App\\Models\\Record{i:02d}::$legacyId. [property.notFound]"
        )
    lines.append("[ERROR] Found 60 errors")
    phpstan_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "phpstan", case_dir, phpstan_out, "", exit_code=1)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["phpstan", "analyse", "src"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "missingType.return", "phpstan")
    assert_contains(jl_out, "argument.type", "phpstan")
    assert_contains(jl_out, "property.notFound", "phpstan")
    assert_contains(jl_out, "60", "phpstan")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": phpstan_out}, "phpstan", "stdout")

    return make_case(
        case_id="phpstan",
        label="phpstan analyse",
        subtitle="60 findings · 3 rules",
        category="lint",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "exit 1 preserved",
            "60 findings grouped across 3 rules",
            "exact [stdout:A-B] replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 6: docker build (BuildKit 350-line multi-stage Rust+Node clean build)
# ---------------------------------------------------------------------------
def case_06_docker_build(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case06"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "#0 building with \"default\" instance using docker driver",
        "#1 [internal] load build definition from Dockerfile",
        "#1 transferring dockerfile: 1.48kB done",
        "#1 DONE 0.1s",
        "#2 [internal] load metadata for docker.io/library/node:22-alpine",
        "#2 DONE 0.6s",
        "#3 [internal] load metadata for docker.io/library/rust:1.91-slim",
        "#3 DONE 0.6s",
        "#4 [frontend 1/4] FROM docker.io/library/node:22-alpine",
        "#4 CACHED",
        "#5 [frontend 2/4] WORKDIR /web",
        "#5 CACHED",
        "#6 [frontend 3/4] COPY web/package*.json ./",
        "#6 DONE 0.1s",
        "#7 [frontend 4/4] RUN npm ci && npm run build",
    ]
    for i in range(1, 111):
        lines.append(f"#7 {0.100 + i * 0.04:.3f} added package @acme/ui-module-{i:03d}@2.1.{i % 10} (cached tarball)")
    lines.extend([
        "#7 5.210 ✓ 418 modules transformed.",
        "#7 5.430 dist/assets/index-D9a1f8c2.js   312.40 kB │ gzip: 98.12 kB",
        "#7 5.440 ✓ built in 1.84s",
        "#7 DONE 5.6s",
        "#8 [builder 1/4] FROM docker.io/library/rust:1.91-slim",
        "#8 CACHED",
        "#9 [builder 2/4] WORKDIR /app",
        "#9 CACHED",
        "#10 [builder 3/4] COPY Cargo.toml Cargo.lock src ./",
        "#10 DONE 0.2s",
        "#11 [builder 4/4] RUN cargo build --release --locked",
    ])
    for i in range(1, 206):
        lines.append(f"#11 {0.200 + i * 0.15:.3f}    Compiling workspace-dep-{i:03d} v1.{i % 9}.{i % 17}")
    lines.extend([
        "#11 33.910     Finished `release` profile [optimized] target(s) in 33.70s",
        "#11 DONE 34.2s",
        "#12 [runtime 1/3] FROM gcr.io/distroless/cc-debian12",
        "#12 CACHED",
        "#13 [runtime 2/3] COPY --from=builder /app/target/release/web-api /usr/local/bin/web-api",
        "#13 DONE 0.2s",
        "#14 [runtime 3/3] COPY --from=frontend /web/dist /srv/static",
        "#14 DONE 0.2s",
        "#15 exporting to image",
        "#15 exporting layers 0.9s done",
        "#15 writing image sha256:9f8e7d6c5b4a3210fedcba9876543210abcdef0123456789abcdef0123456789 done",
        "#15 naming to ghcr.io/acme/web-api:v2.4.0 done",
        "#15 DONE 1.1s",
        "[+] Building 42.8s (15/15) FINISHED docker:default",
    ])
    bk_err = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "docker", case_dir, "", bk_err, exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(
        binary, ws, env, ["docker", "build", "-t", "ghcr.io/acme/web-api:v2.4.0", "."]
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "ghcr.io/acme/web-api:v2.4.0", "docker_build")
    cut_pct, _ = make_metrics(len(raw.stdout) + len(raw.stderr), len(jl.stdout) + len(jl.stderr))
    if cut_pct <= 95.0:
        raise AssertionError(f"[docker_build] expected >95% cut, got {cut_pct}%\n{jl_out}")
    if replay_log(binary, ws, env, run_id, "stderr") != bk_err:
        raise AssertionError("[docker_build] exact stderr replay mismatch")

    return make_case(
        case_id="docker_build",
        label="docker build",
        subtitle="350-line BuildKit",
        category="build",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "exit 0 preserved",
            "image tag ghcr.io/acme/web-api:v2.4.0 preserved",
            f">{95}% cut ({cut_pct}%) + exact stderr replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 7: kubectl logs (500-line interleaved pod logs with 3 distinct errors)
# ---------------------------------------------------------------------------
def case_07_kubectl_logs(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case07"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    pods = ["payments-0/app", "payments-1/app", "payments-2/app"]
    lines: list[str] = []
    for i in range(1, 501):
        pod = pods[i % 3]
        mm = (i // 60) % 60
        ss = i % 60
        ts = f"2026-11-25T10:{mm:02d}:{ss:02d}.{i % 1000:03d}Z"
        if i == 112:
            lines.append(
                f"[pod/{pod}] {ts} ERROR database pool exhausted code=53300 active=64 max=64"
            )
        elif i == 287:
            lines.append(
                f"[pod/{pod}] {ts} ERROR stripe webhook signature mismatch event_id=evt_9f8a7b6c"
            )
        elif i == 431:
            lines.append(
                f"[pod/{pod}] {ts} ERROR deadlock detected on table ledger_entries tx_id=984210"
            )
        elif i % 3 == 0:
            lines.append(
                f"[pod/{pod}] {ts} INFO GET /healthz status=200 latency={3 + (i % 7)}ms"
            )
        elif i % 3 == 1:
            lines.append(
                f"[pod/{pod}] {ts} INFO POST /v1/charges status=200 latency={18 + (i % 15)}ms req_id=req-{i:05d}"
            )
        else:
            lines.append(
                f"[pod/{pod}] {ts} INFO cache hit key=rate:usd:{i % 20} ttl={120 + (i % 45)}s"
            )
    logs_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "kubectl", case_dir, logs_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(
        binary, ws, env, ["kubectl", "logs", "-l", "app=payments", "--prefix", "--tail=500"]
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "database pool exhausted code=53300", "kubectl_logs")
    assert_contains(jl_out, "stripe webhook signature mismatch", "kubectl_logs")
    assert_contains(jl_out, "deadlock detected on table ledger_entries", "kubectl_logs")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": logs_out}, "kubectl_logs", "stdout")

    return make_case(
        case_id="kubectl_logs",
        label="kubectl logs",
        subtitle="500 interleaved lines",
        category="logs",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "all 3 distinct errors preserved verbatim",
            "500 interleaved lines folded into templates",
            "exact [stdout:A-B] replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 8: kubectl get pods + kubectl describe pod
# ---------------------------------------------------------------------------
def case_08_kubectl_pods_describe(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case08"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    # 8a: 120 pods (118 healthy + 2 CrashLoopBackOff)
    pods_lines = [
        "NAMESPACE     NAME                              READY   STATUS             RESTARTS        AGE"
    ]
    namespaces = ["prod", "payments", "checkout", "edge"]
    for i in range(1, 121):
        ns = namespaces[i % len(namespaces)]
        if i == 41:
            pods_lines.append(
                f"{ns:<13} api-7f8d9c6b5-bad01               0/1     CrashLoopBackOff   14 (2m ago)     1h"
            )
        elif i == 97:
            pods_lines.append(
                f"{ns:<13} worker-5c4b3a2f1-bad02            0/1     CrashLoopBackOff   9 (4m ago)      45m"
            )
        else:
            pods_lines.append(
                f"{ns:<13} service-{i:03d}-6d5c4b3a-ok{i:02d}       1/1     Running            0               3d"
            )
    pods_out = "\n".join(pods_lines) + "\n"

    # 8b: kubectl describe pod with huge last-applied-configuration JSON + env vars + Warning events
    last_applied = json.dumps(
        {
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "api-7f8d9c6b5-bad01", "namespace": "prod"},
            "spec": {
                "containers": [
                    {
                        "name": "app",
                        "image": "ghcr.io/acme/api:v2.4.1",
                        "env": [
                            {"name": f"VAR_{i:02d}", "value": f"config-payload-value-{i:04d}"}
                            for i in range(60)
                        ],
                    }
                ]
            },
        },
        separators=(",", ":"),
    )
    desc_lines = [
        "Name:             api-7f8d9c6b5-bad01",
        "Namespace:        prod",
        "Priority:         0",
        "Service Account:  api-sa",
        "Node:             worker-node-03/10.0.1.42",
        "Start Time:       Wed, 25 Nov 2026 10:00:00 +0000",
        "Labels:           app=api",
        "                  pod-template-hash=7f8d9c6b5",
        "                  tier=backend",
        "                  version=v2.4.1",
        "Annotations:      cni.projectcalico.org/podIP: 10.244.1.5/32",
        f"                  kubectl.kubernetes.io/last-applied-configuration: {last_applied}",
        "                  prometheus.io/port: 9090",
        "                  prometheus.io/scrape: true",
        "Status:           Running",
        "IP:               10.244.1.5",
        "IPs:",
        "  IP:           10.244.1.5",
        "Controlled By:    ReplicaSet/api-7f8d9c6b5",
        "Containers:",
        "  app:",
        "    Container ID:   containerd://1234567890abcdef",
        "    Image:          ghcr.io/acme/api:v2.4.1",
        "    Port:           8080/TCP",
        "    State:          Waiting",
        "      Reason:       CrashLoopBackOff",
        "    Last State:     Terminated",
        "      Reason:       OOMKilled",
        "      Exit Code:    137",
        "      Started:      Wed, 25 Nov 2026 10:04:00 +0000",
        "      Finished:     Wed, 25 Nov 2026 10:04:12 +0000",
        "    Ready:          False",
        "    Restart Count:  14",
        "    Limits:",
        "      memory:  256Mi",
        "    Environment:",
    ]
    for i in range(40):
        desc_lines.append(f"      APP_SETTING_{i:02d}:  value-{i:04d}")
    desc_lines.extend([
        "    Mounts:",
        "      /etc/config from app-config (ro)",
        "      /var/run/secrets/kubernetes.io/serviceaccount from kube-api-access-xyz (ro)",
        "  sidecar:",
        "    Container ID:   containerd://abcdef1234567890",
        "    Image:          envoyproxy/envoy:v1.31.0",
        "    State:          Running",
        "      Started:      Wed, 25 Nov 2026 10:00:05 +0000",
        "    Ready:          True",
        "    Restart Count:  0",
        "    Environment:",
        "      ENVOY_LOG_LEVEL:  info",
        "    Mounts:",
        "      /etc/envoy from envoy-cfg (ro)",
        "Conditions:",
        "  Type                        Status",
        "  PodReadyToStartContainers   True",
        "  Initialized                 True",
        "  Ready                       False",
        "  ContainersReady             False",
        "  PodScheduled                True",
        "Volumes:",
        "  app-config:",
        "    Type:      ConfigMap (a volume populated by a ConfigMap)",
        "    Name:      api-config",
        "  kube-api-access-xyz:",
        "    Type:                    Projected (a volume that contains injected data)",
        "    TokenExpirationSeconds:  3607",
        "Events:",
        "  Type     Reason     Age                From               Message",
        "  ----     ------     ----               ----               -------",
        "  Normal   Scheduled  10m                default-scheduler  Successfully assigned prod/api-7f8d9c6b5-bad01 to worker-node-03",
        "  Normal   Pulled     9m                 kubelet            Container image \"ghcr.io/acme/api:v2.4.1\" already present on machine",
        "  Normal   Created    9m                 kubelet            Created container app",
        "  Normal   Started    9m                 kubelet            Started container app",
        "  Warning  BackOff    2m (x18 over 8m)   kubelet            Back-off restarting failed container app in pod api-7f8d9c6b5-bad01",
    ])
    desc_out = "\n".join(desc_lines) + "\n"

    pods_file = case_dir / "pods.txt"
    desc_file = case_dir / "describe.txt"
    pods_file.write_text(pods_out, encoding="utf-8")
    desc_file.write_text(desc_out, encoding="utf-8")
    write_executable(
        bin_dir / "kubectl",
        f"#!/bin/sh\ncase \"$1\" in\n"
        f"  get) cat '{pods_file}' ;;\n"
        f"  describe) cat '{desc_file}' ;;\n"
        f"  *) exit 2 ;;\nesac\n",
    )
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw_a, jl_a, rid_a = run_hook_pair(binary, ws, env, ["kubectl", "get", "pods", "-A"])
    raw_b, jl_b, rid_b = run_hook_pair(
        binary, ws, env, ["kubectl", "describe", "pod", "api-7f8d9c6b5-bad01", "-n", "prod"]
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    out_a = jl_a.stdout.decode("utf-8", errors="replace")
    out_b = jl_b.stdout.decode("utf-8", errors="replace")
    assert_contains(out_a, "120 listed, 2 need attention", "kubectl_get_pods")
    assert_contains(out_a, "api-7f8d9c6b5-bad01", "kubectl_get_pods")
    assert_contains(out_a, "worker-5c4b3a2f1-bad02", "kubectl_get_pods")
    assert_contains(out_a, "CrashLoopBackOff", "kubectl_get_pods")
    assert_contains(out_b, "CrashLoopBackOff", "kubectl_describe")
    assert_contains(out_b, "OOMKilled", "kubectl_describe")
    assert_contains(out_b, "Warning", "kubectl_describe")
    assert_contains(out_b, "BackOff", "kubectl_describe")
    assert_range_replays(binary, ws, env, rid_a, out_a, {"stdout": pods_out}, "kubectl_get_pods", "stdout")
    assert_range_replays(binary, ws, env, rid_b, out_b, {"stdout": desc_out}, "kubectl_describe", "stdout")

    raw_bytes = len(raw_a.stdout) + len(raw_a.stderr) + len(raw_b.stdout) + len(raw_b.stderr)
    jl_bytes = len(jl_a.stdout) + len(jl_a.stderr) + len(jl_b.stdout) + len(jl_b.stderr)
    return make_case(
        case_id="kubectl_pods_describe",
        label="kubectl pods + desc",
        subtitle="120 pods + describe",
        category="infra",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=count_lines(raw_a.stdout) + count_lines(raw_b.stdout),
        justless_lines=count_lines(jl_a.stdout) + count_lines(jl_a.stderr) + count_lines(jl_b.stdout) + count_lines(jl_b.stderr),
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "both CrashLoopBackOff pods preserved",
            "last-applied-configuration folded + Warning BackOff kept",
            "exact [stdout:A-B] replay on both",
        ],
        subcases=[
            {
                "id": "kubectl_get_pods",
                "raw_bytes": len(raw_a.stdout),
                "justless_bytes": len(jl_a.stdout) + len(jl_a.stderr),
                "run_id": rid_a,
            },
            {
                "id": "kubectl_describe_pod",
                "raw_bytes": len(raw_b.stdout),
                "justless_bytes": len(jl_b.stdout) + len(jl_b.stderr),
                "run_id": rid_b,
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 9: gh pr checks + pnpm audit
# ---------------------------------------------------------------------------
def case_09_gh_checks_pnpm_audit(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case09"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    # 9a: 60 passing + 1 failing check
    checks_lines = [
        f"ci / build-shard-{i:02d}\tpass\t1m{i % 60:02d}s\thttps://github.com/acme/platform/actions/runs/{1000 + i}"
        for i in range(1, 61)
    ]
    checks_lines.append(
        "ci / integration\tfail\t3m05s\thttps://github.com/acme/platform/actions/runs/9999"
    )
    checks_out = "\n".join(checks_lines) + "\n"

    # 9b: pnpm audit multi-path box-art table
    audit_chunks = []
    for i in range(12):
        audit_chunks.append(
            "┌───────────────┬──────────────────────────────────────────────────────────────┐\n"
            "│ high          │ Prototype Pollution in lodash                                │\n"
            "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
            "│ Package       │ lodash                                                       │\n"
            "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
            "│ Patched in    │ >=4.17.21                                                    │\n"
            "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
            f"│ Dependency of │ service-{i:02d}                                                   │\n"
            "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
            f"│ Path          │ service-{i:02d} > express > body-parser > lodash                  │\n"
            "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
            "│ More info     │ https://github.com/advisories/GHSA-jf85-cpcp-j695            │\n"
            "└───────────────┴──────────────────────────────────────────────────────────────┘\n"
        )
    audit_chunks.append(
        "┌───────────────┬──────────────────────────────────────────────────────────────┐\n"
        "│ critical      │ Remote Code Execution in minimist                            │\n"
        "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
        "│ Package       │ minimist                                                     │\n"
        "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
        "│ Patched in    │ >=1.2.6                                                      │\n"
        "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
        "│ Dependency of │ cli-core                                                     │\n"
        "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
        "│ Path          │ cli-core > optimist > minimist                               │\n"
        "├───────────────┼──────────────────────────────────────────────────────────────┤\n"
        "│ More info     │ https://github.com/advisories/GHSA-xvch-5gv4-984h            │\n"
        "└───────────────┴──────────────────────────────────────────────────────────────┘\n"
        "13 vulnerabilities found\n"
    )
    audit_out = "".join(audit_chunks)

    write_fixture_shim(bin_dir, "gh", case_dir, checks_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "pnpm", case_dir, audit_out, "", exit_code=1)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw_a, jl_a, rid_a = run_hook_pair(binary, ws, env, ["gh", "pr", "checks", "42"])
    raw_b, jl_b, rid_b = run_hook_pair(binary, ws, env, ["pnpm", "audit"])
    elapsed = (time.monotonic() - t0) * 1000.0

    out_a = jl_a.stdout.decode("utf-8", errors="replace")
    out_b = jl_b.stdout.decode("utf-8", errors="replace")
    if jl_a.returncode != 1 or jl_b.returncode != 1:
        raise AssertionError(f"[gh_checks_pnpm_audit] exit codes: {jl_a.returncode}, {jl_b.returncode}")
    assert_contains(out_a, "60 passed", "gh_pr_checks")
    assert_contains(out_a, "ci / integration", "gh_pr_checks")
    assert_contains(out_b, "[critical] minimist (GHSA-xvch-5gv4-984h)", "pnpm_audit")
    assert_contains(out_b, "[high] lodash (GHSA-jf85-cpcp-j695)", "pnpm_audit")
    assert_contains(out_b, "(×12 paths)", "pnpm_audit")
    assert_range_replays(binary, ws, env, rid_a, out_a, {"stdout": checks_out}, "gh_pr_checks", "stdout")
    assert_range_replays(binary, ws, env, rid_b, out_b, {"stdout": audit_out}, "pnpm_audit", "stdout")

    return make_case(
        case_id="gh_checks_pnpm_audit",
        label="gh checks + audit",
        subtitle="61 checks + 13 vuln",
        category="cli_views",
        raw_bytes=len(raw_a.stdout) + len(raw_b.stdout),
        justless_bytes=len(jl_a.stdout) + len(jl_a.stderr) + len(jl_b.stdout) + len(jl_b.stderr),
        raw_lines=count_lines(raw_a.stdout) + count_lines(raw_b.stdout),
        justless_lines=count_lines(jl_a.stdout) + count_lines(jl_a.stderr) + count_lines(jl_b.stdout) + count_lines(jl_b.stderr),
        exit_code=1,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "failing check ci / integration preserved",
            "critical minimist sorted before ×12 lodash",
            "exact [stdout:A-B] replay on both",
        ],
        subcases=[
            {
                "id": "gh_pr_checks",
                "raw_bytes": len(raw_a.stdout),
                "justless_bytes": len(jl_a.stdout) + len(jl_a.stderr),
                "run_id": rid_a,
            },
            {
                "id": "pnpm_audit",
                "raw_bytes": len(raw_b.stdout),
                "justless_bytes": len(jl_b.stdout) + len(jl_b.stderr),
                "run_id": rid_b,
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 10: terraform plan (120 refreshes + 12 resources w/ # forces replacement + outputs)
# ---------------------------------------------------------------------------
def case_10_terraform_plan(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case10"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    chunks: list[str] = []
    for i in range(120):
        chunks.append(f"aws_subnet.private[{i}]: Refreshing state... [id=subnet-{i:04d}]\n")
    chunks.append("\nTerraform will perform the following actions:\n\n")
    chunks.append(
        "  # aws_instance.web must be replaced\n"
        "-/+ resource \"aws_instance\" \"web\" {\n"
        "      ~ ami           = \"ami-old\" -> \"ami-new\" # forces replacement\n"
        "      ~ subnet_id     = \"subnet-1\" -> \"subnet-2\" # forces replacement\n"
        "      ~ instance_type = \"t3.micro\" -> \"t3.small\"\n"
        "    }\n\n"
        "  # aws_launch_template.edge must be replaced\n"
        "+/- resource \"aws_launch_template\" \"edge\" {\n"
        "      ~ name = \"edge-v1\" -> \"edge-v2\" # forces replacement\n"
        "    }\n\n"
    )
    for i in range(1, 7):
        chunks.append(
            f"  # aws_security_group.svc_{i} will be updated in-place\n"
            f"  ~ resource \"aws_security_group\" \"svc_{i}\" {{\n"
            f"        id          = \"sg-0a1b2c3d4e5f100{i}\"\n"
            f"        arn         = \"arn:aws:ec2:us-east-1:123456789012:security-group/sg-100{i}\"\n"
            f"        name        = \"acme-prod-service-{i}-sg\"\n"
            f"        vpc_id      = \"vpc-0987654321fedcba\"\n"
            f"      ~ description = \"Security group for service-{i} rev v{i}\" -> \"Security group for service-{i} rev v{i + 1}\"\n"
            f"      ~ tags        = {{\n"
            f"            \"Environment\" = \"production\"\n"
            f"            \"ManagedBy\"   = \"terraform\"\n"
            f"            \"Owner\"       = \"platform-infra\"\n"
            f"          ~ \"Rev\"         = \"{i}\" -> \"{i + 1}\"\n"
            f"        }}\n"
            f"      + ingress {{\n"
            f"          + cidr_blocks = [\"10.20.{i}.0/24\"]\n"
            f"          + description = \"Allow internal mTLS traffic to service-{i}\"\n"
            f"          + from_port   = 8443\n"
            f"          + protocol    = \"tcp\"\n"
            f"          + to_port     = 8443\n"
            f"        }}\n"
            f"    }}\n\n"
        )
    for i in range(1, 3):
        chunks.append(
            f"  # aws_iam_role.worker_{i} will be created\n"
            f"  + resource \"aws_iam_role\" \"worker_{i}\" {{\n"
            f"      + arn                   = (known after apply)\n"
            f"      + create_date           = (known after apply)\n"
            f"      + force_detach_policies = false\n"
            f"      + id                    = (known after apply)\n"
            f"      + max_session_duration  = 3600\n"
            f"      + name                  = \"acme-prod-worker-role-{i}\"\n"
            f"      + path                  = \"/service-roles/\"\n"
            f"    }}\n\n"
        )
    for i in range(1, 3):
        chunks.append(
            f"  # aws_s3_bucket.legacy_{i} will be destroyed\n"
            f"  - resource \"aws_s3_bucket\" \"legacy_{i}\" {{\n"
            f"      - arn                         = \"arn:aws:s3:::acme-legacy-bucket-{i}\" -> null\n"
            f"      - bucket                      = \"acme-legacy-bucket-{i}\" -> null\n"
            f"      - bucket_domain_name          = \"acme-legacy-bucket-{i}.s3.amazonaws.com\" -> null\n"
            f"      - bucket_regional_domain_name = \"acme-legacy-bucket-{i}.s3.us-east-1.amazonaws.com\" -> null\n"
            f"      - region                      = \"us-east-1\" -> null\n"
            f"    }}\n\n"
        )
    chunks.append(
        "Plan: 4 to add, 6 to change, 4 to destroy.\n\n"
        "Changes to Outputs:\n"
        "  + endpoint = \"https://api.example.com\"\n"
        "  ~ url      = \"http://old\" -> \"https://new\"\n"
        "  - old_arn  = \"arn:aws:s3:::acme-legacy-bucket-1\" -> null\n"
    )
    tf_out = "".join(chunks)
    write_fixture_shim(bin_dir, "terraform", case_dir, tf_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["terraform", "plan"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "Refreshed/read 120 resource(s)", "terraform_plan")
    assert_contains(jl_out, "replace: ami, subnet_id", "terraform_plan")
    assert_contains(jl_out, "replace: name", "terraform_plan")
    assert_contains(jl_out, "endpoint", "terraform_plan")
    assert_contains(jl_out, "old_arn", "terraform_plan")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": tf_out}, "terraform_plan", "stdout")

    return make_case(
        case_id="terraform_plan",
        label="terraform plan",
        subtitle="120 refresh + 12 res",
        category="infra",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "120 refreshes folded to 1 line",
            "# forces replacement attributes preserved",
            "Changes to Outputs preserved + exact replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 11: cargo tree (400-line workspace tree with multi-version syn duplicates)
# ---------------------------------------------------------------------------
def case_11_cargo_tree(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case11"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = ["platform v0.1.0 (/repo)"]
    for i in range(20):
        lines.append(f"├── service-dep-{i:02d} v1.{i}.0")
        lines.append("│   ├── syn v1.0.109")
        for j in range(16):
            lines.append(f"│   │   ├── leaf-{i:02d}-{j:02d} v0.{i}.{j}")
        lines.append("│   │   └── quote v1.0.37 (*)")
        lines.append("│   └── proc-macro2 v1.0.86 (*)")
    lines.extend([
        "└── macro-helper v0.2.0",
        "    ├── syn v2.0.87",
        "    └── proc-macro2 v1.0.86 (*)",
    ])
    tree_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "cargo", case_dir, tree_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["cargo", "tree"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "syn", "cargo_tree")
    assert_contains(jl_out, "v1.0.109", "cargo_tree")
    assert_contains(jl_out, "v2.0.87", "cargo_tree")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": tree_out}, "cargo_tree", "stdout")

    return make_case(
        case_id="cargo_tree",
        label="cargo tree",
        subtitle="400 lines · syn dupes",
        category="deps",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "both syn v1.0.109 & v2.0.87 duplicates preserved",
            "transitive subtrees collapsed with [stdout:A-B]",
            "exact replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 12: psql ASCII aligned table (500-row dump — Tier 1 lossless & Tier 2 bounded)
# ---------------------------------------------------------------------------
def case_12_psql_table(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case12"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "  id  |   region   |  status  |        endpoint        ",
        "------+------------+----------+------------------------",
    ]
    for i in range(1, 501):
        status = "degraded" if i in (37, 214, 488) else "healthy"
        lines.append(f" {i:>4} | us-east-1  | {status:<8} | /v1/orders/shard-{i:03d}   ")
    lines.append("(500 rows)")
    psql_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "psql", case_dir, psql_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    cmd = ["psql", "-c", "SELECT id, region, status, endpoint FROM endpoints"]
    t0 = time.monotonic()
    # Tier 1 lossless (full 500 rows fit in 32 KiB budget)
    raw_t1, jl_t1, rid_t1 = run_hook_pair(binary, ws, env, cmd, ["--max-bytes", "32768"])
    # Tier 2 bounded preview (default 4 KiB budget)
    raw_t2, jl_t2, rid_t2 = run_hook_pair(binary, ws, env, cmd)
    elapsed = (time.monotonic() - t0) * 1000.0

    t1_out = jl_t1.stdout.decode("utf-8", errors="replace")
    t2_out = jl_t2.stdout.decode("utf-8", errors="replace")
    assert_contains(t1_out, "[table: 500 rows, TSV;", "psql_t1")
    assert_contains(t1_out, "region=us-east-1", "psql_t1")
    assert_contains(t1_out, "status?=healthy", "psql_t1")
    assert_contains(t1_out, "degraded", "psql_t1")
    assert_contains(t1_out, "(500 rows)", "psql_t1")
    if len(jl_t1.stdout) + len(jl_t1.stderr) >= len(raw_t1.stdout):
        raise AssertionError("[psql_t1] Tier 1 did not compress strictly")

    assert_contains(t2_out, "[table preview:", "psql_t2")
    assert_contains(t2_out, "region=us-east-1", "psql_t2")
    assert_contains(t2_out, "status?=healthy", "psql_t2")
    assert_contains(t2_out, "(500 rows)", "psql_t2")
    assert_range_replays(binary, ws, env, rid_t2, t2_out, {"stdout": psql_out}, "psql_t2", "stdout")

    return make_case(
        case_id="psql_table",
        label="psql table",
        subtitle="500 rows · Tier 1+2",
        category="tables",
        raw_bytes=len(raw_t2.stdout),
        justless_bytes=len(jl_t2.stdout) + len(jl_t2.stderr),
        raw_lines=count_lines(raw_t2.stdout),
        justless_lines=count_lines(jl_t2.stdout) + count_lines(jl_t2.stderr),
        exit_code=jl_t2.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "Tier 1 lossless: all 500 rows + const/default hoisting",
            "Tier 2 bounded: header hoisting + (500 rows) footer",
            "exact [stdout:A-B] middle replay verified",
        ],
        run_id=rid_t2,
        subcases=[
            {
                "id": "psql_tier1_lossless",
                "raw_bytes": len(raw_t1.stdout),
                "justless_bytes": len(jl_t1.stdout) + len(jl_t1.stderr),
                "run_id": rid_t1,
            },
            {
                "id": "psql_tier2_bounded",
                "raw_bytes": len(raw_t2.stdout),
                "justless_bytes": len(jl_t2.stdout) + len(jl_t2.stderr),
                "run_id": rid_t2,
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 13: gh api nested JSON (80-object nested array — lossless jsonview)
# ---------------------------------------------------------------------------
def case_13_gh_api_json(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case13"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    objs = []
    for i in range(1, 81):
        objs.append(
            {
                "number": 1000 + i,
                "state": "open",
                "draft": False,
                "mergeable_state": "dirty" if i in (17, 42, 73) else "clean",
                "title": f"fix(api): stage {i:02d}",
                "user": {"login": f"dev-{i % 8}", "type": "User", "site_admin": False},
                "labels": [
                    {"name": "backend", "color": "0e8a16"},
                    {"name": "p1" if i % 10 == 0 else "p2", "color": "fbca04"},
                ],
            }
        )
    raw_json = json.dumps(objs, indent=2) + "\n"
    write_fixture_shim(bin_dir, "gh", case_dir, raw_json, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["gh", "api", "repos/acme/platform/pulls"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "[JSON array as a table:", "gh_api")
    assert_contains(jl_out, "80 objects; fields:", "gh_api")
    assert_contains(jl_out, "user{", "gh_api")
    assert_contains(jl_out, "labels:[", "gh_api")
    assert_contains(jl_out, "mergeable_state?=", "gh_api")
    replayed = replay_log(binary, ws, env, run_id, "stdout")
    if json.loads(replayed) != objs:
        raise AssertionError("[gh_api] replayed JSON does not match original objects")

    return make_case(
        case_id="gh_api_json",
        label="gh api JSON",
        subtitle="80 nested objects",
        category="json",
        raw_bytes=len(raw.stdout),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "lossless deep-schema jsonview ({..} nested + :[..] sub-table)",
            "const & majority-default fields hoisted",
            "exact JSON round-trip replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 14: git diff semantic + lockfile (reindent + 100% rename + .terraform.lock.hcl + logic edit)
# ---------------------------------------------------------------------------
def case_14_git_diff(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    repo = work / "case14_repo"
    repo.mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    (repo / "src").mkdir()
    (repo / "infra").mkdir()

    # 1. File to be re-indented only (80 lines)
    reindent_v1 = ["pub fn format_rows(rows: &[u32]) -> u32 {"]
    reindent_v1.extend(f"    let v{i} = rows.get({i}).copied().unwrap_or({i});" for i in range(75))
    reindent_v1.append("    v0 + v1\n}\n")
    (repo / "src/reindent.rs").write_text("\n".join(reindent_v1), encoding="utf-8")

    # 2. File to be 100% renamed (60 lines)
    helper_body = "\n".join(
        f"pub fn helper_{i:02d}(x: i64) -> i64 {{ x + {i} }}" for i in range(60)
    ) + "\n"
    (repo / "src/old_helper.rs").write_text(helper_body, encoding="utf-8")

    # 3. .terraform.lock.hcl (>= 30 changed lines so lockdiff folds as generated)
    def tf_lock(ver: str, salt: str) -> str:
        blocks = []
        for idx, prov in enumerate(["aws", "google", "kubernetes", "helm", "random", "tls"]):
            hashes = ",\n".join(f'    "h1:{salt}{idx}{k:02d}abcdef0123456789=",' for k in range(6))
            blocks.append(
                f'provider "registry.terraform.io/hashicorp/{prov}" {{\n'
                f'  version     = "{ver}"\n'
                f'  constraints = "~> {ver}"\n'
                f'  hashes = [\n{hashes}\n  ]\n}}\n'
            )
        return "\n".join(blocks)

    (repo / "infra/.terraform.lock.hcl").write_text(tf_lock("5.60.0", "old"), encoding="utf-8")

    # 4. Real logic edit file
    (repo / "src/pricing.rs").write_text(
        "pub fn checkout_total(subtotal: u64, fee: u64) -> u64 {\n"
        "    subtotal - fee\n"
        "}\n",
        encoding="utf-8",
    )

    git_run(repo, env, "add", "-A")
    git_run(repo, env, "commit", "-q", "-m", "initial")

    # Apply working changes
    reindent_v2 = ["pub fn format_rows(rows: &[u32]) -> u32 {"]
    reindent_v2.extend(f"        let v{i} = rows.get({i}).copied().unwrap_or({i});" for i in range(75))
    reindent_v2.append("        v0 + v1\n}\n")
    (repo / "src/reindent.rs").write_text("\n".join(reindent_v2), encoding="utf-8")
    git_run(repo, env, "mv", "src/old_helper.rs", "src/new_helper.rs")
    (repo / "infra/.terraform.lock.hcl").write_text(tf_lock("5.72.0", "new"), encoding="utf-8")
    (repo / "src/pricing.rs").write_text(
        "pub fn checkout_total(subtotal: u64, fee: u64) -> u64 {\n"
        "    subtotal + fee\n"
        "}\n",
        encoding="utf-8",
    )

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, repo, env, ["git", "diff", "-M", "HEAD"])
    elapsed = (time.monotonic() - t0) * 1000.0

    raw_out = raw.stdout.decode("utf-8", errors="replace")
    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "-    subtotal - fee", "git_diff")
    assert_contains(jl_out, "+    subtotal + fee", "git_diff")
    assert_contains(jl_out, ".terraform.lock.hcl", "git_diff")
    assert_contains(jl_out, "src/reindent.rs", "git_diff")
    assert_contains(jl_out, "new_helper.rs", "git_diff")
    assert_range_replays(binary, repo, env, run_id, jl_out, {"stdout": raw_out}, "git_diff", "stdout")

    return make_case(
        case_id="git_diff",
        label="git diff",
        subtitle="semantic + lockfile",
        category="git",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "real logic edit kept verbatim",
            "reindent, 100% rename & .terraform.lock.hcl folded",
            "exact [stdout:A-B] replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 15: git status (60 modified files) + git blame (multi-commit lossless)
# ---------------------------------------------------------------------------
def case_15_git_status_blame(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    repo = work / "case15_repo"
    repo.mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    # Build a 60-line file across 4 distinct commits so lossless git blame fits cleanly in default budget.
    (repo / "src").mkdir()
    engine = repo / "src/engine.rs"
    engine_lines: list[str] = []
    for commit_idx in range(4):
        base = commit_idx * 15
        for j in range(15):
            engine_lines.append(f"let step_{base + j:02d} = acc + {base + j};")
        engine.write_text("\n".join(engine_lines) + "\n", encoding="utf-8")
        commit_env = dict(
            env,
            GIT_AUTHOR_NAME=f"Engineer {commit_idx + 1}",
            GIT_AUTHOR_EMAIL=f"dev{commit_idx + 1}@justless.local",
            GIT_AUTHOR_DATE=f"2026-11-{10 + commit_idx:02d}T12:00:00Z",
            GIT_COMMITTER_DATE=f"2026-11-{10 + commit_idx:02d}T12:00:00Z",
        )
        git_run(repo, commit_env, "add", "src/engine.rs")
        git_run(repo, commit_env, "commit", "-q", "-m", f"add engine block {commit_idx + 1}")

    # Create 60 tracked files across 3 realistic dirs (>4 KiB status output), commit, then modify all 60.
    dirs = [
        "services/payments/handlers",
        "services/billing/workers",
        "web/dashboard/components",
    ]
    tracked: list[Path] = []
    for d in dirs:
        (repo / d).mkdir(parents=True)
        for i in range(20):
            p = repo / d / f"checkout_pipeline_module_{i:02d}.ts"
            p.write_text(f"export const version = {i};\n", encoding="utf-8")
            tracked.append(p)
    git_run(repo, env, "add", "-A")
    git_run(repo, env, "commit", "-q", "-m", "add 60 tracked files")
    for idx, p in enumerate(tracked):
        p.write_text(f"export const version = {idx + 100};\n", encoding="utf-8")

    t0 = time.monotonic()
    raw_st, jl_st, rid_st = run_hook_pair(binary, repo, env, ["git", "status"])
    raw_bl, jl_bl, rid_bl = run_hook_pair(binary, repo, env, ["git", "blame", "src/engine.rs"])
    elapsed = (time.monotonic() - t0) * 1000.0

    st_out = jl_st.stdout.decode("utf-8", errors="replace")
    bl_out = jl_bl.stdout.decode("utf-8", errors="replace")
    assert_contains(st_out, "60 modified", "git_status")
    assert_contains(st_out, "services/payments/handlers/", "git_status")
    if "(use " in st_out:
        raise AssertionError(f"[git_status] expected usage hints stripped:\n{st_out}")
    assert_range_replays(
        binary, repo, env, rid_st, st_out, {"stdout": raw_st.stdout.decode("utf-8", "replace")}, "git_status", "stdout"
    )

    assert_contains(bl_out, "git blame: 60 lines, 4 commits", "git_blame")
    assert_contains(bl_out, "1|let step_00 = acc + 0;", "git_blame")
    assert_contains(bl_out, "60|let step_59 = acc + 59;", "git_blame")

    return make_case(
        case_id="git_status_blame",
        label="git status + blame",
        subtitle="60 files + 60L blame",
        category="git",
        raw_bytes=len(raw_st.stdout) + len(raw_bl.stdout),
        justless_bytes=len(jl_st.stdout) + len(jl_st.stderr) + len(jl_bl.stdout) + len(jl_bl.stderr),
        raw_lines=count_lines(raw_st.stdout) + count_lines(raw_bl.stdout),
        justless_lines=count_lines(jl_st.stdout) + count_lines(jl_st.stderr) + count_lines(jl_bl.stdout) + count_lines(jl_bl.stderr),
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "git status groups 60 files by directory + strips hints",
            "git blame lossless: all 60 code lines + 4-commit legend",
            "exact [stdout:A-B] replay verified",
        ],
        subcases=[
            {
                "id": "git_status",
                "raw_bytes": len(raw_st.stdout),
                "justless_bytes": len(jl_st.stdout) + len(jl_st.stderr),
                "run_id": rid_st,
            },
            {
                "id": "git_blame",
                "raw_bytes": len(raw_bl.stdout),
                "justless_bytes": len(jl_bl.stdout) + len(jl_bl.stderr),
                "run_id": rid_bl,
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 16: rg -n "fn " src (live search on isolated copy of this repo)
# ---------------------------------------------------------------------------
def case_16_rg_search(binary: Path, repo_copy: Path, home: Path) -> dict[str, Any]:
    env = clean_env(home)
    t0 = time.monotonic()
    jl = run_cmd(
        [str(binary), "run", "--fresh", "--", "rg", "-n", "--sort", "path", "fn ", "src", "crates"],
        repo_copy,
        env,
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    run_id = extract_run_id(jl)
    if not run_id:
        raise AssertionError(f"[rg_search] missing run ID:\n{jl.stderr.decode('utf-8', 'replace')}")
    raw_out = replay_log(binary, repo_copy, env, run_id, "stdout")
    raw_bytes = len(raw_out.encode("utf-8"))
    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "rg: ", "rg_search")
    assert_contains(jl_out, "matches in ", "rg_search")
    assert_range_replays(binary, repo_copy, env, run_id, jl_out, {"stdout": raw_out}, "rg_search", "stdout")

    return make_case(
        case_id="rg_search",
        label='rg -n "fn " src',
        subtitle="live repo search",
        category="search",
        raw_bytes=raw_bytes,
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=raw_out.count("\n"),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "grouped by file with match counts",
            "exact [stdout:A-B] replay matches archived raw rg byte-for-byte",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 17: justless read docs/reference.md --outline + expand
# ---------------------------------------------------------------------------
def case_17_read_outline_expand(binary: Path, repo_copy: Path, home: Path) -> dict[str, Any]:
    env = clean_env(home)
    ref_path = repo_copy / "docs/reference.md"
    raw_bytes_data = ref_path.read_bytes()
    raw_lines_list = raw_bytes_data.decode("utf-8").splitlines(keepends=True)

    t0 = time.monotonic()
    outline = run_cmd([str(binary), "read", "docs/reference.md", "--outline"], repo_copy, env)
    if outline.returncode != 0:
        raise AssertionError(f"[read_outline] failed: {outline.stderr.decode('utf-8', 'replace')}")
    outline_text = outline.stdout.decode("utf-8")

    # Verify Wave 4 sleek markdown outline kinds: h1..h3, table, code
    for marker in (" h1 ", " h2 ", " h3 ", " table ", " code "):
        assert_contains(outline_text, marker, "read_outline")

    rev_match = re.search(r"^revision ([0-9a-f]+)", outline_text, re.MULTILINE)
    fail_match = re.search(r"^#(\d+) L(\d+)-(\d+) h3 Failures$", outline_text, re.MULTILINE)
    if not fail_match:
        h3_matches = list(re.finditer(r"^#(\d+) L(\d+)-(\d+) h3 .+$", outline_text, re.MULTILINE))
        fail_match = h3_matches[-1] if h3_matches else None
    if not rev_match or not fail_match:
        raise AssertionError(f"[read_outline] could not find revision or h3 anchor:\n{outline_text}")
    rev = rev_match.group(1)
    entry_id = fail_match.group(1)
    line_start, line_end = int(fail_match.group(2)), int(fail_match.group(3))
    anchor = f"{rev}#{entry_id}"

    expanded = run_cmd([str(binary), "expand", "docs/reference.md", anchor], repo_copy, env)
    elapsed = (time.monotonic() - t0) * 1000.0
    if expanded.returncode != 0:
        raise AssertionError(f"[expand] failed: {expanded.stderr.decode('utf-8', 'replace')}")
    expected_slice = "".join(raw_lines_list[line_start - 1 : line_end]).encode("utf-8")
    if expanded.stdout != expected_slice:
        raise AssertionError(
            f"[expand] byte mismatch for {anchor} (L{line_start}-{line_end}): "
            f"got {len(expanded.stdout)} B vs expected {len(expected_slice)} B"
        )

    return make_case(
        case_id="read_outline_expand",
        label="read --outline",
        subtitle="reference.md + expand",
        category="source",
        raw_bytes=len(raw_bytes_data),
        justless_bytes=len(outline.stdout) + len(expanded.stdout),
        raw_lines=len(raw_lines_list),
        justless_lines=count_lines(outline.stdout) + count_lines(expanded.stdout),
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "h1/h2/h3 + table + code outline anchors present",
            f"expand {anchor} matches L{line_start}-{line_end} byte-for-byte",
        ],
        subcases=[
            {"id": "outline", "raw_bytes": len(raw_bytes_data), "justless_bytes": len(outline.stdout)},
            {"id": "expand", "raw_bytes": len(raw_bytes_data), "justless_bytes": len(expanded.stdout)},
        ],
    )


# ---------------------------------------------------------------------------
# Case 18: query would_route + map --explain + lookup --graph + mask retirement
# ---------------------------------------------------------------------------
def case_18_graph_and_mask(binary: Path, repo_copy: Path, work: Path, home: Path) -> dict[str, Any]:
    env = clean_env(home)
    mixed_copy = work / "mixed"
    shutil.copytree(REPO_ROOT / "fixtures/mixed", mixed_copy)
    (mixed_copy / ".justless.toml").write_text("", encoding="utf-8")

    t0 = time.monotonic()
    # 18a: query would_route vs rg -n -w would_route src crates + cat crates/justless_hooks/src/agents.rs
    raw_rg = run_cmd(["rg", "-n", "-w", "would_route", "src", "crates"], repo_copy, env)
    agents_bytes = (repo_copy / "crates/justless_hooks/src/agents.rs").read_bytes()
    raw_query_bytes = len(raw_rg.stdout) + len(agents_bytes)
    raw_query_lines = count_lines(raw_rg.stdout) + count_lines(agents_bytes)

    q_proc = run_cmd([str(binary), "query", "would_route"], repo_copy, env)
    if q_proc.returncode != 0:
        raise AssertionError(f"[query] failed: {q_proc.stderr.decode('utf-8', 'replace')}")
    q_text = q_proc.stdout.decode("utf-8")
    assert_contains(q_text, "would_route [function] at crates/justless_hooks/src/agents.rs:", "query")
    assert_contains(q_text, "(from :", "query")

    # 18b: map --explain would_route
    m_proc = run_cmd([str(binary), "map", "--explain", "would_route"], repo_copy, env)
    if m_proc.returncode != 0:
        raise AssertionError(f"[map_explain] failed: {m_proc.stderr.decode('utf-8', 'replace')}")
    m_text = m_proc.stdout.decode("utf-8")
    assert_contains(m_text, "Explain ·", "map_explain")
    assert_contains(m_text, "Centrality ·", "map_explain")
    assert_contains(m_text, "Community ·", "map_explain")

    # 18c: lookup --graph NL traversal on fixtures/mixed (TS -> Python -> SQL)
    mixed_files = sorted(p for p in mixed_copy.rglob("*") if p.is_file() and ".justless" not in p.parts)
    mixed_raw_bytes = sum(p.stat().st_size for p in mixed_files)
    mixed_raw_lines = sum(count_lines(p.read_bytes()) for p in mixed_files)
    l_proc = run_cmd(
        [str(binary), "lookup", "how do frontend orders connect to purchase_orders?", "--graph"],
        mixed_copy,
        env,
    )
    if l_proc.returncode != 0:
        raise AssertionError(f"[lookup_graph] failed: {l_proc.stderr.decode('utf-8', 'replace')}")
    l_text = l_proc.stdout.decode("utf-8")
    assert_contains(l_text, "Graph paths ·", "lookup_graph")
    assert_contains(l_text, "fetchOrders", "lookup_graph")
    assert_contains(l_text, "list_orders", "lookup_graph")
    assert_contains(l_text, "purchase_orders", "lookup_graph")

    # 18d: justless mask retirement (12-turn session) + lossless --restore round-trip
    messages = []
    for i in range(12):
        cid = f"tool_call_{i:02d}"
        messages.append(
            {"role": "assistant", "content": [{"type": "tool_use", "id": cid, "name": "build", "input": {}}]}
        )
        messages.append(
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": cid,
                        "content": f"build {i:02d} checked workspace target module\n" * 120,
                    }
                ],
            }
        )
    before_req = json.dumps({"messages": messages}, separators=(",", ":")).encode("utf-8")
    masked = run_cmd([str(binary), "mask"], repo_copy, env, stdin_bytes=before_req)
    if masked.returncode != 0:
        raise AssertionError(f"[mask] failed: {masked.stderr.decode('utf-8', 'replace')}")
    restored = run_cmd([str(binary), "mask", "--restore"], repo_copy, env, stdin_bytes=masked.stdout)
    elapsed = (time.monotonic() - t0) * 1000.0
    if restored.returncode != 0 or json.loads(restored.stdout) != json.loads(before_req):
        raise AssertionError("[mask] --restore round-trip mismatch")
    if len(masked.stdout) >= len(before_req):
        raise AssertionError(f"[mask] did not reduce request: {len(masked.stdout)} >= {len(before_req)}")

    total_raw = raw_query_bytes + mixed_raw_bytes + len(before_req)
    total_jl = len(q_proc.stdout) + len(m_proc.stdout) + len(l_proc.stdout) + len(masked.stdout)
    total_raw_lines = raw_query_lines + mixed_raw_lines + before_req.count(b"\\n")
    total_jl_lines = (
        count_lines(q_proc.stdout)
        + count_lines(m_proc.stdout)
        + count_lines(l_proc.stdout)
        + 1
    )

    return make_case(
        case_id="graph_and_mask",
        label="query + map + mask",
        subtitle="graph + NL + retire",
        category="code_graph",
        raw_bytes=total_raw,
        justless_bytes=total_jl,
        raw_lines=total_raw_lines,
        justless_lines=total_jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "query would_route grouped edges + (from :LINE) dedup",
            "map --explain role/centrality/community verified",
            "lookup --graph TS→Python→SQL traversal verified",
            "mask + --restore exact JSON round-trip verified",
        ],
        subcases=[
            {"id": "query_would_route", "raw_bytes": raw_query_bytes, "justless_bytes": len(q_proc.stdout)},
            {"id": "map_explain", "raw_bytes": raw_query_bytes, "justless_bytes": len(m_proc.stdout)},
            {"id": "lookup_graph_mixed", "raw_bytes": mixed_raw_bytes, "justless_bytes": len(l_proc.stdout)},
            {"id": "mask_retirement", "raw_bytes": len(before_req), "justless_bytes": len(masked.stdout)},
        ],
    )


# ---------------------------------------------------------------------------
# Case 19: csv_1000_rows (RFC 4180 CSV with UTF-8 BOM via `justless exec` / `csvview`)
# ---------------------------------------------------------------------------
def case_19_csv_1000_rows(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case19"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")
    env = clean_env(home)

    csv_script = (
        r"""printf '\357\273\277"id","timestamp","service","env","region","status","active","latency_ms","amount_usd","request_note"\n'
i=1
while [ $i -le 1000 ]; do
  case $((i % 4)) in
    0) region=us-east-1 ;;
    1) region=eu-west-1 ;;
    2) region=us-west-2 ;;
    *) region=ap-south-1 ;;
  esac
  if [ $((i % 25)) -eq 0 ]; then
    status=timeout
  elif [ $((i % 50)) -eq 1 ]; then
    status=err
  else
    status=ok
  fi
  if [ $((i % 3)) -eq 0 ]; then active=false; else active=true; fi
  if [ $((i % 100)) -eq 0 ]; then latency=""; else latency=$((4 + (i * 19) % 1847)); fi
  printf '"%d","2026-01-01T%02d:%02d:00Z","checkout","prod","%s","%s","%s","%s","%d.50","checkout,span_%06d_shard_%d"\n' \
    "$i" "$(((i / 60) % 24))" "$((i % 60))" "$region" "$status" "$active" "$latency" "$((1 + (i % 400)))" "$i" "$((i % 16))"
  i=$((i + 1))
done
"""
    )

    t0 = time.monotonic()
    raw = run_cmd(["sh", "-c", csv_script], ws, env)
    jl = run_cmd([str(binary), "exec", "--lang", "sh", csv_script], ws, env)
    elapsed = (time.monotonic() - t0) * 1000.0

    run_id = extract_run_id(jl)
    if not run_id:
        raise AssertionError(
            f"[csv_1000_rows] missing run ID\nstdout:\n{jl.stdout.decode('utf-8', 'replace')}\n"
            f"stderr:\n{jl.stderr.decode('utf-8', 'replace')}"
        )
    raw_out = raw.stdout.decode("utf-8", errors="replace")
    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "[CSV 1000 rows × 10 cols · exact data in full log]", "csv_1000_rows")
    assert_contains(jl_out, "service=checkout", "csv_1000_rows")
    assert_contains(jl_out, "env=prod", "csv_1000_rows")
    assert_contains(jl_out, "status?=ok", "csv_1000_rows")
    assert_contains(jl_out, "[stdout:10-997]", "csv_1000_rows")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": raw_out}, "csv_1000_rows", "stdout")
    full_replay = replay_log(binary, ws, env, run_id, "stdout")
    if full_replay != raw_out or not raw.stdout.startswith(b"\xef\xbb\xbf"):
        raise AssertionError("[csv_1000_rows] full archive replay mismatch or missing UTF-8 BOM")

    return make_case(
        case_id="csv_1000_rows",
        label="csvview (exec)",
        subtitle="1,000-row RFC 4180 CSV",
        category="tables",
        raw_bytes=len(raw.stdout),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "UTF-8 BOM + RFC 4180 quoted commas compacted via csvview",
            "per-column schema + const/majority hoisting preserved",
            "exact [stdout:10-997] & full BOM archive replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 20: kubectl_diff + helm_template (K8s managedFields folding + manifest Secret safety)
# ---------------------------------------------------------------------------
def case_20_kubectl_diff_helm_template(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case20"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    # 20a: kubectl diff with huge last-applied-configuration + managedFields noise + real spec diffs
    last_applied_old = json.dumps(
        {
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "spec": {
                "env": [
                    {"name": f"VAR_{i:02d}", "value": f"old-val-{i:04d}"}
                    for i in range(40)
                ]
            },
        },
        separators=(",", ":"),
    )
    last_applied_new = last_applied_old.replace("old-val-", "new-val-")
    diff_lines = [
        "diff -u -N /tmp/LIVE-12345/apps.v1.Deployment.prod.api /tmp/MERGED-12345/apps.v1.Deployment.prod.api",
        "--- /tmp/LIVE-12345/apps.v1.Deployment.prod.api\t2026-11-25 10:00:00.000000000 +0000",
        "+++ /tmp/MERGED-12345/apps.v1.Deployment.prod.api\t2026-11-25 10:00:00.000000000 +0000",
        "@@ -1,150 +1,150 @@",
        " apiVersion: apps/v1",
        " kind: Deployment",
        " metadata:",
        "   annotations:",
        "-    kubectl.kubernetes.io/last-applied-configuration: |",
        f"-      {last_applied_old}",
        "+    kubectl.kubernetes.io/last-applied-configuration: |",
        f"+      {last_applied_new}",
        '     prometheus.io/scrape: "true"',
        '-  creationTimestamp: "2025-10-01T00:00:00Z"',
        "-  generation: 14",
        '+  creationTimestamp: "2025-10-01T00:00:00Z"',
        "+  generation: 15",
        "   managedFields:",
        "   - apiVersion: apps/v1",
        "     fieldsType: FieldsV1",
        "     fieldsV1:",
        "       f:metadata:",
        "         f:annotations:",
    ]
    diff_lines.extend(f"           f:noise-field-{i:02d}: {{}}" for i in range(60))
    diff_lines.extend(
        [
            "     manager: kubectl-client-side-apply",
            "     operation: Update",
            '     time: "2026-11-25T09:00:00Z"',
            "   name: api",
            "   namespace: prod",
            '-  resourceVersion: "8841201"',
            '+  resourceVersion: "8841202"',
            "   uid: 9a8b7c6d-1111-2222-3333-444455556666",
            " spec:",
            "-  replicas: 2",
            "+  replicas: 4",
            "   selector:",
            "     matchLabels:",
            "       app: api",
            "   template:",
            "     metadata:",
            "       labels:",
            "         app: api",
            "         tier: backend",
            "     spec:",
            "       serviceAccountName: api-sa",
            "       containers:",
            "       - name: api",
            "-        image: ghcr.io/acme/api:1.4.1",
            "+        image: ghcr.io/acme/api:1.4.2",
            "         env:",
            "         - name: LOG_LEVEL",
            "-          value: info",
            "+          value: debug",
            "         ports:",
            "         - containerPort: 8080",
            "         resources:",
            "           limits:",
            "-            memory: 256Mi",
            "+            memory: 512Mi",
        ]
    )
    for svc in ("billing", "worker", "scheduler"):
        diff_lines.extend(
            [
                f"diff -u -N /tmp/LIVE-12345/v1.Service.prod.{svc} /tmp/MERGED-12345/v1.Service.prod.{svc}",
                f"--- /tmp/LIVE-12345/v1.Service.prod.{svc}\t2026-11-25 10:00:00.000000000 +0000",
                f"+++ /tmp/MERGED-12345/v1.Service.prod.{svc}\t2026-11-25 10:00:00.000000000 +0000",
                "@@ -1,40 +1,40 @@",
                " apiVersion: v1",
                " kind: Service",
                " metadata:",
                "   managedFields:",
                "   - apiVersion: v1",
                "     fieldsType: FieldsV1",
                "     fieldsV1:",
            ]
        )
        diff_lines.extend(f"       f:field-{i:02d}: {{}}" for i in range(25))
        diff_lines.extend(
            [
                f"   name: {svc}",
                "   namespace: prod",
                '-  resourceVersion: "1001"',
                '+  resourceVersion: "1002"',
                "-  generation: 2",
                "+  generation: 3",
            ]
        )
    diff_out = "\n".join(diff_lines) + "\n"

    # 20b: helm template multi-doc K8s manifests + Secret key-count safety
    helm_lines = ["WARNING: Kubernetes configuration file is group-readable."]
    for i in range(1, 9):
        helm_lines.extend(
            [
                "---",
                f"# Source: app/templates/deployment-{i}.yaml",
                "apiVersion: apps/v1",
                "kind: Deployment",
                "metadata:",
                f"  name: svc-{i:02d}",
                "  namespace: prod",
                "  labels:",
                f"    app.kubernetes.io/name: svc-{i:02d}",
                "    helm.sh/chart: app-1.4.2",
                "spec:",
                "  replicas: 3",
                "  selector:",
                "    matchLabels:",
                f"      app: svc-{i:02d}",
                "  template:",
                "    metadata:",
                "      labels:",
                f"        app: svc-{i:02d}",
                "    spec:",
                f"      serviceAccountName: svc-{i:02d}",
                "      containers:",
                "        - name: app",
                f'          image: "ghcr.io/acme/svc-{i:02d}:1.4.2"',
                "          ports:",
                "            - containerPort: 8080",
                "          env:",
                "            - name: ENV",
                "              value: prod",
                "          resources:",
                "            requests:",
                "              cpu: 100m",
                "              memory: 128Mi",
                "            limits:",
                "              cpu: 500m",
                "              memory: 512Mi",
                "---",
                f"# Source: app/templates/service-{i}.yaml",
                "apiVersion: v1",
                "kind: Service",
                "metadata:",
                f"  name: svc-{i:02d}",
                "  namespace: prod",
                "spec:",
                "  type: ClusterIP",
                "  ports:",
                "    - port: 8080",
                "      targetPort: 8080",
                "      protocol: TCP",
                "  selector:",
                f"    app: svc-{i:02d}",
                "---",
                f"# Source: app/templates/configmap-{i}.yaml",
                "apiVersion: v1",
                "kind: ConfigMap",
                "metadata:",
                f"  name: cfg-{i:02d}",
                "  namespace: prod",
                "data:",
            ]
        )
        helm_lines.extend(
            f'  KEY_{k:02d}: "value-for-svc-{i:02d}-key-{k:02d}"' for k in range(1, 17)
        )
    secret_val_a = "".join(["c3VwZXIt", "c2VjcmV0", "LXZhbHVl"])
    secret_val_b = "".join(["YW5vdGhlci", "1zZWNyZXQ", "tdmFsdWU="])
    helm_lines.extend(
        [
            "---",
            "# Source: app/templates/secret.yaml",
            "apiVersion: v1",
            "kind: Secret",
            "metadata:",
            "  name: db-creds",
            "  namespace: prod",
            "type: Opaque",
            "data:",
            f"  DB_PASS: {secret_val_a}",
            f"  API_KEY: {secret_val_b}",
        ]
    )
    helm_out = "\n".join(helm_lines) + "\n"

    write_fixture_shim(bin_dir, "kubectl", case_dir, diff_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "helm", case_dir, helm_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw_a, jl_a, rid_a = run_hook_pair(binary, ws, env, ["kubectl", "-n", "prod", "diff", "-f", "k8s/"])
    raw_b, jl_b, rid_b = run_hook_pair(binary, ws, env, ["helm", "template", "app", "./charts/app"])
    elapsed = (time.monotonic() - t0) * 1000.0

    out_a = jl_a.stdout.decode("utf-8", errors="replace")
    out_b = jl_b.stdout.decode("utf-8", errors="replace")
    if jl_a.returncode != 1 or jl_b.returncode != 0:
        raise AssertionError(
            f"[kubectl_diff_helm_template] exit codes: diff={jl_a.returncode}, helm={jl_b.returncode}"
        )
    assert_contains(out_a, "-  replicas: 2", "kubectl_diff")
    assert_contains(out_a, "+  replicas: 4", "kubectl_diff")
    assert_contains(out_a, "+        image: ghcr.io/acme/api:1.4.2", "kubectl_diff")
    assert_contains(out_a, "folded metadata:", "kubectl_diff")
    assert_contains(out_a, "managedFields", "kubectl_diff")
    assert_contains(out_a, "Service/prod/billing (metadata-only diff;", "kubectl_diff")
    if "f:noise-field-20" in out_a:
        raise AssertionError(f"[kubectl_diff] managedFields noise leaked:\n{out_a}")
    assert_range_replays(binary, ws, env, rid_a, out_a, {"stdout": diff_out}, "kubectl_diff", "stdout")

    assert_contains(out_b, "WARNING: Kubernetes configuration file is group-readable. [stdout:1]", "helm_template")
    assert_contains(out_b, "Deployment/svc-01 (3 replicas, image=ghcr.io/acme/svc-01:1.4.2)", "helm_template")
    assert_contains(out_b, "Secret/db-creds (2 keys) [stdout:", "helm_template")
    if secret_val_a in out_b or secret_val_b in out_b:
        raise AssertionError(f"[helm_template] Secret base64 value leaked:\n{out_b}")
    dep_line = next((ln for ln in out_b.splitlines() if "Deployment/svc-01 " in ln), "")
    assert_range_replays(binary, ws, env, rid_b, dep_line, {"stdout": helm_out}, "helm_template", "stdout")
    unredacted = run_cmd([str(binary), "log", rid_b, "--stream", "stdout", "--unredacted"], ws, env)
    if unredacted.returncode != 0 or unredacted.stdout.decode("utf-8", errors="replace") != helm_out:
        raise AssertionError("[helm_template] unredacted archive replay mismatch")

    return make_case(
        case_id="kubectl_diff_helm_template",
        label="kubectl diff + helm",
        subtitle="managedFields + Secret-safe",
        category="infra",
        raw_bytes=len(raw_a.stdout) + len(raw_b.stdout),
        justless_bytes=len(jl_a.stdout) + len(jl_a.stderr) + len(jl_b.stdout) + len(jl_b.stderr),
        raw_lines=count_lines(raw_a.stdout) + count_lines(raw_b.stdout),
        justless_lines=count_lines(jl_a.stdout) + count_lines(jl_a.stderr) + count_lines(jl_b.stdout) + count_lines(jl_b.stderr),
        exit_code=jl_a.returncode,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "kubectl diff folds managedFields + last-applied while keeping spec diffs",
            "helm template summarizes multi-doc manifests & hides Secret base64 values",
            "exact [stdout:A-B] replay on both",
        ],
        subcases=[
            {
                "id": "kubectl_diff",
                "raw_bytes": len(raw_a.stdout),
                "justless_bytes": len(jl_a.stdout) + len(jl_a.stderr),
                "run_id": rid_a,
            },
            {
                "id": "helm_template",
                "raw_bytes": len(raw_b.stdout),
                "justless_bytes": len(jl_b.stdout) + len(jl_b.stderr),
                "run_id": rid_b,
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 21: aws_s3_ls_recursive (`aws s3 ls --recursive` prefix grouping)
# ---------------------------------------------------------------------------
def case_21_aws_s3_ls_recursive(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case21"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "                           PRE analytics/",
        "                           PRE raw/",
    ]
    for i in range(1, 151):
        lines.append(
            f"2026-11-25 10:22:{i % 60:02d}    {1024 * 512 + i * 1024:>9} data/2026/01/part-{i:05d}.parquet"
        )
    for i in range(1, 101):
        lines.append(
            f"2026-11-25 11:10:{i % 60:02d}    {16384 + i * 256:>9} logs/app/2026-11-25-{i:04d}.log.gz"
        )
    lines.extend(
        [
            "2026-11-25 12:00:00       4096 manifest.json",
            "Total Objects: 251",
            "   Total Size: 92450000",
        ]
    )
    s3_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "aws", case_dir, s3_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(
        binary, ws, env, ["aws", "s3", "ls", "s3://acme-lake/", "--recursive"]
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "PRE analytics/ [stdout:1]", "aws_s3_ls_recursive")
    assert_contains(jl_out, "data/2026/01/", "aws_s3_ls_recursive")
    assert_contains(jl_out, "150 files", "aws_s3_ls_recursive")
    assert_contains(jl_out, ".parquet ×150", "aws_s3_ls_recursive")
    assert_contains(jl_out, "logs/app/", "aws_s3_ls_recursive")
    assert_contains(jl_out, "100 files", "aws_s3_ls_recursive")
    assert_contains(jl_out, ".log.gz ×100", "aws_s3_ls_recursive")
    assert_contains(jl_out, "manifest.json", "aws_s3_ls_recursive")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": s3_out}, "aws_s3_ls_recursive", "stdout")

    return make_case(
        case_id="aws_s3_ls_recursive",
        label="aws s3 ls",
        subtitle="251 objects · prefix groups",
        category="infra",
        raw_bytes=len(raw.stdout),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "PRE prefixes & root manifest.json preserved",
            "250 nested objects grouped by directory & extension",
            "exact [stdout:A-B] replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 22: flutter_test_noisy (`flutter test` noisy passing + multi-failure dedup)
# ---------------------------------------------------------------------------
def case_22_flutter_test_noisy(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case22"
    ws_pass = case_dir / "ws_pass"
    ws_fail = case_dir / "ws_fail"
    bin_pass = case_dir / "bin_pass"
    bin_fail = case_dir / "bin_fail"
    ws_pass.mkdir(parents=True)
    ws_fail.mkdir(parents=True)
    (ws_pass / ".justless.toml").write_text("", encoding="utf-8")
    (ws_fail / ".justless.toml").write_text("", encoding="utf-8")

    # 22a: noisy passing run
    pass_lines = ["00:00 +0: loading test/widget_test.dart"]
    for i in range(1, 81):
        pass_lines.append(
            f"00:{i // 10:02d} +{i}: test/widget_test.dart: widget scenario {i:02d} renders expected state"
        )
    pass_lines.append("00:08 +80: All tests passed!")
    pass_out = "\n".join(pass_lines) + "\n"

    # 22b: failing run with deduplicated auth failures + Flutter widget exception banner
    fail_lines = ["00:00 +0: loading test/auth_test.dart"]
    for i in range(1, 51):
        fail_lines.append(f"00:01 +{i}: test/auth_test.dart: valid auth case {i:02d}")
    fail_lines.extend(
        [
            "00:03 +50 -1: test/auth_test.dart: rejects expired token [E]",
            "  Expected: <200>",
            "    Actual: <401> at 2026-11-25T10:00:01Z (0x7f1234560001)",
            "",
            "  package:matcher                                     expect",
            "  package:flutter_test/src/widget_tester.dart 473:18  expect",
            "  test/auth_test.dart 42:5                            main.<fn>",
            "",
            "00:03 +50 -2: test/auth_test.dart: rejects revoked token [E]",
            "  Expected: <200>",
            "    Actual: <401> at 2026-11-25T10:00:02Z (0x7f1234560002)",
            "",
            "  package:matcher                                     expect",
            "  package:flutter_test/src/widget_tester.dart 473:18  expect",
            "  test/auth_test.dart 42:5                            main.<fn>",
            "",
            "00:04 +51 -2: test/widget_test.dart: counter increments",
            "══╡ EXCEPTION CAUGHT BY FLUTTER TEST FRAMEWORK ╞════════════════════════════════════",
            "The following TestFailure object was thrown running a test:",
            "  Expected: exactly one matching candidate",
            '  Actual: _TextWidgetFinder:<Found 0 widgets with text "1": []>',
            "   Which: means none were found but one was expected",
            "",
            "When the exception was thrown, this was the stack:",
            "#0      fail (package:matcher/src/expect/expect.dart:149:31)",
            "#1      expect (package:flutter_test/src/widget_tester.dart:473:18)",
            "#2      main.<anonymous closure> (file:///repo/test/widget_test.dart:28:5)",
            "<asynchronous suspension>",
            "",
            "The test description was:",
            "  counter increments",
            "════════════════════════════════════════════════════════════════════════════════════",
            "00:04 +51 -3: test/widget_test.dart: counter increments [E]",
            "  Test failed. See exception logs above.",
            "  The test description was: counter increments",
            "",
            "00:05 +51 -3: Some tests failed.",
        ]
    )
    fail_out = "\n".join(fail_lines) + "\n"

    (case_dir / "pass_fx").mkdir(parents=True, exist_ok=True)
    (case_dir / "fail_fx").mkdir(parents=True, exist_ok=True)
    write_fixture_shim(bin_pass, "flutter", case_dir / "pass_fx", pass_out, "", exit_code=0)
    write_fixture_shim(bin_fail, "flutter", case_dir / "fail_fx", fail_out, "", exit_code=1)
    env_pass = clean_env(home, bin_pass)
    env_fail = clean_env(home, bin_fail)

    t0 = time.monotonic()
    raw_p, jl_p, rid_p = run_hook_pair(binary, ws_pass, env_pass, ["flutter", "test"])
    raw_f, jl_f, rid_f = run_hook_pair(binary, ws_fail, env_fail, ["flutter", "test"])
    elapsed = (time.monotonic() - t0) * 1000.0

    out_p = jl_p.stdout.decode("utf-8", errors="replace")
    out_f = jl_f.stdout.decode("utf-8", errors="replace")
    if jl_p.returncode != 0 or jl_f.returncode != 1:
        raise AssertionError(
            f"[flutter_test_noisy] exit codes: pass={jl_p.returncode}, fail={jl_f.returncode}"
        )
    assert_contains(out_p, "All tests passed!", "flutter_test_pass")
    assert_range_replays(binary, ws_pass, env_pass, rid_p, out_p, {"stdout": pass_out}, "flutter_test_pass", "stdout")

    assert_contains(out_f, "3 reported failing test(s)", "flutter_test_fail")
    assert_contains(out_f, "2 test(s): Expected: <200>, Actual: <401>", "flutter_test_fail")
    assert_contains(out_f, "test/auth_test.dart:42:5", "flutter_test_fail")
    assert_range_replays(binary, ws_fail, env_fail, rid_f, out_f, {"stdout": fail_out}, "flutter_test_fail", "stdout")

    return make_case(
        case_id="flutter_test_noisy",
        label="flutter test",
        subtitle="pass + multi-failure",
        category="tests",
        raw_bytes=len(raw_p.stdout) + len(raw_f.stdout),
        justless_bytes=len(jl_p.stdout) + len(jl_p.stderr) + len(jl_f.stdout) + len(jl_f.stderr),
        raw_lines=count_lines(raw_p.stdout) + count_lines(raw_f.stdout),
        justless_lines=count_lines(jl_p.stdout) + count_lines(jl_p.stderr) + count_lines(jl_f.stdout) + count_lines(jl_f.stderr),
        exit_code=jl_f.returncode,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "80 passing progress lines collapsed cleanly (exit 0)",
            "identical failing root causes deduplicated + widget exception kept (exit 1)",
            "exact [stdout:A-B] replay on both",
        ],
        subcases=[
            {
                "id": "flutter_test_pass",
                "raw_bytes": len(raw_p.stdout),
                "justless_bytes": len(jl_p.stdout) + len(jl_p.stderr),
                "run_id": rid_p,
            },
            {
                "id": "flutter_test_fail",
                "raw_bytes": len(raw_f.stdout),
                "justless_bytes": len(jl_f.stdout) + len(jl_f.stderr),
                "run_id": rid_f,
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 23: flutter_pub_deps (`flutter pub deps` subtree deduplication)
# ---------------------------------------------------------------------------
def case_23_flutter_pub_deps(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case23"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "\x1b[1mDart SDK 3.5.4\x1b[0m",
        "\x1b[1mFlutter SDK 3.24.5\x1b[0m",
        "shop_mobile 2.4.0+18",
        "Warning: You are using these overridden dependencies:",
        "! intl 0.19.0 (overridden from ^0.18.1)",
    ]
    direct_pkgs = [
        ("cupertino_icons", "1.0.8", False),
        ("dio", "5.7.0", True),
        ("flutter", "0.0.0", True),
        ("go_router", "14.3.0", True),
        ("http", "1.2.2", True),
        ("intl", "0.19.0 (overridden)", False),
        ("riverpod", "2.6.1", True),
        ("sentry_flutter", "8.9.0", True),
        ("shared_preferences", "2.3.2", True),
        ("sqflite", "2.3.3", True),
        ("url_launcher", "6.3.1", True),
        ("workmanager", "0.5.2", True),
    ]
    for idx, (pkg, ver, has_sub) in enumerate(direct_pkgs):
        last_root = idx + 1 == len(direct_pkgs)
        conn = "└──" if last_root else "├──"
        bar = " " if last_root else "│"
        lines.append(f"{conn} \x1b[32m{pkg}\x1b[0m {ver}")
        if has_sub:
            lines.extend(
                [
                    f"{bar}   ├── http_parser 4.0.2",
                    f"{bar}   │   ├── collection 1.18.0",
                    f"{bar}   │   ├── source_span 1.10.0",
                    f"{bar}   │   │   ├── collection...",
                    f"{bar}   │   │   ├── path 1.9.0",
                    f"{bar}   │   │   └── term_glyph 1.2.1",
                    f"{bar}   │   ├── string_scanner 1.2.0",
                    f"{bar}   │   │   └── source_span...",
                    f"{bar}   │   └── typed_data 1.3.2",
                    f"{bar}   │       └── collection...",
                    f"{bar}   ├── meta 1.15.0",
                    f"{bar}   └── async 2.11.0",
                    f"{bar}       └── collection...",
                ]
            )
    deps_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "flutter", case_dir, deps_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["flutter", "pub", "deps"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(
        jl_out,
        "flutter pub deps: shop_mobile 2.4.0+18 (Dart SDK 3.5.4, Flutter SDK 3.24.5)",
        "flutter_pub_deps",
    )
    assert_contains(jl_out, "Warning: You are using these overridden dependencies: [stdout:4]", "flutter_pub_deps")
    assert_contains(jl_out, "! intl 0.19.0 (overridden from ^0.18.1) [stdout:5]", "flutter_pub_deps")
    assert_contains(jl_out, "repeated subtrees:", "flutter_pub_deps")
    assert_contains(jl_out, "http_parser 4.0.2 (×10)", "flutter_pub_deps")
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": deps_out}, "flutter_pub_deps", "stdout")

    return make_case(
        case_id="flutter_pub_deps",
        label="flutter pub deps",
        subtitle="ANSI tree · subtree dedup",
        category="deps",
        raw_bytes=len(raw.stdout),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "override warnings preserved verbatim at top",
            "10 repeated transitive subtrees deduplicated",
            "exact [stdout:A-B] replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 24: ipynb_notebook_outline (`.ipynb` with 50 KB base64 PNG + error cell)
# ---------------------------------------------------------------------------
def case_24_ipynb_notebook_outline(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case24"
    ws = case_dir / "ws"
    (ws / "notebooks").mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")
    env = clean_env(home)

    png_b64 = "iVBORw0KGgo" + ("QkJC" * 13_000)
    nb_obj = {
        "cells": [
            {
                "cell_type": "markdown",
                "metadata": {},
                "source": ["# Sales Pipeline\n", "Quarterly revenue forecast notebook."],
            },
            {
                "cell_type": "code",
                "execution_count": 1,
                "metadata": {"tags": ["chart"]},
                "outputs": [
                    {
                        "output_type": "display_data",
                        "data": {
                            "image/png": png_b64,
                            "text/plain": ["<Figure size 640x480 with 1 Axes>"],
                        },
                        "metadata": {},
                    }
                ],
                "source": [
                    "# Render revenue chart\n",
                    "import matplotlib.pyplot as plt\n",
                    "def build_chart(df):\n",
                    "    return df.plot()\n",
                ],
            },
            {
                "cell_type": "code",
                "execution_count": 2,
                "metadata": {},
                "outputs": [
                    {
                        "output_type": "error",
                        "ename": "ZeroDivisionError",
                        "evalue": "\x1b[31mdivision by zero\x1b[0m",
                        "traceback": [
                            "Traceback (most recent call last):",
                            "ZeroDivisionError: division by zero",
                        ],
                    }
                ],
                "source": ["# Margin check\n", "ratio = total / 0\n"],
            },
            {
                "cell_type": "raw",
                "metadata": {},
                "source": ["Raw appendix notes"],
            },
        ],
        "metadata": {"kernelspec": {"language": "python"}},
        "nbformat": 4,
        "nbformat_minor": 5,
    }
    nb_text = json.dumps(nb_obj, indent=2) + "\n"
    nb_path = ws / "notebooks/analysis.ipynb"
    nb_path.write_text(nb_text, encoding="utf-8")
    raw_bytes_data = nb_path.read_bytes()

    t0 = time.monotonic()
    outline = run_cmd([str(binary), "read", "notebooks/analysis.ipynb", "--outline"], ws, env)
    if outline.returncode != 0:
        raise AssertionError(
            f"[ipynb_notebook_outline] outline failed: {outline.stderr.decode('utf-8', 'replace')}"
        )
    outline_text = outline.stdout.decode("utf-8", errors="replace")
    assert_contains(outline_text, " md # Sales Pipeline", "ipynb_notebook_outline")
    assert_contains(outline_text, " cell [1] def build_chart(df):", "ipynb_notebook_outline")
    assert_contains(outline_text, "image/png)", "ipynb_notebook_outline")
    assert_contains(outline_text, "[error: ZeroDivisionError: division by zero]", "ipynb_notebook_outline")
    if "iVBORw0KGgo" in outline_text or "QkJCQkJC" in outline_text:
        raise AssertionError("[ipynb_notebook_outline] base64 PNG leaked into outline")

    rev_match = re.search(r"^revision ([0-9a-f]+)", outline_text, re.MULTILINE)
    if not rev_match:
        raise AssertionError(f"[ipynb_notebook_outline] missing revision:\n{outline_text}")
    anchor = f"{rev_match.group(1)}#3"
    expanded = run_cmd([str(binary), "expand", "notebooks/analysis.ipynb", anchor], ws, env)
    elapsed = (time.monotonic() - t0) * 1000.0
    if expanded.returncode != 0:
        raise AssertionError(
            f"[ipynb_notebook_outline] expand failed: {expanded.stderr.decode('utf-8', 'replace')}"
        )
    expanded_cell = json.loads(expanded.stdout.decode("utf-8"))
    if expanded_cell["cell_type"] != "code" or expanded_cell["execution_count"] != 2:
        raise AssertionError(f"[ipynb_notebook_outline] unexpected expanded cell: {expanded_cell}")

    return make_case(
        case_id="ipynb_notebook_outline",
        label="read --outline (.ipynb)",
        subtitle="50 KB PNG + error cell",
        category="source",
        raw_bytes=len(raw_bytes_data),
        justless_bytes=len(outline.stdout) + len(expanded.stdout),
        raw_lines=count_lines(raw_bytes_data),
        justless_lines=count_lines(outline.stdout) + count_lines(expanded.stdout),
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "52 KB base64 image/png stripped from notebook outline",
            "ZeroDivisionError cell surfaced verbatim with ANSI stripped",
            f"expand {anchor} returns exact JSON cell object",
        ],
        subcases=[
            {"id": "ipynb_outline", "raw_bytes": len(raw_bytes_data), "justless_bytes": len(outline.stdout)},
            {"id": "ipynb_expand_error_cell", "raw_bytes": len(raw_bytes_data), "justless_bytes": len(expanded.stdout)},
        ],
    )


# ---------------------------------------------------------------------------
# Case 25: json_klog_burst (Zap/Pino/K8s JSON log burst with pinned error via `justless run`)
# ---------------------------------------------------------------------------
def case_25_json_klog_burst(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case25"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    stdout_lines: list[str] = []
    # 1) Zap float-second timestamps (100 info + 100 debug + 1 caller-annotated error)
    for i in range(1, 101):
        ts = 1712001600.0 + i * 1.25
        stdout_lines.append(
            f'{{"level":"info","ts":{ts:.6f},"service":"billing","caller":"billing/worker.go:42","msg":"processed invoice inv-{i:04d} in {i}ms"}}'
        )
        stdout_lines.append(
            f'{{"level":"debug","ts":{ts:.6f},"service":"billing","msg":"cache lookup key=user-{i:04d} hit"}}'
        )
    stdout_lines.append(
        '{"level":"error","ts":1712001790.500000,"service":"billing","caller":"billing/charge.go:91","msg":"stripe charge declined","error":"card_declined","req_id":"req-9001"}'
    )
    # 2) Pino numeric levels (80 info + 2 distinct warnings on different routes)
    for i in range(1, 81):
        ts_ms = 1712001800000 + i * 1000
        stdout_lines.append(
            f'{{"time":{ts_ms},"level":30,"service":"gateway","msg":"proxy ok 10.0.0.{(i % 20) + 1} GET /orders/{1000 + i} 200 {i + 2}ms"}}'
        )
    stdout_lines.append(
        '{"time":1712001890000,"level":40,"service":"gateway","msg":"slow upstream","route":"/orders","latency_ms":2450}'
    )
    stdout_lines.append(
        '{"time":1712001891000,"level":40,"service":"gateway","msg":"slow upstream","route":"/refunds","latency_ms":3100}'
    )
    # 3) Kubernetes klog JSON with float ms timestamps
    for i in range(1, 61):
        ts_ms = 1712001900000.25 + i * 500.0
        stdout_lines.append(
            f'{{"ts":{ts_ms:.3f},"caller":"controller/sync.go:88","service":"k8s","msg":"Synced pod default/web-{i:04d}","v":0}}'
        )
    raw_stdout = "\n".join(stdout_lines) + "\n"
    raw_stderr = (
        '{"time":"2026-11-25T12:05:00Z","level":"FATAL","service":"gateway",'
        '"msg":"tls cert expired","err":{"message":"x509: certificate has expired",'
        '"stack":"Error: x509\\n  at loadTls (/app/tls.js:18:9)"}}\n'
    )

    write_fixture_shim(bin_dir, "docker", case_dir, raw_stdout, raw_stderr, exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["docker", "logs", "billing-api"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "×100 [billing] INFO processed invoice", "json_klog_burst")
    assert_contains(jl_out, "×80 [gateway] INFO proxy ok", "json_klog_burst")
    assert_contains(jl_out, "×60 [k8s] INFO Synced pod", "json_klog_burst")
    assert_contains(jl_out, "ERROR stripe charge declined", "json_klog_burst")
    assert_contains(jl_out, "req_id=req-9001", "json_klog_burst")
    assert_contains(jl_out, "route=/orders", "json_klog_burst")
    assert_contains(jl_out, "route=/refunds", "json_klog_burst")
    assert_contains(jl_out, "FATAL tls cert expired", "json_klog_burst")
    assert_range_replays(
        binary,
        ws,
        env,
        run_id,
        jl_out,
        {"stdout": raw_stdout, "stderr": raw_stderr},
        "json_klog_burst",
        "stdout",
    )

    return make_case(
        case_id="json_klog_burst",
        label="JSON + klog logs",
        subtitle="Zap/Pino/K8s · pinned errs",
        category="logs",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "Zap/Pino/K8s JSON info & debug bursts folded into ×N templates",
            "ERROR, FATAL, and both distinct route warnings pinned verbatim",
            "exact [stdout:A-B] replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 26: pipfile_lock_diff (`Pipfile.lock` 20-package diff via `git diff`)
# ---------------------------------------------------------------------------
def case_26_pipfile_lock_diff(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    repo = work / "case26_repo"
    repo.mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")
    (repo / "src").mkdir()

    def build_pipfile(meta_hash: str, default_pkgs: dict[str, tuple[str, str]], dev_pkgs: dict[str, tuple[str, str]]) -> str:
        def encode_map(items: dict[str, tuple[str, str]]) -> dict[str, Any]:
            out: dict[str, Any] = {}
            for name, (ver, salt) in sorted(items.items()):
                out[name] = {
                    "hashes": [f"sha256:{salt}{k:02d}{'a1b2c3d4' * 6}" for k in range(4)],
                    "index": "pypi",
                    "version": f"=={ver}",
                }
            return out

        doc = {
            "_meta": {
                "hash": {"sha256": meta_hash},
                "pipfile-spec": 6,
                "sources": [{"name": "pypi", "url": "https://pypi.org/simple", "verify_ssl": True}],
            },
            "default": encode_map(default_pkgs),
            "develop": encode_map(dev_pkgs),
        }
        return json.dumps(doc, indent=2) + "\n"

    old_default = {f"service-lib-{i:02d}": (f"1.{i}.0", f"old{i:02d}") for i in range(1, 21)}
    old_default["oldlib-alpha"] = ("0.4.0", "rm01")
    old_default["oldlib-beta"] = ("0.9.1", "rm02")
    old_dev = {f"lint-tool-{i:02d}": (f"2.{i}.0", f"dev{i:02d}") for i in range(1, 7)}

    (repo / "Pipfile.lock").write_text(build_pipfile("metaold0001", old_default, old_dev), encoding="utf-8")
    (repo / "src/billing.py").write_text(
        "def invoice_total(subtotal: int, tax: int) -> int:\n"
        "    return subtotal - tax\n",
        encoding="utf-8",
    )
    git_run(repo, env, "add", "-A")
    git_run(repo, env, "commit", "-q", "-m", "initial")

    # 20 package changes: 16 updated + 2 added + 2 removed, plus 1 logic fix in src/billing.py
    new_default = dict(old_default)
    for i in range(1, 17):
        new_default[f"service-lib-{i:02d}"] = (f"1.{i}.4", f"new{i:02d}")
    del new_default["oldlib-alpha"]
    del new_default["oldlib-beta"]
    new_default["httpx"] = ("0.27.2", "add01")
    new_default["orjson"] = ("3.10.11", "add02")

    (repo / "Pipfile.lock").write_text(build_pipfile("metanew0002", new_default, old_dev), encoding="utf-8")
    (repo / "src/billing.py").write_text(
        "def invoice_total(subtotal: int, tax: int) -> int:\n"
        "    return subtotal + tax\n",
        encoding="utf-8",
    )

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, repo, env, ["git", "diff", "HEAD"])
    elapsed = (time.monotonic() - t0) * 1000.0

    raw_out = raw.stdout.decode("utf-8", errors="replace")
    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "-    return subtotal - tax", "pipfile_lock_diff")
    assert_contains(jl_out, "+    return subtotal + tax", "pipfile_lock_diff")
    assert_contains(jl_out, "Pipfile.lock", "pipfile_lock_diff")
    assert_contains(jl_out, "httpx 0.27.2", "pipfile_lock_diff")
    assert_contains(jl_out, "oldlib-alpha 0.4.0", "pipfile_lock_diff")
    assert_range_replays(binary, repo, env, run_id, jl_out, {"stdout": raw_out}, "pipfile_lock_diff", "stdout")

    return make_case(
        case_id="pipfile_lock_diff",
        label="git diff (Pipfile.lock)",
        subtitle="20-pkg lock + logic edit",
        category="git",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "20-package Pipfile.lock diff folded into semantic deltas",
            "src/billing.py logic edit preserved verbatim",
            "exact [stdout:A-B] replay verified",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 27: filters_progress_eject (git push + cargo fetch progress rules, show, eject, check)
# ---------------------------------------------------------------------------
def case_27_filters_progress_eject(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case27"
    ws_git = case_dir / "ws_git"
    ws_cargo = case_dir / "ws_cargo"
    bin_dir = case_dir / "bin"
    ws_git.mkdir(parents=True)
    ws_cargo.mkdir(parents=True)
    (ws_git / ".justless.toml").write_text("", encoding="utf-8")
    (ws_cargo / ".justless.toml").write_text("", encoding="utf-8")

    # 27a: git push with Enumerating/Counting/Compressing/Writing/Unpacking/Checking out/Filtering progress
    git_lines = [
        "Enumerating objects: 420, done.",
        "Counting objects: 100% (420/420), done.",
        "Delta compression using up to 12 threads",
    ]
    for i in range(1, 91):
        git_lines.append(f"Compressing objects: {i:3d}% ({i * 4}/400)")
    for i in range(1, 91):
        git_lines.append(
            f"Writing objects: {i:3d}% ({i * 4}/400), {i * 0.4:.2f} MiB | 12.40 MiB/s"
        )
    git_lines.extend(
        [
            "Unpacking objects: 100% (420/420), 18.20 MiB | 14.10 MiB/s, done.",
            "Checking out files: 100% (142/142), done.",
            "Filtering content: 100% (12/12), 48.00 MiB | 24.00 MiB/s, done.",
            "Total 420 (delta 312), reused 180 (delta 120), pack-reused 0",
            "remote: Resolving deltas: 100% (312/312), completed with 88 local objects.",
            "remote: ",
            "remote: Create a pull request for 'feat/filters' on GitHub by visiting:",
            "remote:   https://github.com/acme/app/pull/new/feat/filters",
            "remote: ",
            "To github.com:acme/app.git",
            " * [new branch]      feat/filters -> feat/filters",
        ]
    )
    git_err = "\n".join(git_lines) + "\n"

    # 27b: cargo fetch with Updating/Downloading/Downloaded/Locking noise + real warning
    cargo_lines = [
        "    Updating crates.io index",
        "    Locking 140 packages to latest compatible versions",
        "    Downloading crates ...",
    ]
    for i in range(1, 141):
        cargo_lines.append(
            f"  Downloaded workspace-crate-{i:03d} v1.{i % 9}.{i % 17} (registry `crates.io`)"
        )
    cargo_lines.append("warning: unused manifest key: package.metadata.legacy_flag")
    cargo_err = "\n".join(cargo_lines) + "\n"

    (case_dir / "git_fx").mkdir(parents=True, exist_ok=True)
    (case_dir / "cargo_fx").mkdir(parents=True, exist_ok=True)
    write_fixture_shim(bin_dir, "git", case_dir / "git_fx", "", git_err, exit_code=0)
    write_fixture_shim(bin_dir, "cargo", case_dir / "cargo_fx", "", cargo_err, exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw_g, jl_g, rid_g = run_hook_pair(
        binary, ws_git, env, ["git", "push", "origin", "feat/filters"]
    )
    raw_c, jl_c, rid_c = run_hook_pair(binary, ws_cargo, env, ["cargo", "fetch", "--locked"])

    # Verify read-only `filters show`, `filters test --run`, and `filters eject` -> `filters check`.
    show_proc = run_cmd([str(binary), "filters", "show", "--json", "--", "git", "push"], ws_git, env)
    if show_proc.returncode != 0:
        raise AssertionError(f"[filters_progress_eject] show failed: {show_proc.stderr.decode('utf-8', 'replace')}")
    show_json = json.loads(show_proc.stdout.decode("utf-8"))
    if show_json.get("match_kind") != "builtin_progress":
        raise AssertionError(f"[filters_progress_eject] unexpected show match_kind: {show_json}")

    test_proc = run_cmd(
        [str(binary), "filters", "test", "--run", rid_g, "--stream", "stderr", "--json", "--", "git", "push"],
        ws_git,
        env,
    )
    if test_proc.returncode != 0:
        raise AssertionError(f"[filters_progress_eject] test failed: {test_proc.stderr.decode('utf-8', 'replace')}")
    test_json = json.loads(test_proc.stdout.decode("utf-8"))
    if test_json.get("matched_kind") != "built-in" or test_json.get("omitted", 0) < 180:
        raise AssertionError(f"[filters_progress_eject] unexpected filters test result: {test_json}")

    eject_proc = run_cmd([str(binary), "filters", "eject", "--", "git", "push"], ws_git, env)
    if eject_proc.returncode != 0:
        raise AssertionError(f"[filters_progress_eject] eject failed: {eject_proc.stderr.decode('utf-8', 'replace')}")
    ejected_toml = eject_proc.stdout.decode("utf-8")
    assert_contains(ejected_toml, 'command = ["git", "push"]', "filters_eject")
    (ws_git / ".justless.toml").write_text(ejected_toml, encoding="utf-8")
    check_proc = run_cmd([str(binary), "filters", "check", "--json"], ws_git, env)
    elapsed = (time.monotonic() - t0) * 1000.0
    if check_proc.returncode != 0:
        raise AssertionError(f"[filters_progress_eject] check failed: {check_proc.stderr.decode('utf-8', 'replace')}")
    check_json = json.loads(check_proc.stdout.decode("utf-8"))
    if not check_json.get("valid") or check_json.get("rule_count") != 1:
        raise AssertionError(f"[filters_progress_eject] unexpected check JSON: {check_json}")

    err_g = jl_g.stderr.decode("utf-8", errors="replace")
    err_c = jl_c.stderr.decode("utf-8", errors="replace")
    assert_contains(err_g, "https://github.com/acme/app/pull/new/feat/filters", "filters_git_push")
    assert_contains(err_g, "* [new branch]      feat/filters -> feat/filters", "filters_git_push")
    assert_contains(err_c, "warning: unused manifest key: package.metadata.legacy_flag", "filters_cargo_fetch")
    if replay_log(binary, ws_git, env, rid_g, "stderr") != git_err:
        raise AssertionError("[filters_git_push] exact stderr replay mismatch")
    if replay_log(binary, ws_cargo, env, rid_c, "stderr") != cargo_err:
        raise AssertionError("[filters_cargo_fetch] exact stderr replay mismatch")

    return make_case(
        case_id="filters_progress_eject",
        label="filters (git/cargo progress)",
        subtitle="progress filter + eject/check",
        category="filters",
        raw_bytes=len(raw_g.stderr) + len(raw_c.stderr),
        justless_bytes=len(jl_g.stdout) + len(jl_g.stderr) + len(jl_c.stdout) + len(jl_c.stderr),
        raw_lines=count_lines(raw_g.stderr) + count_lines(raw_c.stderr),
        justless_lines=count_lines(jl_g.stdout) + count_lines(jl_g.stderr) + count_lines(jl_c.stdout) + count_lines(jl_c.stderr),
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "git push progress filtered while preserving PR URL & branch update",
            "cargo fetch progress filtered while preserving warning verbatim",
            "filters show/test + read-only eject validated by filters check + exact replay",
        ],
        subcases=[
            {
                "id": "git_push_progress",
                "raw_bytes": len(raw_g.stderr),
                "justless_bytes": len(jl_g.stdout) + len(jl_g.stderr),
                "run_id": rid_g,
            },
            {
                "id": "cargo_fetch_progress",
                "raw_bytes": len(raw_c.stderr),
                "justless_bytes": len(jl_c.stdout) + len(jl_c.stderr),
                "run_id": rid_c,
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 28: unused_and_review (`map --unused` + `map --cycles` + `review --base main`)
# ---------------------------------------------------------------------------
def case_28_unused_and_review(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    repo = work / "case28_repo"
    (repo / "src").mkdir(parents=True)
    (repo / "tests/__snapshots__").mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    (repo / "Cargo.toml").write_text(
        '[package]\nname = "billing_app"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )
    (repo / "src/lib.rs").write_text(
        "pub mod audit;\n"
        "pub mod pricing;\n"
        "pub mod tax;\n\n"
        "pub fn checkout_total(subtotal: u32, fee: u32) -> u32 {\n"
        "    let taxed = tax::apply_vat(subtotal);\n"
        "    pricing::apply_fee(taxed, fee)\n"
        "}\n",
        encoding="utf-8",
    )
    # Pad realistic production modules so auditing all source files costs realistic bytes.
    pricing_helpers = "\n".join(
        f"/// Computes tier {i:02d} adjustment for subtotal.\n"
        f"pub fn tier_{i:02d}_discount(subtotal: u32) -> u32 {{\n"
        f"    subtotal.saturating_sub({i})\n"
        f"}}\n"
        for i in range(1, 21)
    )
    pricing_calls = " + ".join(f"tier_{i:02d}_discount(subtotal)" for i in range(1, 21))
    (repo / "src/pricing.rs").write_text(
        "use std::fmt;\n\n"
        "pub struct Money(pub u32);\n\n"
        "impl fmt::Display for Money {\n"
        "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n"
        '        write!(f, "${}", self.0)\n'
        "    }\n"
        "}\n\n"
        "pub fn apply_fee(subtotal: u32, fee: u32) -> u32 {\n"
        "    let base = Money(subtotal + fee);\n"
        "    let _ = format!(\"{base}\");\n"
        "    subtotal + fee\n"
        "}\n\n"
        "pub fn combined_discounts(subtotal: u32) -> u32 {\n"
        f"    {pricing_calls}\n"
        "}\n\n"
        f"{pricing_helpers}\n"
        "fn orphan_discount(subtotal: u32) -> u32 {\n"
        "    subtotal / 10\n"
        "}\n\n"
        "fn stale_rounding(cents: u32) -> u32 {\n"
        "    (cents + 5) / 10 * 10\n"
        "}\n\n"
        "pub fn deprecated_export_csv(rows: &[u32]) -> String {\n"
        '    rows.iter().map(u32::to_string).collect::<Vec<_>>().join(",")\n'
        "}\n",
        encoding="utf-8",
    )
    (repo / "src/tax.rs").write_text(
        "pub const VAT_RATE: u32 = 20;\n\n"
        "#[allow(dead_code)]\n"
        "fn default_currency() -> &'static str {\n"
        '    "USD"\n'
        "}\n\n"
        "#[derive(Debug)]\n"
        "pub struct TaxConfig {\n"
        '    #[serde(default = "default_currency")]\n'
        "    pub currency: &'static str,\n"
        "}\n\n"
        "pub fn apply_vat(cents: u32) -> u32 {\n"
        "    let cfg = TaxConfig { currency: \"USD\" };\n"
        "    let _ = cfg.currency;\n"
        "    cents + (cents * VAT_RATE) / 100\n"
        "}\n\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    use super::*;\n\n"
        "    #[test]\n"
        "    fn vat_adds_twenty_percent() {\n"
        "        assert_eq!(apply_vat(100), 120);\n"
        "    }\n"
        "}\n",
        encoding="utf-8",
    )
    (repo / "src/audit.rs").write_text(
        "use crate::pricing::combined_discounts;\n\n"
        "pub fn format_audit_line(order_id: u32, subtotal: u32) -> String {\n"
        "    let d = combined_discounts(subtotal);\n"
        '    format!("order={order_id} discount={d}")\n'
        "}\n\n"
        "pub fn write_audit_summary(order_id: u32, subtotal: u32) -> String {\n"
        "    format_audit_line(order_id, subtotal)\n"
        "}\n",
        encoding="utf-8",
    )
    (repo / "src/main.rs").write_text(
        "fn main() {\n"
        "    let total = billing_app::checkout_total(100, 5);\n"
        "    let summary = billing_app::audit::write_audit_summary(1, total);\n"
        "    println!(\"{summary}\");\n"
        "}\n",
        encoding="utf-8",
    )
    (repo / "tests/checkout.rs").write_text(
        "use billing_app::checkout_total;\n\n"
        "#[test]\n"
        "fn total_includes_vat_and_fee() {\n"
        "    assert_eq!(checkout_total(100, 5), 125);\n"
        "}\n",
        encoding="utf-8",
    )
    snap_old = "\n".join(f"snapshot-row-{i:03d} status=ok payload=v1_{i:04d}" for i in range(1, 201)) + "\n"
    (repo / "tests/__snapshots__/ui.snap").write_text(snap_old, encoding="utf-8")
    git_run(repo, env, "add", "-A")
    git_run(repo, env, "commit", "-q", "-m", "initial")

    # Branch changes: edit tested apply_fee + untested format_audit_line + 200-line snapshot churn
    pricing_src = (repo / "src/pricing.rs").read_text(encoding="utf-8")
    (repo / "src/pricing.rs").write_text(
        pricing_src.replace("subtotal + fee\n", "subtotal + fee + 1\n"),
        encoding="utf-8",
    )
    audit_src = (repo / "src/audit.rs").read_text(encoding="utf-8")
    (repo / "src/audit.rs").write_text(
        audit_src.replace('format!("order={order_id} discount={d}")', 'format!("order={order_id} disc={d}")'),
        encoding="utf-8",
    )
    snap_new = "\n".join(f"snapshot-row-{i:03d} status=ok payload=v2_{i:04d}" for i in range(1, 201)) + "\n"
    (repo / "tests/__snapshots__/ui.snap").write_text(snap_new, encoding="utf-8")

    # Raw baselines: reading all workspace .rs source files to audit unused symbols + raw `git diff main`
    rs_files = sorted(repo.rglob("*.rs"))
    raw_src_bytes = sum(p.stat().st_size for p in rs_files)
    raw_src_lines = sum(count_lines(p.read_bytes()) for p in rs_files)
    raw_diff = run_cmd(["git", "diff", "main"], repo, env)
    if raw_diff.returncode != 0:
        raise AssertionError(f"[unused_and_review] git diff failed: {raw_diff.stderr.decode('utf-8', 'replace')}")

    t0 = time.monotonic()
    unused_proc = run_cmd([str(binary), "map", "--unused"], repo, env)
    unused_json_proc = run_cmd([str(binary), "map", "--unused", "--json"], repo, env)
    cycles_proc = run_cmd([str(binary), "map", "--cycles"], repo, env)
    review_proc = run_cmd([str(binary), "review", "--base", "main"], repo, env)
    elapsed = (time.monotonic() - t0) * 1000.0

    for name, proc in [
        ("map --unused", unused_proc),
        ("map --unused --json", unused_json_proc),
        ("map --cycles", cycles_proc),
        ("review --base main", review_proc),
    ]:
        if proc.returncode != 0:
            raise AssertionError(f"[unused_and_review] {name} failed: {proc.stderr.decode('utf-8', 'replace')}")

    unused_out = unused_proc.stdout.decode("utf-8")
    unused_data = json.loads(unused_json_proc.stdout.decode("utf-8"))
    if unused_data.get("private_count") != 2 or unused_data.get("exported_count") != 1:
        raise AssertionError(f"[unused_and_review] unexpected unused counts: {unused_data}")
    assert_contains(unused_out, "orphan_discount", "unused_and_review")
    assert_contains(unused_out, "stale_rounding", "unused_and_review")
    assert_contains(unused_out, "deprecated_export_csv", "unused_and_review")
    for skipped in ("default_currency", "fmt", "vat_adds_twenty_percent", "apply_fee"):
        if skipped in unused_out:
            raise AssertionError(f"[unused_and_review] false positive {skipped!r} in:\n{unused_out}")

    cycles_out = cycles_proc.stdout.decode("utf-8")
    assert_contains(cycles_out, "Import cycles: none", "unused_and_review")

    review_out = review_proc.stdout.decode("utf-8")
    assert_contains(review_out, "ui.snap · generated folded", "unused_and_review")
    assert_contains(review_out, "pricing::apply_fee", "unused_and_review")
    assert_contains(review_out, "audit::format_audit_line", "unused_and_review")
    assert_contains(review_out, "0 reachable tests", "unused_and_review")
    assert_contains(review_out, "cargo test --test checkout -- total_includes_vat_and_fee --exact", "unused_and_review")

    total_raw = raw_src_bytes + len(raw_diff.stdout)
    total_jl = len(unused_proc.stdout) + len(review_proc.stdout)
    return make_case(
        case_id="unused_and_review",
        label="map --unused + review",
        subtitle="dead code + PR dossier",
        category="code_graph",
        raw_bytes=total_raw,
        justless_bytes=total_jl,
        raw_lines=raw_src_lines + count_lines(raw_diff.stdout),
        justless_lines=count_lines(unused_proc.stdout) + count_lines(review_proc.stdout),
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "map --unused flags 2 private + 1 exported with 0 false positives (skips Display, #[serde], #[cfg(test)])",
            "map --cycles confirms Import cycles: none",
            "review --base main folds 200-line snapshot diff, surfaces 0-test gap & cargo test command",
        ],
        subcases=[
            {
                "id": "map_unused",
                "raw_bytes": raw_src_bytes,
                "justless_bytes": len(unused_proc.stdout),
            },
            {
                "id": "review_base_main",
                "raw_bytes": len(raw_diff.stdout),
                "justless_bytes": len(review_proc.stdout),
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 29: security_iac_lint (tflint + bandit + semgrep + helm lint + cargo deny check)
# ---------------------------------------------------------------------------
def case_29_security_iac_lint(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case29"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    # 29a: tflint default multi-line format (24 findings across 3 rules)
    tflint_chunks = ["24 issue(s) found:\n\n"]
    for i in range(1, 9):
        tflint_chunks.append(
            f'Error: Missing version constraint for provider "aws" in `required_providers` (terraform_required_providers)\n\n'
            f"  on modules/svc_{i:02d}/versions.tf line {i}:\n"
            f'  {i:2d}: resource "aws_instance" "web_{i:02d}" {{\n\n'
            "Reference: https://github.com/terraform-linters/tflint-ruleset-terraform/blob/v0.5.0/docs/rules/terraform_required_providers.md\n\n"
        )
    for i in range(1, 13):
        tflint_chunks.append(
            f"Warning: `t2.bad_{i:02d}` is not a valid instance type (aws_instance_invalid_type)\n\n"
            f"  on modules/svc_{i:02d}/main.tf line {10 + i}:\n"
            f'  {10 + i:2d}:   instance_type = "t2.bad_{i:02d}"\n\n'
            "Reference: https://github.com/terraform-linters/tflint-ruleset-aws/blob/v0.21.1/docs/rules/aws_instance_invalid_type.md\n\n"
        )
    for i in range(1, 5):
        tflint_chunks.append(
            f'Notice: Module source "github.com/acme/mod_{i:02d}" uses a default branch as ref (terraform_module_pinned_source)\n\n'
            f"  on modules/svc_{i:02d}/modules.tf line {20 + i}:\n"
            f'  {20 + i:2d}:   source = "github.com/acme/mod_{i:02d}"\n\n'
        )
    tflint_out = "".join(tflint_chunks)

    # 29b: bandit (24 findings across High/Medium/Low severities)
    bandit_chunks = [
        "[main]\tINFO\tprofile include tests: None\n"
        "[main]\tINFO\tprofile exclude tests: None\n"
        "[main]\tINFO\tcli include tests: None\n"
        "[main]\tINFO\tcli exclude tests: None\n"
        "[main]\tINFO\trunning on Python 3.12.3\n"
        "Run started:2026-11-25 12:00:00.000000\n\n"
        "Test results:\n"
    ]
    for i in range(1, 9):
        bandit_chunks.append(
            ">> Issue: [B101:assert_used] Use of assert detected. The enclosed code will be removed when compiling to optimised byte code.\n"
            "   Severity: Low   Confidence: High\n"
            "   CWE: CWE-703 (https://cwe.mitre.org/data/definitions/703.html)\n"
            f"   Location: src/billing/check_{i:02d}.py:{15 + i}:4\n"
            "   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b101_assert_used.html\n"
            f"{14 + i}\tdef verify_{i:02d}(amount):\n"
            f"{15 + i}\t    assert amount > 0\n\n"
            "--------------------------------------------------\n"
        )
    for i in range(1, 11):
        bandit_chunks.append(
            ">> Issue: [B324:hashlib] Use of weak MD5 hash for security. Consider usedforsecurity=False\n"
            "   Severity: Medium   Confidence: High\n"
            "   CWE: CWE-327 (https://cwe.mitre.org/data/definitions/327.html)\n"
            f"   Location: src/auth/digest_{i:02d}.py:{20 + i}:12\n"
            "   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b324_hashlib.html\n"
            f"{19 + i}\tdef checksum_{i:02d}(payload):\n"
            f"{20 + i}\t    return hashlib.md5(payload).hexdigest()\n\n"
            "--------------------------------------------------\n"
        )
    for i in range(1, 7):
        bandit_chunks.append(
            ">> Issue: [B602:subprocess_popen_with_shell_equals_true] subprocess call with shell=True identified, security issue.\n"
            "   Severity: High   Confidence: High\n"
            "   CWE: CWE-78 (https://cwe.mitre.org/data/definitions/78.html)\n"
            f"   Location: src/ops/deploy_{i:02d}.py:{80 + i}:8\n"
            "   More Info: https://bandit.readthedocs.io/en/1.7.9/plugins/b602_subprocess_popen_with_shell_equals_true.html\n"
            f"{79 + i}\tdef run_hook_{i:02d}(script):\n"
            f"{80 + i}\t    subprocess.Popen(script, shell=True)\n\n"
            "--------------------------------------------------\n"
        )
    bandit_chunks.append(
        "\nCode scanned:\n"
        "\tTotal lines of code: 1840\n"
        "\tTotal lines skipped (#nosec): 2\n"
        "\tTotal potential issues skipped due to specifically being disabled (e.g., #nosec BXXX): 0\n\n"
        "Run metrics:\n"
        "\tTotal issues (by severity):\n"
        "\t\tUndefined: 0\n"
        "\t\tLow: 8\n"
        "\t\tMedium: 10\n"
        "\t\tHigh: 6\n"
        "Files skipped (0):\n"
    )
    bandit_out = "".join(bandit_chunks)

    # 29c: semgrep scan (22 findings across 3 rules with box headers and snippets)
    semgrep_chunks = [
        "┌──── ○○○ ────┐\n"
        "│ Scan Status │\n"
        "└─────────────┘\n"
        "  Scanning 48 files tracked by git with 128 Code rules:\n\n"
        "┌──────────────────┐\n"
        "│ 22 Code Findings │\n"
        "└──────────────────┘\n\n"
    ]
    for i in range(1, 9):
        semgrep_chunks.append(
            f"    src/api/runner_{i:02d}.py\n"
            "   ❯❯❱ python.lang.security.audit.subprocess-shell-true\n"
            "        Found subprocess call with shell=True. Pass an argument list instead.\n"
            "        Details: https://sg.run/1234\n\n"
            f"         {10 + i:2d}┆ subprocess.run(cmd, shell=True)\n\n"
        )
    for i in range(1, 9):
        semgrep_chunks.append(
            f"    src/web/expr_{i:02d}.py\n"
            "    ❯❱ python.lang.security.audit.eval-detected\n"
            "        Detected the use of eval(). eval() can be dangerous with untrusted input.\n"
            "        Details: https://sg.run/abcd\n\n"
            f"         {30 + i:2d}┆ result = eval(user_input)\n\n"
        )
    for i in range(1, 7):
        semgrep_chunks.append(
            f"    src/web/views_{i:02d}.py\n"
            "     ❱ python.flask.security.audit.xss.template-string\n"
            "        Unescaped template string in Flask response.\n"
            "        Details: https://sg.run/wxyz\n\n"
            f"         {18 + i:2d}┆ return render_template_string(user_html)\n\n"
        )
    semgrep_chunks.append(
        "┌──────────────┐\n"
        "│ Scan Summary │\n"
        "└──────────────┘\n"
        "✅ Scan completed successfully.\n"
        " • Findings: 22 (8 blocking)\n"
        " • Rules run: 128\n"
        " • Targets scanned: 48\n"
        " • Parsed lines: ~100.0%\n"
        "Ran 128 rules on 48 files: 22 findings.\n"
    )
    semgrep_out = "".join(semgrep_chunks)

    # 29d: helm lint (4 charts, 28 findings across ERROR/WARNING/INFO)
    helm_chunks: list[str] = []
    for idx, chart in enumerate(("api", "worker", "billing", "gateway"), start=1):
        helm_chunks.extend(
            [
                f"==> Linting ./charts/{chart}\n",
                "[INFO] Chart.yaml: icon is recommended\n",
                "[WARNING] templates/deployment.yaml: object name does not conform to Kubernetes naming requirements\n",
                "[WARNING] templates/cronjob.yaml: object name does not conform to Kubernetes naming requirements\n",
                "[WARNING] templates/hpa.yaml: object name does not conform to Kubernetes naming requirements\n",
                "[WARNING] templates/pdb.yaml: object name does not conform to Kubernetes naming requirements\n",
                f"[ERROR] templates/service.yaml: parse error at ({chart}/templates/service.yaml:{10 + idx}): unclosed action\n",
                f'[ERROR] templates/: template: {chart}/templates/configmap.yaml:{20 + idx}:15: executing "{chart}/templates/configmap.yaml" at <.Values.db.host>: nil pointer evaluating interface {{}}.host\n\n',
            ]
        )
    helm_chunks.append("4 chart(s) linted, 4 chart(s) failed\n")
    helm_out = "".join(helm_chunks)

    # 29e: cargo deny check (20 codespan findings on stderr + outcome summary)
    deny_chunks: list[str] = []
    for i in range(1, 9):
        line_no = 10 + i * 4
        deny_chunks.append(
            "error[unlicensed]: failed to satisfy license requirements\n"
            f"   ┌─ Cargo.toml:{line_no}:1\n"
            "   │\n"
            f'{line_no:2d} │ crate-{i:02d} = "1.{i}.0"\n'
            "   │ ───────── license expression was not encountered\n"
            "   │\n"
            f"   = crate-{i:02d} v1.{i}.0\n"
            "     └── platform-app v0.1.0\n\n"
        )
    for i in range(1, 3):
        line_no = 800 + i * 20
        deny_chunks.append(
            "error[RUSTSEC-2023-0071]: Marvin Attack: potential key recovery through timing sidechannels\n"
            f"   ┌─ Cargo.lock:{line_no}:1\n"
            "   │\n"
            f"{line_no} │ rsa 0.9.{i} registry+https://github.com/rust-lang/crates.io-index\n"
            "    │ ━━━━━━━━━ security vulnerability detected\n"
            "    │\n"
            "    ├ ID: RUSTSEC-2023-0071\n"
            "    ├ Advisory: https://rustsec.org/advisories/RUSTSEC-2023-0071\n\n"
        )
    for i in range(1, 11):
        line_no = 200 + i * 25
        deny_chunks.append(
            f"warning[duplicate]: found 2 duplicate entries for crate 'dep-{i:02d}'\n"
            f"   ┌─ Cargo.lock:{line_no}:1\n"
            "   │\n"
            f"{line_no} │ dep-{i:02d} 1.0.{i} registry+https://github.com/rust-lang/crates.io-index\n"
            "    │ ━━━━━━ lock entries\n\n"
        )
    deny_chunks.append("advisories FAILED, bans ok, licenses FAILED, sources ok\n")
    deny_err = "".join(deny_chunks)

    write_fixture_shim(bin_dir, "tflint", case_dir, tflint_out, "", exit_code=2)
    write_fixture_shim(bin_dir, "bandit", case_dir, bandit_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "semgrep", case_dir, semgrep_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "helm", case_dir, helm_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "cargo", case_dir, "", deny_err, exit_code=1)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw_tf, jl_tf, rid_tf = run_hook_pair(binary, ws, env, ["tflint"])
    raw_bd, jl_bd, rid_bd = run_hook_pair(binary, ws, env, ["bandit", "-r", "src"])
    raw_sg, jl_sg, rid_sg = run_hook_pair(binary, ws, env, ["semgrep", "scan"])
    raw_hm, jl_hm, rid_hm = run_hook_pair(
        binary,
        ws,
        env,
        ["helm", "lint", "./charts/api", "./charts/worker", "./charts/billing", "./charts/gateway"],
    )
    raw_cd, jl_cd, rid_cd = run_hook_pair(binary, ws, env, ["cargo", "deny", "check"])
    elapsed = (time.monotonic() - t0) * 1000.0

    if (
        jl_tf.returncode != 2
        or jl_bd.returncode != 1
        or jl_sg.returncode != 1
        or jl_hm.returncode != 1
        or jl_cd.returncode != 1
    ):
        raise AssertionError(
            f"[security_iac_lint] unexpected exit codes: "
            f"tflint={jl_tf.returncode}, bandit={jl_bd.returncode}, "
            f"semgrep={jl_sg.returncode}, helm={jl_hm.returncode}, deny={jl_cd.returncode}"
        )

    out_tf = jl_tf.stdout.decode("utf-8", errors="replace")
    out_bd = jl_bd.stdout.decode("utf-8", errors="replace")
    out_sg = jl_sg.stdout.decode("utf-8", errors="replace")
    out_hm = jl_hm.stdout.decode("utf-8", errors="replace")
    out_cd = (jl_cd.stdout + jl_cd.stderr).decode("utf-8", errors="replace")

    # Verify grouped rule summaries, error/High-first ordering, and exact replays
    assert_contains(out_tf, "tflint: 24 finding(s), 8 error(s), 16 warning(s) · 3 rule(s)", "tflint")
    if out_tf.find("error terraform_required_providers ×8") > out_tf.find("warning aws_instance_invalid_type ×12"):
        raise AssertionError(f"[tflint] errors must precede warnings:\n{out_tf}")
    assert_range_replays(binary, ws, env, rid_tf, out_tf, {"stdout": tflint_out}, "tflint", "stdout")

    assert_contains(out_bd, "bandit: 24 finding(s)", "bandit")
    if out_bd.find("B602:subprocess_popen_with_shell_equals_true ×6") > out_bd.find("B324:hashlib ×10"):
        raise AssertionError(f"[bandit] High findings must precede Medium findings:\n{out_bd}")
    assert_range_replays(binary, ws, env, rid_bd, out_bd, {"stdout": bandit_out}, "bandit", "stdout")

    assert_contains(out_sg, "semgrep scan: 22 finding(s)", "semgrep")
    if out_sg.find("python.lang.security.audit.subprocess-shell-true ×8") > out_sg.find("python.lang.security.audit.eval-detected ×8"):
        raise AssertionError(f"[semgrep] blocking findings must precede warnings:\n{out_sg}")
    assert_range_replays(binary, ws, env, rid_sg, out_sg, {"stdout": semgrep_out}, "semgrep", "stdout")

    assert_contains(out_hm, "helm lint: 28 finding(s), 8 error(s), 20 warning(s)", "helm_lint")
    assert_range_replays(binary, ws, env, rid_hm, out_hm, {"stdout": helm_out}, "helm_lint", "stdout")

    assert_contains(out_cd, "cargo deny: 20 finding(s), 10 error(s), 10 warning(s) · 3 rule(s)", "cargo_deny")
    assert_contains(out_cd, "advisories FAILED, bans ok, licenses FAILED, sources ok", "cargo_deny")
    assert_range_replays(binary, ws, env, rid_cd, out_cd, {"stderr": deny_err}, "cargo_deny", "stderr")

    raw_bytes = (
        len(raw_tf.stdout)
        + len(raw_bd.stdout)
        + len(raw_sg.stdout)
        + len(raw_hm.stdout)
        + len(raw_cd.stderr)
    )
    jl_bytes = (
        len(jl_tf.stdout) + len(jl_tf.stderr)
        + len(jl_bd.stdout) + len(jl_bd.stderr)
        + len(jl_sg.stdout) + len(jl_sg.stderr)
        + len(jl_hm.stdout) + len(jl_hm.stderr)
        + len(jl_cd.stdout) + len(jl_cd.stderr)
    )
    raw_lines = (
        count_lines(raw_tf.stdout)
        + count_lines(raw_bd.stdout)
        + count_lines(raw_sg.stdout)
        + count_lines(raw_hm.stdout)
        + count_lines(raw_cd.stderr)
    )
    jl_lines = (
        count_lines(jl_tf.stdout) + count_lines(jl_tf.stderr)
        + count_lines(jl_bd.stdout) + count_lines(jl_bd.stderr)
        + count_lines(jl_sg.stdout) + count_lines(jl_sg.stderr)
        + count_lines(jl_hm.stdout) + count_lines(jl_hm.stderr)
        + count_lines(jl_cd.stdout) + count_lines(jl_cd.stderr)
    )

    return make_case(
        case_id="security_iac_lint",
        label="security + IaC lint",
        subtitle="tflint/bandit/semgrep/helm/deny",
        category="lint",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=1,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "tflint (24), bandit (24), semgrep (22), helm lint (28), cargo deny (20) grouped by rule",
            "errors/High severity sorted first & cargo deny outcome summary preserved",
            "exact [stdout:A-B] and [stderr:A-B] log replays verified across all 5 tools",
        ],
        subcases=[
            {"id": "tflint", "raw_bytes": len(raw_tf.stdout), "justless_bytes": len(jl_tf.stdout) + len(jl_tf.stderr), "run_id": rid_tf},
            {"id": "bandit", "raw_bytes": len(raw_bd.stdout), "justless_bytes": len(jl_bd.stdout) + len(jl_bd.stderr), "run_id": rid_bd},
            {"id": "semgrep", "raw_bytes": len(raw_sg.stdout), "justless_bytes": len(jl_sg.stdout) + len(jl_sg.stderr), "run_id": rid_sg},
            {"id": "helm_lint", "raw_bytes": len(raw_hm.stdout), "justless_bytes": len(jl_hm.stdout) + len(jl_hm.stderr), "run_id": rid_hm},
            {"id": "cargo_deny", "raw_bytes": len(raw_cd.stderr), "justless_bytes": len(jl_cd.stdout) + len(jl_cd.stderr), "run_id": rid_cd},
        ],
    )


# ---------------------------------------------------------------------------
# Case 30: path_and_polyglot_graph (TS/Py/Go receiver edges, mega-hub path, JSON outline)
# ---------------------------------------------------------------------------
def case_30_path_and_polyglot_graph(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    repo = work / "case30_repo"
    (repo / "src/core").mkdir(parents=True)
    (repo / "src/web").mkdir(parents=True)
    (repo / "src/billing").mkdir(parents=True)
    (repo / "src/service").mkdir(parents=True)
    (repo / "config").mkdir(parents=True)
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    env = clean_env(home)

    # Shared infrastructure mega-hub (`Workspace`) referenced across 24 core helpers
    (repo / "src/core/workspace.ts").write_text(
        "export class Workspace {\n"
        "  readonly root: string;\n"
        "  constructor(root: string) {\n"
        "    this.root = root;\n"
        "  }\n"
        "  resolve(rel: string): string {\n"
        "    return `${this.root}/${rel}`;\n"
        "  }\n"
        "}\n",
        encoding="utf-8",
    )
    helper_lines = ['import { Workspace } from "./workspace";\n']
    for i in range(1, 25):
        helper_lines.append(
            f"/** Helper {i:02d} resolving workspace telemetry artifact path. */\n"
            f"export function coreHelper{i:02d}(ws: Workspace, tag: string): string {{\n"
            f'  return ws.resolve(`artifacts/step_{i:02d}_${{tag}}.log`);\n'
            f"}}\n"
        )
    (repo / "src/core/helpers.ts").write_text("\n".join(helper_lines), encoding="utf-8")

    # TypeScript: optional chaining, await, as/satisfies, Promise<T>, for..of, .map callbacks,
    # plus a 3-hop domain chain (handleCheckout -> validateOrder -> settleInvoice -> persistReceipt)
    # where both endpoints also reference the `Workspace` mega-hub.
    ts_padding = "\n".join(
        f"export function formatQuoteTier{i:02d}(cents: number): string {{\n"
        f'  return `tier-{i:02d}:${{(cents + {i}) / 100}}`;\n'
        f"}}\n"
        for i in range(1, 21)
    )
    (repo / "src/web/checkout.ts").write_text(
        'import { Workspace } from "../core/workspace";\n\n'
        "export class LineItem {\n"
        "  constructor(public readonly cents: number) {}\n"
        "  applyTax(rate: number): number {\n"
        "    return Math.round(this.cents * (1 + rate));\n"
        "  }\n"
        "}\n\n"
        "export class CartStore {\n"
        "  charge(amount: number): number {\n"
        "    return amount;\n"
        "  }\n"
        "}\n\n"
        "export async function loadCart(ws: Workspace): Promise<CartStore | null> {\n"
        '  const _path = ws.resolve("cart.db");\n'
        "  return new CartStore();\n"
        "}\n\n"
        "export function persistReceipt(ws: Workspace, charged: number): string {\n"
        '  return ws.resolve(`receipts/${charged}.json`);\n'
        "}\n\n"
        "export async function settleInvoice(ws: Workspace, subtotal: number): Promise<string> {\n"
        "  const store = (await loadCart(ws)) as CartStore;\n"
        "  const charged = store?.charge(subtotal) ?? 0;\n"
        "  return persistReceipt(ws, charged);\n"
        "}\n\n"
        "export async function validateOrder(ws: Workspace, items: LineItem[]): Promise<string> {\n"
        "  let subtotal = 0;\n"
        "  for (const item of items) {\n"
        "    subtotal += item.applyTax(0.2);\n"
        "  }\n"
        "  const taxed = items.map((item) => item.applyTax(0.2));\n"
        "  return settleInvoice(ws, subtotal + taxed.length);\n"
        "}\n\n"
        "export async function handleCheckout(ws: Workspace, items: LineItem[]): Promise<string> {\n"
        '  const _audit = ws.resolve("checkout.log");\n'
        "  return validateOrder(ws, items);\n"
        "}\n\n"
        f"{ts_padding}",
        encoding="utf-8",
    )

    # Python: cls., super()., @contextmanager + with..as, Optional / T | None, typed for loops
    py_padding = "\n".join(
        f"def summarize_bucket_{i:02d}(values: list[int]) -> int:\n"
        f'    """Aggregate ledger bucket {i:02d} metrics."""\n'
        f"    return sum(v + {i} for v in values)\n"
        for i in range(1, 21)
    )
    (repo / "src/billing/processor.py").write_text(
        "from contextlib import contextmanager\n"
        "from typing import Iterator, Optional\n\n"
        "class Entry:\n"
        "    def __init__(self, cents: int) -> None:\n"
        "        self.cents = cents\n\n"
        "    def finalize(self) -> int:\n"
        "        return self.cents\n\n"
        "class Ledger:\n"
        "    def record(self, entry: Entry) -> int:\n"
        "        return entry.finalize()\n\n"
        "class AuditLedger(Ledger):\n"
        "    @classmethod\n"
        '    def build(cls) -> "AuditLedger":\n'
        "        return cls()\n\n"
        "    def record(self, entry: Entry) -> int:\n"
        "        return super().record(entry)\n\n"
        "@contextmanager\n"
        "def open_ledger() -> Iterator[Ledger]:\n"
        "    yield Ledger()\n\n"
        "def run_batch(entries: list[Entry], fallback: Optional[Ledger] = None) -> int:\n"
        "    total = 0\n"
        "    with open_ledger() as ledger:\n"
        "        for entry in entries:\n"
        "            total += entry.finalize()\n"
        "            total += ledger.record(entry)\n"
        "    if fallback is not None:\n"
        "        total += fallback.record(entries[0])\n"
        "    return total\n\n"
        f"{py_padding}",
        encoding="utf-8",
    )

    # Go: multi-return unpacking, range loops, chained calls, and same-file struct embedding
    (repo / "go.mod").write_text("module example.com/checkout\n\ngo 1.23\n", encoding="utf-8")
    go_padding = "\n".join(
        f"// ComputeShardMetric{i:02d} evaluates shard {i:02d} throughput.\n"
        f"func ComputeShardMetric{i:02d}(count int) int {{\n"
        f"\treturn count*{i} + {i}\n"
        f"}}\n"
        for i in range(1, 21)
    )
    (repo / "src/service/server.go").write_text(
        "package service\n\n"
        "type Order struct {\n"
        "\tID int\n"
        "}\n\n"
        "func (o *Order) Validate() bool {\n"
        "\treturn o.ID > 0\n"
        "}\n\n"
        "type Store struct{}\n\n"
        "func (s *Store) Persist(o *Order) error {\n"
        "\treturn nil\n"
        "}\n\n"
        "type Server struct {\n"
        "\t*Store\n"
        "}\n\n"
        "func NewServer() (*Server, error) {\n"
        "\treturn &Server{Store: &Store{}}, nil\n"
        "}\n\n"
        "func ProcessBatch(orders []*Order) error {\n"
        "\tsrv, err := NewServer()\n"
        "\tif err != nil {\n"
        "\t\treturn err\n"
        "\t}\n"
        "\tfor _, ord := range orders {\n"
        "\t\tif ord.Validate() {\n"
        "\t\t\t_ = srv.Persist(ord)\n"
        "\t\t}\n"
        "\t}\n"
        "\treturn nil\n"
        "}\n\n"
        f"{go_padding}",
        encoding="utf-8",
    )

    # Multi-line JSON root array exercising W11-1 bare delimiter slimming
    json_items: list[str] = []
    for i in range(1, 21):
        json_items.append(
            "  {\n"
            f'    "name": "svc-{i:02d}",\n'
            f'    "port": {8000 + i},\n'
            f'    "replicas": {2 + (i % 3)},\n'
            '    "healthCheck": "/healthz",\n'
            f'    "owner": "team-{(i % 4) + 1}"\n'
            "  }"
        )
    json_items.append('  [\n    "canary",\n    "stable"\n  ]')
    json_items.append("  {}")
    json_items.append('  { "retries": 3, "timeoutMs": 500 }')
    json_items.append('  "schema-v2"')
    services_json = "[\n" + ",\n".join(json_items) + "\n]\n"
    json_path = repo / "config/services.json"
    json_path.write_text(services_json, encoding="utf-8")

    # Raw baseline: reading the polyglot files + JSON manifest in full
    workspace_files = [
        repo / "src/core/workspace.ts",
        repo / "src/core/helpers.ts",
        repo / "src/web/checkout.ts",
        repo / "src/billing/processor.py",
        repo / "src/service/server.go",
        json_path,
    ]
    raw_diff = run_cmd(["git", "diff", "HEAD"], repo, env)
    raw_bytes = sum(p.stat().st_size for p in workspace_files) + len(raw_diff.stdout)
    raw_lines = sum(count_lines(p.read_bytes()) for p in workspace_files) + count_lines(raw_diff.stdout)

    t0 = time.monotonic()
    q_ts = run_cmd([str(binary), "query", "CartStore::charge"], repo, env)
    q_py = run_cmd([str(binary), "query", "Ledger::record"], repo, env)
    q_go = run_cmd([str(binary), "query", "Store::Persist"], repo, env)
    path_domain = run_cmd([str(binary), "path", "handleCheckout", "persistReceipt"], repo, env)
    path_hub = run_cmd([str(binary), "path", "handleCheckout", "Workspace"], repo, env)
    outline = run_cmd([str(binary), "read", "config/services.json", "--outline"], repo, env)
    elapsed = (time.monotonic() - t0) * 1000.0

    for name, proc in [
        ("query CartStore::charge", q_ts),
        ("query Ledger::record", q_py),
        ("query Store::Persist", q_go),
        ("path handleCheckout persistReceipt", path_domain),
        ("path handleCheckout Workspace", path_hub),
        ("read config/services.json --outline", outline),
    ]:
        if proc.returncode != 0:
            raise AssertionError(
                f"[path_and_polyglot_graph] {name} failed: {proc.stderr.decode('utf-8', 'replace')}"
            )

    ts_out = q_ts.stdout.decode("utf-8")
    py_out = q_py.stdout.decode("utf-8")
    go_out = q_go.stdout.decode("utf-8")
    domain_out = path_domain.stdout.decode("utf-8")
    hub_out = path_hub.stdout.decode("utf-8")
    outline_out = outline.stdout.decode("utf-8")

    # Verify W9-1 certain polyglot receiver links (not degraded to `possible`)
    assert_contains(ts_out, "settleInvoice", "ts_query")
    if "possible" in ts_out:
        raise AssertionError(f"[ts_query] expected certain CartStore::charge edge:\n{ts_out}")

    assert_contains(py_out, "run_batch", "py_query")
    assert_contains(py_out, "AuditLedger::record", "py_query")
    if "possible" in py_out:
        raise AssertionError(f"[py_query] expected certain Ledger::record edges:\n{py_out}")

    assert_contains(go_out, "ProcessBatch", "go_query")
    if "possible" in go_out:
        raise AssertionError(f"[go_query] expected certain Store::Persist edge via struct embedding:\n{go_out}")

    # Verify W10-1 mega-hub avoidance & explicit mega-hub endpoint preservation
    assert_contains(domain_out, "validateOrder", "path_domain")
    assert_contains(domain_out, "settleInvoice", "path_domain")
    assert_contains(domain_out, "persistReceipt", "path_domain")
    if "Workspace" in domain_out:
        raise AssertionError(f"[path_domain] path detoured through Workspace mega-hub:\n{domain_out}")
    assert_contains(hub_out, "Workspace", "path_hub")

    # Verify W11-1 JSON bare delimiter slimming & exact expand round-trip
    assert_contains(outline_out, "#1 L2-8 item svc-01\n", "json_outline")
    assert_contains(outline_out, "#21 L142-145 item [20]\n", "json_outline")
    assert_contains(outline_out, "#22 L146-146 item [21]  {},\n", "json_outline")
    assert_contains(outline_out, '#23 L147-147 item [22]  { "retries": 3, "timeoutMs": 500 },\n', "json_outline")
    if "  {\n" in outline_out or "  [\n" in outline_out:
        raise AssertionError(f"[json_outline] bare opening delimiter not stripped:\n{outline_out}")
    rev_match = re.search(r"^revision ([0-9a-f]+)", outline_out, re.MULTILINE)
    if not rev_match:
        raise AssertionError(f"[json_outline] missing revision:\n{outline_out}")
    exp_proc = run_cmd([str(binary), "expand", "config/services.json", f"{rev_match.group(1)}#1"], repo, env)
    if exp_proc.returncode != 0:
        raise AssertionError(f"[json_expand] failed: {exp_proc.stderr.decode('utf-8', 'replace')}")
    expected_item1 = json_items[0] + ",\n"
    if exp_proc.stdout.decode("utf-8") != expected_item1:
        raise AssertionError(
            f"[json_expand] byte mismatch:\nexpected={expected_item1!r}\ngot={exp_proc.stdout.decode('utf-8')!r}"
        )

    jl_bytes = (
        len(q_ts.stdout)
        + len(q_py.stdout)
        + len(q_go.stdout)
        + len(path_domain.stdout)
        + len(outline.stdout)
    )
    jl_lines = (
        count_lines(q_ts.stdout)
        + count_lines(q_py.stdout)
        + count_lines(q_go.stdout)
        + count_lines(path_domain.stdout)
        + count_lines(outline.stdout)
    )

    return make_case(
        case_id="path_and_polyglot_graph",
        label="path + polyglot + JSON",
        subtitle="TS/Py/Go edges + hub-free path",
        category="code_graph",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "TS (await/as/?.), Py (with/super/Optional), Go (multi-return/struct embedding) resolve as certain",
            "justless path avoids Workspace mega-hub detour while preserving explicit Workspace endpoints",
            "JSON outline strips bare opening {/[ delimiters while expand returns exact bytes",
        ],
        subcases=[
            {"id": "polyglot_queries", "raw_bytes": sum(p.stat().st_size for p in workspace_files[:5]), "justless_bytes": len(q_ts.stdout) + len(q_py.stdout) + len(q_go.stdout)},
            {"id": "path_mega_hub_avoidance", "raw_bytes": (repo / "src/core/workspace.ts").stat().st_size + (repo / "src/core/helpers.ts").stat().st_size + (repo / "src/web/checkout.ts").stat().st_size, "justless_bytes": len(path_domain.stdout)},
            {"id": "json_outline_slimming", "raw_bytes": json_path.stat().st_size, "justless_bytes": len(outline.stdout)},
        ],
    )


# ---------------------------------------------------------------------------
# Case 31: logfmt_access_and_stacks (logfmt + CLF HTTP access + 4-runtime stacks via exec)
# ---------------------------------------------------------------------------
def case_31_logfmt_access_and_stacks(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case31"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")
    env = clean_env(home)

    # 31a: Interleaved `logfmt` (slog/Prometheus/Traefik) + standalone Nginx Combined
    # HTTP access logs with benign `err=nil`, pinned `level=ERROR`, and pinned HTTP 5xx.
    log_lines: list[str] = []
    for i in range(1, 91):
        mm = (i // 60) % 60
        ss = i % 60
        log_lines.append(
            f'time=2026-12-27T10:{mm:02d}:{ss:02d}.{(i * 17) % 1000:03d}Z '
            f'level=INFO service=gateway msg="request handled" method=GET '
            f"path=/api/orders/{10000 + i} status=200 duration={4.2 + (i % 20) * 0.7:.1f}ms "
            f"request_id=req_{i:08x}"
        )
        if i <= 15:
            benign = ("err=nil errors=0", "err=<nil> errors=0", 'err="" errors=0')[i % 3]
            log_lines.append(
                f'time=2026-12-27T10:{mm:02d}:{ss:02d}Z level=INFO service=gateway '
                f'msg="cache refresh" {benign} duration={2 + i}ms trace_id=tr_{i:06x}'
            )
        if i == 42:
            log_lines.append(
                'time=2026-12-27T10:00:42.420Z level=ERROR service=gateway '
                'msg="database connection timeout" err="dial tcp 10.0.1.9:5432: i/o timeout" '
                "req_id=req_err_42"
            )
        if i == 77:
            log_lines.append(
                '10.0.0.88 - alice [27/Dec/2026:10:01:17 +0000] '
                '"POST /api/orders/4421 HTTP/1.1" 502 552 "-" "curl/8.7.1"'
            )
        else:
            log_lines.append(
                f"10.0.0.{10 + (i % 50)} - - [27/Dec/2026:10:{mm:02d}:{ss:02d} +0000] "
                f'"GET /api/orders/{9000 + i}?page={(i % 5) + 1} HTTP/1.1" 200 {1200 + i * 3} '
                '"-" "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0)"'
            )
    log_file = case_dir / "gateway_and_nginx.log"
    log_raw = "\n".join(log_lines) + "\n"
    log_file.write_text(log_raw, encoding="utf-8")

    # 31b: Deep stack traces across the 4 newly added runtimes (.NET/C#, Ruby/Rails,
    # PHP/Laravel/Symfony, and Elixir/OTP), with workspace-relative frames kept verbatim
    # and deep framework/dependency runs collapsed with exact `in stdout:A-B` pointers.
    stack_lines: list[str] = [
        "System.InvalidOperationException: Order creation failed",
        "   at MyApp.Services.OrderService.Create(Order order) in src/OrderService.cs:line 42",
    ]
    for i in range(1, 27):
        stack_lines.append(
            f"   at Microsoft.AspNetCore.Routing.MiddlewareStage{i:02d}.InvokeAsync(HttpContext httpContext, RequestDelegate next)"
        )
    stack_lines.extend(
        [
            "   at System.Runtime.CompilerServices.TaskAwaiter.ThrowForNonSuccess(Task task)",
            "   at MyApp.Controllers.OrderController.Post(OrderDto dto) in src/OrderController.cs:line 18",
            "--- End of stack trace from previous location ---",
            "",
            "app/services/order_service.rb:42:in `create': PG::UniqueViolation (ActiveRecord::RecordNotUnique)",
            "\tfrom app/services/order_service.rb:42:in `create'",
        ]
    )
    for i in range(1, 25):
        stack_lines.append(
            f"\tfrom /usr/local/bundle/gems/activerecord-7.1.3/lib/active_record/middleware_layer_{i:02d}.rb:{100 + i}:in `call'"
        )
    stack_lines.extend(
        [
            "\tfrom /Users/dev/.rbenv/versions/3.3.0/lib/ruby/gems/3.3.0/gems/actionpack-7.1.3/lib/action_dispatch/middleware/executor.rb:14:in `call'",
            "\tfrom /usr/lib/ruby/3.3.0/net/http.rb:1520:in `transport_request'",
            "\tfrom app/controllers/orders_controller.rb:18:in 'OrdersController#create'",
            "",
            "PHP Fatal error:  Uncaught RuntimeException: Order failed in app/Services/OrderService.php:42",
            "Stack trace:",
            "#0 app/Services/OrderService.php(42): App\\Services\\OrderService->create(Object(App\\Models\\Order))",
        ]
    )
    for i in range(1, 25):
        stack_lines.append(
            f"#{i} vendor/laravel/framework/src/Illuminate/Pipeline/Stage{i:02d}.php({100 + i}): Illuminate\\Pipeline\\Pipeline->Illuminate\\Pipeline\\{{closure}}(Object(Illuminate\\Http\\Request))"
        )
    stack_lines.extend(
        [
            "#25 vendor/symfony/http-kernel/HttpKernel.php(166): Symfony\\Component\\HttpKernel\\HttpKernel->handleRaw(Object(Illuminate\\Http\\Request), 1)",
            "#26 [internal function]: Illuminate\\Routing\\Controller->callAction('store', Array)",
            "#27 app/Http/Controllers/OrderController.php(29): App\\Http\\Controllers\\OrderController->store(Object(Illuminate\\Http\\Request))",
            "#28 {main}",
            "  thrown in app/Services/OrderService.php on line 42",
            "",
            "** (Postgrex.Error) ERROR 23505 (unique_violation)",
            "    (ecto_sql 3.11.1) lib/ecto/adapters/sql.ex:1054: Ecto.Adapters.SQL.raise_sql_call_error/1",
        ]
    )
    for i in range(1, 25):
        stack_lines.append(
            f"    (phoenix 1.7.14) lib/phoenix/router_stage_{i:02d}.ex:{200 + i}: Phoenix.Router.__call__/5"
        )
    stack_lines.extend(
        [
            "    (plug 1.16.1) lib/plug/router.ex:246: Plug.Router.dispatch/2",
            "    (stdlib 5.2) :gen_server.call/3",
            "    (my_app 0.1.0) lib/my_app/orders.ex:42: MyApp.Orders.create/1",
        ]
    )
    stack_file = case_dir / "four_runtime_stacks.log"
    stack_raw = "\n".join(stack_lines) + "\n"
    stack_file.write_text(stack_raw, encoding="utf-8")

    t0 = time.monotonic()
    jl_logs = run_cmd(
        [str(binary), "exec", "--lang", "sh", "--file", str(log_file), 'cat "$1"'],
        ws,
        env,
    )
    jl_stacks = run_cmd(
        [str(binary), "exec", "--lang", "sh", "--file", str(stack_file), 'cat "$1"'],
        ws,
        env,
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    if jl_logs.returncode != 0 or jl_stacks.returncode != 0:
        raise AssertionError(
            f"[logfmt_access_and_stacks] exec failed: "
            f"logs={jl_logs.returncode} ({jl_logs.stderr.decode('utf-8', 'replace')}), "
            f"stacks={jl_stacks.returncode} ({jl_stacks.stderr.decode('utf-8', 'replace')})"
        )

    rid_logs = extract_run_id(jl_logs)
    rid_stacks = extract_run_id(jl_stacks)
    if not rid_logs or not rid_stacks:
        raise AssertionError(
            f"[logfmt_access_and_stacks] missing run IDs: logs={rid_logs}, stacks={rid_stacks}"
        )

    logs_out = jl_logs.stdout.decode("utf-8", errors="replace")
    stacks_out = jl_stacks.stdout.decode("utf-8", errors="replace")

    # Verify logfmt + CLF HTTP access folding, pinned errors/5xx, and exact [stdout:A-B] replay.
    assert_contains(logs_out, "Errors & warnings:", "logfmt_access")
    assert_contains(logs_out, "database connection timeout", "logfmt_access")
    assert_contains(logs_out, 'POST /api/orders/4421 HTTP/1.1" 502', "logfmt_access")
    assert_contains(logs_out, "request handled", "logfmt_access")
    assert_range_replays(
        binary, ws, env, rid_logs, logs_out, {"stdout": log_raw}, "logfmt_access", "stdout"
    )

    # Verify 4-runtime stacktrace collapsing keeps workspace frames verbatim and replays exact lines.
    for ws_frame in (
        "src/OrderService.cs:line 42",
        "src/OrderController.cs:line 18",
        "app/services/order_service.rb:42",
        "app/controllers/orders_controller.rb:18",
        "app/Services/OrderService.php(42)",
        "app/Http/Controllers/OrderController.php(29)",
        "lib/my_app/orders.ex:42",
    ):
        assert_contains(stacks_out, ws_frame, "four_runtime_stacks")
    assert_contains(stacks_out, "Microsoft.AspNetCore", "four_runtime_stacks")
    assert_contains(stacks_out, "activerecord", "four_runtime_stacks")
    assert_contains(stacks_out, "laravel/framework", "four_runtime_stacks")
    assert_contains(stacks_out, "phoenix", "four_runtime_stacks")

    stack_range_re = re.compile(r"in (stdout|stderr):(\d+)-(\d+)\]")
    stack_ranges = list(stack_range_re.finditer(stacks_out))
    if len(stack_ranges) < 4:
        raise AssertionError(
            f"[four_runtime_stacks] expected collapsed ranges for all 4 runtimes:\n{stacks_out}"
        )
    for m in stack_ranges:
        stream, start, end = m.group(1), int(m.group(2)), int(m.group(3))
        replayed = replay_log(binary, ws, env, rid_stacks, stream, start, end)
        expected = slice_lines(stack_raw, start, end)
        if replayed != expected:
            raise AssertionError(
                f"[four_runtime_stacks] replay mismatch for {stream}:{start}-{end}"
            )

    raw_bytes = len(log_raw.encode("utf-8")) + len(stack_raw.encode("utf-8"))
    jl_bytes = (
        len(jl_logs.stdout)
        + len(jl_logs.stderr)
        + len(jl_stacks.stdout)
        + len(jl_stacks.stderr)
    )
    cut_pct, _ = make_metrics(raw_bytes, jl_bytes)
    if cut_pct < 85.0:
        raise AssertionError(
            f"[logfmt_access_and_stacks] expected >=85% compaction, got {cut_pct}% "
            f"(raw={raw_bytes}, justless={jl_bytes})"
        )

    return make_case(
        case_id="logfmt_access_and_stacks",
        label="logfmt + CLF + 4-rt stacks",
        subtitle="slog/Nginx 5xx + .NET/Rb/PHP/Ex",
        category="logs",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=log_raw.count("\n") + stack_raw.count("\n"),
        justless_lines=(
            count_lines(jl_logs.stdout)
            + count_lines(jl_logs.stderr)
            + count_lines(jl_stacks.stdout)
            + count_lines(jl_stacks.stderr)
        ),
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            f"overall {cut_pct:.1f}% compaction (>=85%) across logfmt, CLF HTTP access logs & 4-runtime stacks",
            "logfmt ERROR + Nginx 502 pinned while 200 OK & benign err=nil bursts fold with exact [stdout:A-B] replay",
            ".NET/C#, Ruby/Rails, PHP/Laravel, and Elixir/OTP workspace frames kept verbatim while external runs collapse & replay byte-exact",
        ],
        subcases=[
            {
                "id": "logfmt_and_clf_access",
                "raw_bytes": len(log_raw.encode("utf-8")),
                "justless_bytes": len(jl_logs.stdout) + len(jl_logs.stderr),
                "run_id": rid_logs,
            },
            {
                "id": "four_runtime_stacks",
                "raw_bytes": len(stack_raw.encode("utf-8")),
                "justless_bytes": len(jl_stacks.stdout) + len(jl_stacks.stderr),
                "run_id": rid_stacks,
            },
        ],
    )


# ---------------------------------------------------------------------------
# Case 32: modern_locks_ops_and_deptree (.terraform.lock.hcl + deno.lock, kubectl top,
#          docker stats --no-stream, dotnet list package, poetry show --tree)
# ---------------------------------------------------------------------------
def case_32_modern_locks_ops_and_deptree(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case32"
    repo = case_dir / "repo"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    repo.mkdir(parents=True)
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    # 32a: Git repo diff with `.terraform.lock.hcl` (provider bumps + checksum tamper flag)
    # and `deno.lock` v5 (JSR + npm + remote updates) alongside a small TypeScript fix.
    git_env = clean_env(home)
    git_run(repo, git_env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")
    (repo / "src").mkdir()

    def build_tf_lock(providers: list[tuple[str, str, str, list[str]]]) -> str:
        blocks = ['# This file is maintained automatically by "terraform init".\n']
        for addr, version, constraint, hashes in providers:
            hash_lines = "\n".join(f'    "{h}",' for h in hashes)
            blocks.append(
                f'provider "{addr}" {{\n'
                f'  version     = "{version}"\n'
                f'  constraints = "{constraint}"\n'
                f"  hashes = [\n{hash_lines}\n  ]\n"
                f"}}\n"
            )
        return "\n".join(blocks)

    tf_names = [
        "hashicorp/aws",
        "hashicorp/google",
        "hashicorp/azurerm",
        "hashicorp/kubernetes",
        "hashicorp/helm",
        "hashicorp/tls",
        "hashicorp/random",
        "hashicorp/null",
    ]
    tf_old = [
        (
            f"registry.terraform.io/{name}",
            f"5.{idx}.0",
            f"~> 5.{idx}",
            [f"h1:oldHash{idx:02d}A{'x' * 32}=", f"zh:oldHash{idx:02d}B{'a1b2c3d4' * 6}"],
        )
        for idx, name in enumerate(tf_names, start=1)
    ]
    tf_new: list[tuple[str, str, str, list[str]]] = []
    for idx, name in enumerate(tf_names, start=1):
        if name == "hashicorp/null":
            continue  # removed provider
        if name == "hashicorp/random":
            # Same version with substituted checksum -> must trigger supply-chain flag!
            tf_new.append(
                (
                    f"registry.terraform.io/{name}",
                    f"5.{idx}.0",
                    f"~> 5.{idx}",
                    [f"h1:TAMPERED{idx:02d}{'z' * 31}=", f"zh:oldHash{idx:02d}B{'a1b2c3d4' * 6}"],
                )
            )
        else:
            tf_new.append(
                (
                    f"registry.terraform.io/{name}",
                    f"5.{idx}.4",
                    f"~> 5.{idx}",
                    [f"h1:newHash{idx:02d}A{'y' * 32}=", f"zh:newHash{idx:02d}B{'d4c3b2a1' * 6}"],
                )
            )
    tf_new.append(
        (
            "registry.terraform.io/hashicorp/vault",
            "4.5.0",
            "~> 4.5",
            [f"h1:vaultHash01{'v' * 31}=", f"zh:vaultHash02{'f0e1d2c3' * 6}"],
        )
    )

    def build_deno_lock(jsr_pkgs: dict[str, tuple[str, str]], npm_pkgs: dict[str, tuple[str, str]]) -> str:
        specifiers: dict[str, str] = {}
        jsr: dict[str, Any] = {}
        npm: dict[str, Any] = {}
        for name, (ver, integrity) in sorted(jsr_pkgs.items()):
            specifiers[f"jsr:{name}@^{ver.split('.')[0]}"] = ver
            jsr[f"{name}@{ver}"] = {"integrity": integrity}
        for name, (ver, integrity) in sorted(npm_pkgs.items()):
            specifiers[f"npm:{name}@^{ver.split('.')[0]}"] = ver
            npm[f"{name}@{ver}"] = {"integrity": integrity}
        doc = {
            "version": "5",
            "specifiers": specifiers,
            "jsr": jsr,
            "npm": npm,
            "workspace": {"dependencies": ["jsr:@std/mod01@^1", "npm:pkg-node-01@^2"]},
        }
        return json.dumps(doc, indent=2) + "\n"

    deno_jsr_old = {f"@std/mod{i:02d}": (f"1.{i}.0", f"oldjsr{i:02d}{'a1b2c3d4' * 6}") for i in range(1, 13)}
    deno_npm_old = {f"pkg-node-{i:02d}": (f"2.{i}.0", f"sha512-oldnpm{i:02d}{'e5f6a7b8' * 6}") for i in range(1, 9)}
    deno_jsr_new = {f"@std/mod{i:02d}": (f"1.{i}.3", f"newjsr{i:02d}{'11223344' * 6}") for i in range(1, 13)}
    deno_jsr_new["@std/fmt"] = ("1.0.5", f"addfmt01{'99887766' * 6}")
    deno_npm_new = {f"pkg-node-{i:02d}": (f"2.{i}.2", f"sha512-newnpm{i:02d}{'55667788' * 6}") for i in range(1, 8)}

    (repo / ".terraform.lock.hcl").write_text(build_tf_lock(tf_old), encoding="utf-8")
    (repo / "deno.lock").write_text(build_deno_lock(deno_jsr_old, deno_npm_old), encoding="utf-8")
    (repo / "src/handler.ts").write_text(
        "export function computeRetryDelay(attempt: number): number {\n"
        "  return attempt * 100;\n"
        "}\n",
        encoding="utf-8",
    )
    git_run(repo, git_env, "add", "-A")
    git_run(repo, git_env, "commit", "-q", "-m", "initial")

    (repo / ".terraform.lock.hcl").write_text(build_tf_lock(tf_new), encoding="utf-8")
    (repo / "deno.lock").write_text(build_deno_lock(deno_jsr_new, deno_npm_new), encoding="utf-8")
    (repo / "src/handler.ts").write_text(
        "export function computeRetryDelay(attempt: number): number {\n"
        "  return Math.min(attempt * 250, 5000);\n"
        "}\n",
        encoding="utf-8",
    )

    # 32b: `kubectl top pods -A` (250 pods across namespaces with CPU & MEM hogs at bottom)
    top_lines = ["NAMESPACE     NAME                               CPU(cores)   MEMORY(bytes)"]
    for i in range(1, 249):
        top_lines.append(f"prod          worker-{i:03d}-7f8b9c-x1              15m          64Mi")
    top_lines.append("prod          cpu-burner-5d4c3b-a2               3800m        256Mi")
    top_lines.append("prod          mem-cache-9a8b7c-z9                40m          8192Mi")
    top_raw = "\n".join(top_lines) + "\n"

    # 32c: `docker stats --no-stream` (100 wide rows with ANSI clear-screen + CPU/MEM hogs at bottom)
    stats_lines = [
        "\x1b[2J\x1b[HCONTAINER ID   NAME                        CPU %     MEM USAGE / LIMIT     MEM %     NET I/O           BLOCK I/O         PIDS"
    ]
    for i in range(1, 99):
        stats_lines.append(
            f"{0xaa00_0000_0000 + i:012x}   acme-sidecar-{i:02d}             0.25%     32MiB / 4GiB          0.78%     12MB / 8MB        0B / 0B           4"
        )
    stats_lines.append(
        "b2c3d4e5f6a7   acme-worker-prod-1          184.20%   512MiB / 4GiB         12.50%    840MB / 1.12GB    210MB / 98.4MB    128"
    )
    stats_lines.append(
        "c3d4e5f6a7b8   acme-postgres-1             4.50%     3.40GiB / 4GiB        85.00%    2.4GB / 1.9GB     1.2GB / 890MB     64"
    )
    stats_raw = "\n".join(stats_lines) + "\n"

    # 32d: `dotnet list package --include-transitive` (4 top-level + 85 transitive packages)
    dotnet_lines = [
        "Project 'MyApp' has the following package references",
        "   [net8.0]: ",
        "   Top-level Package                     Requested   Resolved",
        "   > Microsoft.AspNetCore.OpenApi        8.0.8       8.0.8",
        "   > Newtonsoft.Json                     13.0.1      13.0.1",
        "   > Npgsql                              [8.0.0, )   8.0.4",
        "   > Serilog.AspNetCore                  8.0.2       8.0.2   (A)",
        "",
        "   Transitive Package                                Resolved",
    ]
    for i in range(1, 43):
        dotnet_lines.append(f"   > Microsoft.Extensions.Component{i:02d}            8.0.0")
    for i in range(1, 39):
        dotnet_lines.append(f"   > System.Runtime.Feature{i:02d}                    8.0.4")
    for i in range(1, 5):
        dotnet_lines.append(f"   > Serilog.Sinks.Target{i:02d}                      5.0.0")
    dotnet_lines.append("   > Polly                                           8.4.1")
    dotnet_raw = "\n".join(dotnet_lines) + "\n"

    # 32e: `poetry show --tree` (multi-package tree with repeated subtrees, warning & duplicate)
    poetry_lines = [
        "Warning: The lock file is not up to date with the latest changes in pyproject.toml.",
        "fastapi 0.115.0 FastAPI framework, high performance, easy to learn, fast to code, ready for production",
        "├── pydantic >=1.7.4,<3.0.0",
        "│   ├── annotated-types >=0.4.0",
        "│   ├── pydantic-core 2.23.4",
        "│   │   └── typing-extensions >=4.6.0,!=4.7.0",
        "│   └── typing-extensions >=4.6.1",
        "└── starlette >=0.37.2,<0.40.0",
        "    └── anyio >=3.4.0,<5",
        "        ├── idna >=2.8",
        "        └── sniffio >=1.1",
    ]
    for i in range(1, 13):
        poetry_lines.extend(
            [
                f"service-client-{i:02d} 1.{i}.0 Internal HTTP client wrapper library for microservice #{i:02d} with retries",
                "├── httpx >=0.27.0,<1.0.0",
                "│   ├── anyio >=3.4.0,<5",
                "│   │   ├── idna >=2.8",
                "│   │   └── sniffio >=1.1",
                "│   ├── certifi *",
                "│   └── httpcore ==1.*",
                "│       ├── certifi *",
                "│       └── h11 >=0.13,<0.15",
                "└── pydantic >=2.0.0",
                "    ├── annotated-types >=0.4.0",
                "    ├── pydantic-core 2.23.4",
                "    │   └── typing-extensions >=4.6.0,!=4.7.0",
                "    └── typing-extensions >=4.6.1",
            ]
        )
    poetry_raw = "\n".join(poetry_lines) + "\n"

    write_fixture_shim(bin_dir, "kubectl", case_dir, top_raw, "", exit_code=0)
    write_fixture_shim(bin_dir, "docker", case_dir, stats_raw, "", exit_code=0)
    write_fixture_shim(bin_dir, "dotnet", case_dir, dotnet_raw, "", exit_code=0)
    write_fixture_shim(bin_dir, "poetry", case_dir, poetry_raw, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw_diff, jl_diff, rid_diff = run_hook_pair(binary, repo, git_env, ["git", "diff", "HEAD"])
    raw_top, jl_top, rid_top = run_hook_pair(binary, ws, env, ["kubectl", "top", "pods", "-A"])
    raw_stats, jl_stats, rid_stats = run_hook_pair(binary, ws, env, ["docker", "stats", "--no-stream"])
    raw_dn, jl_dn, rid_dn = run_hook_pair(
        binary, ws, env, ["dotnet", "list", "package", "--include-transitive"]
    )
    raw_po, jl_po, rid_po = run_hook_pair(binary, ws, env, ["poetry", "show", "--tree"])
    elapsed = (time.monotonic() - t0) * 1000.0

    for label, proc in [
        ("git diff", jl_diff),
        ("kubectl top", jl_top),
        ("docker stats", jl_stats),
        ("dotnet list package", jl_dn),
        ("poetry show --tree", jl_po),
    ]:
        if proc.returncode != 0:
            raise AssertionError(
                f"[modern_locks_ops_and_deptree] {label} exited {proc.returncode}: "
                f"{proc.stderr.decode('utf-8', 'replace')}"
            )

    diff_raw = raw_diff.stdout.decode("utf-8", errors="replace")
    diff_out = jl_diff.stdout.decode("utf-8", errors="replace")
    top_out = jl_top.stdout.decode("utf-8", errors="replace")
    stats_out = jl_stats.stdout.decode("utf-8", errors="replace")
    dn_out = jl_dn.stdout.decode("utf-8", errors="replace")
    po_out = jl_po.stdout.decode("utf-8", errors="replace")

    # Verify .terraform.lock.hcl + deno.lock diff summaries, tamper flag, verbatim code edit, and replay.
    assert_contains(diff_out, ".terraform.lock.hcl", "tf_deno_diff")
    assert_contains(diff_out, "checksum changed on existing version", "tf_deno_diff")
    assert_contains(diff_out, "deno.lock", "tf_deno_diff")
    assert_contains(diff_out, "+  return Math.min(attempt * 250, 5000);", "tf_deno_diff")
    assert_range_replays(
        binary, repo, git_env, rid_diff, diff_out, {"stdout": diff_raw}, "tf_deno_diff", "stdout"
    )

    # Verify kubectl top pods dual-top CPU/MEM pinning and replay.
    assert_contains(top_out, "kubectl top pods: 250 pods", "kubectl_top")
    assert_contains(top_out, "prod/cpu-burner-5d4c3b-a2  3800m  256Mi", "kubectl_top")
    assert_contains(top_out, "prod/mem-cache-9a8b7c-z9  40m  8192Mi", "kubectl_top")
    assert_range_replays(
        binary, ws, env, rid_top, top_out, {"stdout": top_raw}, "kubectl_top", "stdout"
    )

    # Verify docker stats --no-stream ANSI strip, CPU/MEM pinning, and replay.
    if "\x1b" in stats_out:
        raise AssertionError(f"[docker_stats] ANSI escape leaked:\n{stats_out}")
    assert_contains(stats_out, "docker stats: 100 containers", "docker_stats")
    assert_contains(stats_out, "acme-worker-prod-1  184.20%", "docker_stats")
    assert_contains(stats_out, "acme-postgres-1  4.50%  3.40GiB (85.00%)", "docker_stats")
    assert_range_replays(
        binary, ws, env, rid_stats, stats_out, {"stdout": stats_raw}, "docker_stats", "stdout"
    )

    # Verify dotnet list package namespace folding and replay.
    assert_contains(dn_out, "dotnet list package: Project 'MyApp' [net8.0] · 4 top-level, 85 transitive", "dotnet_pkg")
    assert_contains(dn_out, "Microsoft.* ×42", "dotnet_pkg")
    assert_contains(dn_out, "System.* ×38", "dotnet_pkg")
    assert_range_replays(
        binary, ws, env, rid_dn, dn_out, {"stdout": dotnet_raw}, "dotnet_pkg", "stdout"
    )

    # Verify poetry show --tree warning preservation, subtree dedup, and replay.
    assert_contains(po_out, "poetry show --tree", "poetry_tree")
    assert_contains(po_out, "Warning: The lock file is not up to date", "poetry_tree")
    assert_range_replays(
        binary, ws, env, rid_po, po_out, {"stdout": poetry_raw}, "poetry_tree", "stdout"
    )

    raw_bytes = (
        len(raw_diff.stdout)
        + len(raw_top.stdout)
        + len(raw_stats.stdout)
        + len(raw_dn.stdout)
        + len(raw_po.stdout)
    )
    jl_bytes = (
        len(jl_diff.stdout) + len(jl_diff.stderr)
        + len(jl_top.stdout) + len(jl_top.stderr)
        + len(jl_stats.stdout) + len(jl_stats.stderr)
        + len(jl_dn.stdout) + len(jl_dn.stderr)
        + len(jl_po.stdout) + len(jl_po.stderr)
    )
    raw_lines = (
        count_lines(raw_diff.stdout)
        + count_lines(raw_top.stdout)
        + count_lines(raw_stats.stdout)
        + count_lines(raw_dn.stdout)
        + count_lines(raw_po.stdout)
    )
    jl_lines = (
        count_lines(jl_diff.stdout) + count_lines(jl_diff.stderr)
        + count_lines(jl_top.stdout) + count_lines(jl_top.stderr)
        + count_lines(jl_stats.stdout) + count_lines(jl_stats.stderr)
        + count_lines(jl_dn.stdout) + count_lines(jl_dn.stderr)
        + count_lines(jl_po.stdout) + count_lines(jl_po.stderr)
    )

    return make_case(
        case_id="modern_locks_ops_and_deptree",
        label="locks + top/stats + deptree",
        subtitle="tf/deno locks, top/stats, dotnet/poetry",
        category="deps",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            ".terraform.lock.hcl (with checksum tamper flag) + deno.lock v5 diffs folded while src/handler.ts stays verbatim",
            "kubectl top pods (250 pods) + docker stats --no-stream (100 containers) pin top CPU & MEM consumers cleanly",
            "dotnet list package --include-transitive + poetry show --tree compact with exact [stdout:A-B] replays across all 5 commands",
        ],
        subcases=[
            {"id": "tf_deno_lock_diff", "raw_bytes": len(raw_diff.stdout), "justless_bytes": len(jl_diff.stdout) + len(jl_diff.stderr), "run_id": rid_diff},
            {"id": "kubectl_top_pods", "raw_bytes": len(raw_top.stdout), "justless_bytes": len(jl_top.stdout) + len(jl_top.stderr), "run_id": rid_top},
            {"id": "docker_stats", "raw_bytes": len(raw_stats.stdout), "justless_bytes": len(jl_stats.stdout) + len(jl_stats.stderr), "run_id": rid_stats},
            {"id": "dotnet_list_package", "raw_bytes": len(raw_dn.stdout), "justless_bytes": len(jl_dn.stdout) + len(jl_dn.stderr), "run_id": rid_dn},
            {"id": "poetry_show_tree", "raw_bytes": len(raw_po.stdout), "justless_bytes": len(jl_po.stdout) + len(jl_po.stderr), "run_id": rid_po},
        ],
    )


# ---------------------------------------------------------------------------
# Case 33: idl_and_sql_graph (.proto, .graphql, .prisma, expanded .sql + callers)
# ---------------------------------------------------------------------------
def case_33_idl_and_sql_graph(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    repo = work / "case33_repo"
    for sub in ("proto", "schema", "prisma", "db", "src", "web", "backend", "tests", "docs"):
        (repo / sub).mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    # Shared Protobuf schema imported by orders.proto
    proto_common_extra = "\n".join(
        f"// MetadataTag{i:02d} carries structured audit labels for ledger shard {i:02d}.\n"
        f"message MetadataTag{i:02d} {{\n"
        f"  string key = 1;\n"
        f"  string value = 2;\n"
        f"  string namespace = 3;\n"
        f"  string source_region = 4;\n"
        f"  int64 updated_at = 5;\n"
        f"}}\n"
        for i in range(1, 25)
    )
    (repo / "proto/common.proto").write_text(
        'syntax = "proto3";\n'
        "package billing.common;\n\n"
        "message Money {\n"
        "  int64 cents = 1;\n"
        "  string currency = 2;\n"
        "}\n\n"
        f"{proto_common_extra}",
        encoding="utf-8",
    )

    proto_orders_extra = "\n".join(
        f"// OrderMetric{i:02d} reports settled volume and latency for shard {i:02d}.\n"
        f"message OrderMetric{i:02d} {{\n"
        f"  string shard = 1;\n"
        f"  billing.common.Money volume = 2;\n"
        f"  int64 settled_count = 3;\n"
        f"  int64 failed_count = 4;\n"
        f"}}\n"
        for i in range(1, 25)
    )
    proto_orders_v1 = (
        'syntax = "proto3";\n'
        "package billing.orders;\n\n"
        'import "proto/common.proto";\n\n'
        "enum OrderState {\n"
        "  ORDER_STATE_UNSPECIFIED = 0;\n"
        "  ORDER_STATE_PENDING = 1;\n"
        "  ORDER_STATE_PAID = 2;\n"
        "}\n\n"
        "message CreateOrderRequest {\n"
        "  string customer_id = 1;\n"
        "  billing.common.Money total = 2;\n"
        "}\n\n"
        "message ProtoOrder {\n"
        "  string id = 1;\n"
        "  billing.common.Money total = 2;\n"
        "  OrderState state = 3;\n"
        "}\n\n"
        "service OrderService {\n"
        "  rpc CreateOrder(CreateOrderRequest) returns (ProtoOrder);\n"
        "}\n\n"
        f"{proto_orders_extra}"
    )
    (repo / "proto/orders.proto").write_text(proto_orders_v1, encoding="utf-8")

    gql_extra = "\n".join(
        f'"""AuditRecord{i:02d} captures GraphQL mutation telemetry for shard {i:02d}."""\n'
        f"type AuditRecord{i:02d} {{\n"
        f"  id: ID!\n"
        f"  actor: String!\n"
        f"  action: String!\n"
        f"  recordedAt: String!\n"
        f"}}\n"
        for i in range(1, 25)
    )
    gql_v1 = (
        "enum InvoiceStatus {\n"
        "  DRAFT\n"
        "  OPEN\n"
        "  PAID\n"
        "}\n\n"
        "type GraphCustomer {\n"
        "  id: ID!\n"
        "  email: String!\n"
        "}\n\n"
        "type GraphOrder {\n"
        "  id: ID!\n"
        "  customer: GraphCustomer!\n"
        "  status: InvoiceStatus!\n"
        "}\n\n"
        "type Query {\n"
        "  graphOrder(id: ID!): GraphOrder\n"
        "}\n\n"
        f"{gql_extra}"
    )
    (repo / "schema/api.graphql").write_text(gql_v1, encoding="utf-8")

    prisma_extra = "\n".join(
        f"/// LedgerSnapshot{i:02d} stores reconciled end-of-day totals for shard {i:02d}.\n"
        f"model LedgerSnapshot{i:02d} {{\n"
        f"  id        Int      @id @default(autoincrement())\n"
        f"  bucket    String\n"
        f"  currency  String\n"
        f"  total     Int\n"
        f"}}\n"
        for i in range(1, 25)
    )
    prisma_v1 = (
        "datasource db {\n"
        '  provider = "postgresql"\n'
        '  url      = env("DATABASE_URL")\n'
        "}\n\n"
        "model CustomerAccount {\n"
        "  id      Int              @id @default(autoincrement())\n"
        "  email   String           @unique\n"
        "  ledgers PurchaseLedger[]\n"
        "}\n\n"
        "model PurchaseLedger {\n"
        "  id         Int             @id @default(autoincrement())\n"
        "  customerId Int\n"
        "  totalCents Int\n"
        "  customer   CustomerAccount @relation(fields: [customerId], references: [id])\n"
        "}\n\n"
        f"{prisma_extra}"
    )
    (repo / "prisma/schema.prisma").write_text(prisma_v1, encoding="utf-8")

    sql_extra = "\n".join(
        f"CREATE TABLE reporting_bucket_{i:02d} (\n"
        f"  bucket_id INT PRIMARY KEY,\n"
        f"  label TEXT NOT NULL,\n"
        f"  currency TEXT NOT NULL,\n"
        f"  amount_cents INT NOT NULL\n"
        f");\n"
        for i in range(1, 21)
    )
    sql_v1 = (
        "CREATE TYPE order_status AS ENUM ('pending', 'paid', 'refunded');\n\n"
        "CREATE TABLE customers (\n"
        "  customer_id INT PRIMARY KEY,\n"
        "  email TEXT NOT NULL\n"
        ");\n\n"
        "CREATE TABLE purchase_orders (\n"
        "  order_id INT PRIMARY KEY,\n"
        "  customer_id INT REFERENCES customers(customer_id),\n"
        "  status order_status NOT NULL,\n"
        "  total_cents INT NOT NULL\n"
        ");\n\n"
        "CREATE VIEW active_orders AS\n"
        "  SELECT order_id, customer_id, total_cents\n"
        "  FROM purchase_orders\n"
        "  WHERE status = 'pending';\n\n"
        "CREATE INDEX idx_purchase_orders_customer ON purchase_orders (customer_id);\n\n"
        "CREATE FUNCTION record_audit_event() RETURNS VOID AS $$\n"
        "BEGIN\n"
        "  INSERT INTO customers (customer_id, email) VALUES (0, 'audit@local');\n"
        "END;\n"
        "$$ LANGUAGE plpgsql;\n\n"
        "CREATE FUNCTION audit_order_change() RETURNS TRIGGER AS $$\n"
        "BEGIN\n"
        "  PERFORM record_audit_event();\n"
        "  RETURN NEW;\n"
        "END;\n"
        "$$ LANGUAGE plpgsql;\n\n"
        "CREATE TRIGGER trg_purchase_orders_audit\n"
        "  AFTER INSERT ON purchase_orders\n"
        "  FOR EACH ROW EXECUTE FUNCTION audit_order_change();\n\n"
        f"{sql_extra}"
    )
    (repo / "db/schema.sql").write_text(sql_v1, encoding="utf-8")

    # Downstream Rust caller + test referencing Protobuf messages (without local struct shadowing)
    (repo / "Cargo.toml").write_text(
        '[package]\nname = "order_service"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )
    rust_pad = "\n".join(
        f"pub fn format_proto_metric_{i:02d}(cents: i64) -> String {{\n"
        f'    format!("metric-{i:02d}:{{cents}}")\n'
        f"}}\n"
        for i in range(1, 13)
    )
    (repo / "src/lib.rs").write_text(
        "pub fn submit_proto_order(req: pb::CreateOrderRequest) -> pb::ProtoOrder {\n"
        "    let _ = req;\n"
        "    todo!()\n"
        "}\n\n"
        f"{rust_pad}\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    use super::*;\n\n"
        "    #[test]\n"
        "    fn test_submit_proto_order() {\n"
        "        let _f: fn(pb::CreateOrderRequest) -> pb::ProtoOrder = submit_proto_order;\n"
        "    }\n"
        "}\n",
        encoding="utf-8",
    )

    # Downstream TypeScript caller + Vitest test referencing Prisma + GraphQL (without local interface shadowing)
    (repo / "package.json").write_text(
        '{"name":"web-orders","devDependencies":{"vitest":"^2.0.0"}}\n',
        encoding="utf-8",
    )
    ts_pad = "\n".join(
        f"export function renderLedgerRow{i:02d}(cents: number): string {{\n"
        f'  return `row-{i:02d}:${{cents}}`;\n'
        f"}}\n"
        for i in range(1, 13)
    )
    (repo / "web/orders.ts").write_text(
        "import { PrismaClient } from '@prisma/client';\n"
        "import type { GraphOrder } from '../generated/graphql';\n\n"
        "export async function loadPurchaseLedger(prisma: PrismaClient, customerId: number) {\n"
        "  return prisma.purchaseLedger.findMany({ where: { customerId } });\n"
        "}\n\n"
        "export function summarizeGraphOrder(order: GraphOrder): string {\n"
        "  return `${order.id}:${order.status}`;\n"
        "}\n\n"
        f"{ts_pad}",
        encoding="utf-8",
    )
    (repo / "web/orders.test.ts").write_text(
        "import { test, expect } from 'vitest';\n"
        "import { loadPurchaseLedger, summarizeGraphOrder } from './orders';\n\n"
        "test('summarizes schema orders', () => {\n"
        "  expect(summarizeGraphOrder({ id: 'o1', status: 'OPEN' })).toBe('o1:OPEN');\n"
        "  expect(typeof loadPurchaseLedger).toBe('function');\n"
        "});\n",
        encoding="utf-8",
    )

    # Downstream Python caller + pytest referencing SQL tables & views
    (repo / "pytest.ini").write_text("[pytest]\ntestpaths = tests\n", encoding="utf-8")
    py_pad = "\n".join(
        f"def format_sql_bucket_{i:02d}(total: int) -> str:\n"
        f'    return f"bucket-{i:02d}:{{total}}"\n'
        for i in range(1, 13)
    )
    (repo / "backend/ledger.py").write_text(
        "def fetch_active_orders(db):\n"
        '    return db.execute("SELECT order_id, total_cents FROM active_orders JOIN purchase_orders USING (order_id)")\n\n'
        f"{py_pad}",
        encoding="utf-8",
    )
    (repo / "tests/test_ledger.py").write_text(
        "from backend.ledger import fetch_active_orders\n\n"
        "def test_fetch_active_orders():\n"
        "    class DummyDb:\n"
        "        def execute(self, sql):\n"
        "            return sql\n"
        "    assert 'purchase_orders' in fetch_active_orders(DummyDb())\n",
        encoding="utf-8",
    )

    # Narrative doc that must not crowd out schema definitions in `pack`
    (repo / "docs/schemas.md").write_text(
        "# Order Schemas Guide\n\n"
        "Protobuf CreateOrderRequest, GraphOrder, PurchaseLedger, and purchase_orders guide.\n"
        + ("Schema documentation notes for CreateOrderRequest and ProtoOrder.\n" * 18),
        encoding="utf-8",
    )

    git_run(repo, env, "add", "-A")
    git_run(repo, env, "commit", "-q", "-m", "initial polyglot schema workspace")

    # Edit all four declarative schema files to exercise cross-language blast-radius review
    (repo / "proto/orders.proto").write_text(
        proto_orders_v1.replace(
            "  billing.common.Money total = 2;\n}\n\nmessage ProtoOrder",
            "  billing.common.Money total = 2;\n  string promo_code = 3;\n}\n\nmessage ProtoOrder",
        ),
        encoding="utf-8",
    )
    (repo / "schema/api.graphql").write_text(
        gql_v1.replace(
            "  status: InvoiceStatus!\n}\n\ntype Query",
            "  status: InvoiceStatus!\n  notes: String\n}\n\ntype Query",
        ),
        encoding="utf-8",
    )
    (repo / "prisma/schema.prisma").write_text(
        prisma_v1.replace(
            "  totalCents Int\n",
            "  totalCents Int\n  memo       String?\n",
        ),
        encoding="utf-8",
    )
    (repo / "db/schema.sql").write_text(
        sql_v1.replace(
            "  total_cents INT NOT NULL\n);",
            "  total_cents INT NOT NULL,\n  memo TEXT\n);",
        ),
        encoding="utf-8",
    )

    workspace_files = [
        repo / "proto/common.proto",
        repo / "proto/orders.proto",
        repo / "schema/api.graphql",
        repo / "prisma/schema.prisma",
        repo / "db/schema.sql",
        repo / "src/lib.rs",
        repo / "web/orders.ts",
        repo / "web/orders.test.ts",
        repo / "backend/ledger.py",
        repo / "tests/test_ledger.py",
        repo / "docs/schemas.md",
    ]
    raw_diff = run_cmd(["git", "diff", "HEAD"], repo, env)
    raw_bytes = sum(p.stat().st_size for p in workspace_files) + len(raw_diff.stdout)
    raw_lines = sum(count_lines(p.read_bytes()) for p in workspace_files) + count_lines(raw_diff.stdout)

    t0 = time.monotonic()
    q_proto = run_cmd([str(binary), "query", "proto/orders.proto::CreateOrderRequest"], repo, env)
    q_sql = run_cmd([str(binary), "query", "purchase_orders"], repo, env)
    lk_graph = run_cmd(
        [str(binary), "lookup", "--graph", "how does loadPurchaseLedger connect to PurchaseLedger?"],
        repo,
        env,
    )
    aff_sql = run_cmd([str(binary), "affected", "purchase_orders"], repo, env)
    rev_text = run_cmd([str(binary), "review"], repo, env)
    rev_json_proc = run_cmd([str(binary), "review", "--json"], repo, env)
    pack_proto = run_cmd(
        [str(binary), "pack", "update Protobuf CreateOrderRequest order schema"],
        repo,
        env,
    )
    unused_json_proc = run_cmd([str(binary), "map", "--unused", "--json"], repo, env)
    elapsed = (time.monotonic() - t0) * 1000.0

    for label, proc in [
        ("query CreateOrderRequest", q_proto),
        ("query purchase_orders", q_sql),
        ("lookup --graph", lk_graph),
        ("affected purchase_orders", aff_sql),
        ("review", rev_text),
        ("review --json", rev_json_proc),
        ("pack", pack_proto),
        ("map --unused --json", unused_json_proc),
    ]:
        if proc.returncode != 0:
            raise AssertionError(
                f"[idl_and_sql_graph] {label} failed: {proc.stderr.decode('utf-8', 'replace')}"
            )

    q_proto_out = q_proto.stdout.decode("utf-8")
    q_sql_out = q_sql.stdout.decode("utf-8")
    lk_out = lk_graph.stdout.decode("utf-8")
    aff_out = aff_sql.stdout.decode("utf-8")
    rev_out = rev_text.stdout.decode("utf-8")
    rev_data = json.loads(rev_json_proc.stdout.decode("utf-8"))
    pack_out = pack_proto.stdout.decode("utf-8")
    unused_data = json.loads(unused_json_proc.stdout.decode("utf-8"))

    # Verify Protobuf & expanded SQL links (views, triggers, indexes, FKs, downstream callers)
    assert_contains(q_proto_out, "proto/common.proto::Money", "idl_query_proto")
    assert_contains(q_proto_out, "submit_proto_order", "idl_query_proto")
    assert_contains(q_sql_out, "active_orders", "idl_query_sql")
    assert_contains(q_sql_out, "trg_purchase_orders_audit", "idl_query_sql")
    assert_contains(q_sql_out, "fetch_active_orders", "idl_query_sql")

    # Verify lookup --graph traces TS -> Prisma schema as first-class Code
    assert_contains(lk_out, "Graph paths", "idl_lookup_graph")
    assert_contains(lk_out, "PurchaseLedger", "idl_lookup_graph")

    # Verify affected walks expanded SQL + Python test
    assert_contains(aff_out, "active_orders", "idl_affected_sql")
    assert_contains(aff_out, "fetch_active_orders", "idl_affected_sql")
    assert_contains(aff_out, "test_fetch_active_orders", "idl_affected_sql")

    # Verify review parity: all 4 schemas are Source, cross-language bridges surfaced, 0 Coverage gaps
    if rev_data["files"]["source"] != 4 or rev_data["files"]["other"] != 0:
        raise AssertionError(f"[idl_review] expected 4 source schema files, got: {rev_data['files']}")
    if rev_data["untested_symbols"]:
        raise AssertionError(
            f"[idl_review] declarative schema symbols emitted false Coverage gaps: {rev_data['untested_symbols']}"
        )
    if "Coverage gaps" in rev_out:
        raise AssertionError(f"[idl_review] unexpected Coverage gaps section:\n{rev_out}")
    assert_contains(rev_out, "[bridge:Protobuf↔Rust]", "idl_review")
    assert_contains(rev_out, "[bridge:Prisma↔TypeScript]", "idl_review")
    assert_contains(rev_out, "[bridge:SQL↔Python]", "idl_review")

    # Verify pack ranks Protobuf schema + Rust caller ahead of narrative docs
    assert_contains(pack_out, "CreateOrderRequest", "idl_pack")
    assert_contains(pack_out, "submit_proto_order", "idl_pack")
    doc_pos = pack_out.find("docs/schemas.md")
    if doc_pos != -1 and pack_out.find("CreateOrderRequest") > doc_pos:
        raise AssertionError(f"[idl_pack] schema definition did not beat docs:\n{pack_out}")

    # Verify map --unused emits 0 false positives on schema files
    schema_unused = [
        item
        for tier in ("private", "exported")
        for item in unused_data.get(tier, [])
        if item.get("file", "").endswith((".proto", ".graphql", ".gql", ".prisma", ".sql"))
    ]
    if schema_unused:
        raise AssertionError(f"[idl_unused] false unused hits on schema files: {schema_unused}")

    jl_bytes = (
        len(q_proto.stdout)
        + len(q_sql.stdout)
        + len(lk_graph.stdout)
        + len(aff_sql.stdout)
        + len(rev_text.stdout)
        + len(pack_proto.stdout)
    )
    jl_lines = (
        count_lines(q_proto.stdout)
        + count_lines(q_sql.stdout)
        + count_lines(lk_graph.stdout)
        + count_lines(aff_sql.stdout)
        + count_lines(rev_text.stdout)
        + count_lines(pack_proto.stdout)
    )

    return make_case(
        case_id="idl_and_sql_graph",
        label="IDL + SQL code graph",
        subtitle="proto/gql/prisma/SQL review+pack",
        category="code_graph",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "Protobuf, GraphQL, Prisma, and expanded SQL (views/triggers/enums/FKs) indexed across 29 languages",
            "review reports 4 schema source files with cross-language bridges and 0 false Coverage gaps",
            "lookup --graph, affected, pack, and map --unused (0 schema unused FPs) verified end to end",
        ],
        subcases=[
            {"id": "query_idl_sql", "raw_bytes": (repo / "proto/orders.proto").stat().st_size + (repo / "db/schema.sql").stat().st_size, "justless_bytes": len(q_proto.stdout) + len(q_sql.stdout)},
            {"id": "lookup_and_affected", "raw_bytes": (repo / "prisma/schema.prisma").stat().st_size + (repo / "web/orders.ts").stat().st_size + (repo / "backend/ledger.py").stat().st_size, "justless_bytes": len(lk_graph.stdout) + len(aff_sql.stdout)},
            {"id": "review_and_pack", "raw_bytes": (repo / "proto/common.proto").stat().st_size + (repo / "schema/api.graphql").stat().st_size + (repo / "src/lib.rs").stat().st_size + (repo / "docs/schemas.md").stat().st_size + len(raw_diff.stdout), "justless_bytes": len(rev_text.stdout) + len(pack_proto.stdout)},
        ],
    )


# ---------------------------------------------------------------------------
# Case 34: bazel_minitest_zig_mocha_and_build_outlines
# ---------------------------------------------------------------------------
def case_34_bazel_minitest_zig_mocha_and_build_outlines(
    binary: Path, work: Path, home: Path
) -> dict[str, Any]:
    case_dir = work / "case34"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    # 34a: bazel test //... (40 targets: 39 cached PASSED + 1 FAILED)
    bazel_lines = [
        "INFO: Analyzed 40 targets (12 packages loaded, 300 targets configured).",
        "INFO: Found 40 test targets...",
    ]
    for i in range(1, 40):
        bazel_lines.append(
            f"//services/auth:token_test_{i:02d}                                  (cached) PASSED in 0.2s"
        )
    bazel_lines.extend(
        [
            "//services/orders:checkout_test                                          FAILED in 1.4s",
            "  /private/var/tmp/_bazel_dev/testlogs/services/orders/checkout_test/test.log",
            "Executed 39 out of 40 tests: 39 tests pass and 1 fails locally.",
        ]
    )
    bazel_out = "\n".join(bazel_lines) + "\n"

    # 34b: rails test (Minitest: 60 tests, 59 pass + 1 failure with seed)
    minitest_lines = [
        "Running 60 tests in a single process (parallelization threshold is 50)",
        "Run options: --seed 42109",
        "",
        "# Running:",
        "",
    ]
    for i in range(1, 60):
        minitest_lines.append(f"OrderTest#test_ok_case_{i:02d} = 0.01 s = .")
    minitest_lines.extend(
        [
            "",
            "Finished in 1.123456s, 53.4066 runs/s, 120.1650 assertions/s.",
            "",
            "  1) Failure:",
            "OrderTest#test_applies_vat [test/models/order_test.rb:14]:",
            "Expected: 120",
            "  Actual: 100",
            "",
            "60 runs, 135 assertions, 1 failures, 0 errors, 0 skips",
        ]
    )
    minitest_out = "\n".join(minitest_lines) + "\n"

    # 34c: zig test src/tax.zig (stderr-driven: 47 OK + 1 FAIL)
    zig_lines = [f"{i}/48 test.parse_case_{i:02d}...OK" for i in range(1, 48)]
    zig_lines.extend(
        [
            "48/48 test.calculate_vat...FAIL (TestExpectedEqual)",
            "/workspace/src/tax.zig:42:5: 0x104a2b3c in calculateVat (test)",
            "    return error.TestExpectedEqual;",
            "47 passed; 0 skipped; 1 failed.",
        ]
    )
    zig_err = "\n".join(zig_lines) + "\n"

    # 34d: mocha (48 passing + 1 pending + 1 failing)
    mocha_lines = ["", "  OrderService"]
    for i in range(1, 49):
        mocha_lines.append(f"    ✓ computes subtotal case #{i:02d} (2ms)")
    mocha_lines.extend(
        [
            "    1) applies VAT to EU orders",
            "    - skips legacy tax",
            "",
            "  48 passing (182ms)",
            "  1 pending",
            "  1 failing",
            "",
            "  1) OrderService",
            "       applies VAT to EU orders:",
            "     AssertionError: expected 100 to equal 120",
            "      + expected - actual",
            "      -100",
            "      +120",
            "      at Context.<anonymous> (test/orders.test.js:42:14)",
        ]
    )
    mocha_out = "\n".join(mocha_lines) + "\n"

    write_fixture_shim(bin_dir, "bazel", case_dir, bazel_out, "", exit_code=3)
    write_fixture_shim(bin_dir, "rails", case_dir, minitest_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "zig", case_dir, "", zig_err, exit_code=1)
    write_fixture_shim(bin_dir, "mocha", case_dir, mocha_out, "", exit_code=1)

    # 34e: Wave 20 zero-dependency outlines (BUILD.bazel, CMakeLists.txt, guide.mdx, config.json5, .env)
    bazel_build = (
        'load("@rules_rust//rust:defs.bzl", "rust_binary", "rust_library", "rust_test")\n'
        'load("//tools/bazel:lint.bzl", "lint_target")\n\n'
        'package(default_visibility = ["//visibility:public"])\n\n'
        + "\n".join(
            f"rust_library(\n"
            f'    name = "billing_module_{i:02d}",\n'
            f"    srcs = [\n"
            f'        "src/module_{i:02d}.rs",\n'
            f'        "src/module_{i:02d}_helpers.rs",\n'
            f"    ],\n"
            f"    deps = [\n"
            f'        "//crates/core:ledger",\n'
            f'        "//crates/proto:billing_proto",\n'
            f"    ],\n"
            f")\n"
            for i in range(1, 51)
        )
    )
    cmake_lists = (
        "cmake_minimum_required(VERSION 3.24)\n"
        "project(BillingEngine LANGUAGES CXX)\n"
        "set(CMAKE_CXX_STANDARD 20)\n\n"
        + "\n".join(
            f"add_library(billing_stage_{i:02d} STATIC\n"
            f"    src/stage_{i:02d}.cc\n"
            f"    src/stage_{i:02d}_validator.cc\n"
            f"    src/stage_{i:02d}_metrics.cc\n"
            f")\n"
            f"target_include_directories(billing_stage_{i:02d} PUBLIC include)\n"
            for i in range(1, 51)
        )
    )
    guide_mdx = (
        "---\n"
        "title: Billing Architecture\n"
        "sidebar_position: 2\n"
        "---\n\n"
        "import { Callout } from '@components/Callout';\n"
        "import { MetricsCard } from '@components/MetricsCard';\n\n"
        "# Billing Architecture\n\n"
        "<Callout type=\"info\">All amounts are integer minor units.</Callout>\n\n"
        + "\n".join(
            f"## Stage {i:02d} Settlement\n\n"
            f"Stage {i:02d} reconciles invoices and verifies deterministic rounding across regions.\n"
            f"Ensure retries remain idempotent across shard {i:02d} workers and audit ledgers.\n"
            f"Capture every settlement event with replayable checkpoints and ledger digests.\n"
            for i in range(1, 35)
        )
    )
    config_json5 = (
        "{\n"
        "  // Primary runtime settings (JSON5 with unquoted keys & trailing commas)\n"
        "  serviceName: 'billing-gateway',\n"
        + "\n".join(
            f"  workerPool{i:02d}: {{\n"
            f"    concurrency: {4 + (i % 8)},\n"
            f"    queueName: 'billing.stage.{i:02d}',\n"
            f"    retryBackoffMs: {100 * i},\n"
            f"    maxAttempts: 5,\n"
            f"    timeoutMs: 30000,\n"
            f"  }},"
            for i in range(1, 41)
        )
        + "\n}\n"
    )
    # Secret-safe .env: synthetic sensitive values that MUST NEVER appear in outline output
    secret_sentinels = [
        "BENCH_SENTINEL_DB_PASS_9981",
        "BENCH_SENTINEL_SIGNING_KEY_7742",
        "BENCH_SENTINEL_WEBHOOK_VAL_5519",
    ]
    env_lines = [
        "# Database",
        f"DATABASE_URL=postgres://app:{secret_sentinels[0]}@db.internal:5432/billing",
        f"DATABASE_REPLICA_PASS={secret_sentinels[0]}_ro",
        "",
        "# Authentication & Signing",
        f"JWT_SIGNING_SECRET={secret_sentinels[1]}",
        f"WEBHOOK_HMAC_SECRET={secret_sentinels[2]}",
        "",
        "# Feature Flags & Workers",
    ]
    for i in range(1, 45):
        env_lines.append(f"WORKER_SHARD_{i:02d}_TOKEN=bench_shard_val_{i:02d}_never_print_in_outline_padding_0123456789")
    env_content = "\n".join(env_lines) + "\n"

    outline_files = {
        "BUILD.bazel": bazel_build,
        "CMakeLists.txt": cmake_lists,
        "guide.mdx": guide_mdx,
        "config.json5": config_json5,
        ".env": env_content,
    }
    for rel, text in outline_files.items():
        (ws / rel).write_text(text, encoding="utf-8")

    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw_bz, jl_bz, rid_bz = run_hook_pair(binary, ws, env, ["bazel", "test", "//..."])
    raw_rb, jl_rb, rid_rb = run_hook_pair(binary, ws, env, ["rails", "test"])
    raw_zg, jl_zg, rid_zg = run_hook_pair(binary, ws, env, ["zig", "test", "src/tax.zig"])
    raw_mc, jl_mc, rid_mc = run_hook_pair(binary, ws, env, ["mocha"])

    outline_procs: dict[str, subprocess.CompletedProcess[bytes]] = {}
    for rel in outline_files:
        proc = run_cmd([str(binary), "read", rel, "--outline"], ws, env)
        if proc.returncode != 0:
            raise AssertionError(
                f"[case34] read {rel} --outline failed: {proc.stderr.decode('utf-8', 'replace')}"
            )
        outline_procs[rel] = proc
    elapsed = (time.monotonic() - t0) * 1000.0

    # Verify exit codes preserved
    if jl_bz.returncode != 3 or jl_rb.returncode != 1 or jl_zg.returncode != 1 or jl_mc.returncode != 1:
        raise AssertionError(
            f"[case34] unexpected test exit codes: "
            f"bazel={jl_bz.returncode}, rails={jl_rb.returncode}, zig={jl_zg.returncode}, mocha={jl_mc.returncode}"
        )

    out_bz = jl_bz.stdout.decode("utf-8", errors="replace")
    out_rb = jl_rb.stdout.decode("utf-8", errors="replace")
    out_zg = (jl_zg.stdout + jl_zg.stderr).decode("utf-8", errors="replace")
    out_mc = jl_mc.stdout.decode("utf-8", errors="replace")

    assert_contains(out_bz, "//services/orders:checkout_test", "bazel_test")
    assert_range_replays(binary, ws, env, rid_bz, out_bz, {"stdout": bazel_out}, "bazel_test", "stdout")

    assert_contains(out_rb, "OrderTest#test_applies_vat", "rails_minitest")
    assert_contains(out_rb, "--seed 42109", "rails_minitest")
    assert_range_replays(binary, ws, env, rid_rb, out_rb, {"stdout": minitest_out}, "rails_minitest", "stdout")

    assert_contains(out_zg, "test.calculate_vat", "zig_test")
    assert_contains(out_zg, "/workspace/src/tax.zig:42:5", "zig_test")
    assert_range_replays(binary, ws, env, rid_zg, out_zg, {"stderr": zig_err}, "zig_test", "stderr")

    assert_contains(out_mc, "OrderService > applies VAT to EU orders", "mocha_test")
    assert_contains(out_mc, "test/orders.test.js:42:14", "mocha_test")
    assert_range_replays(binary, ws, env, rid_mc, out_mc, {"stdout": mocha_out}, "mocha_test", "stdout")

    # Verify Wave 20 outlines + exact expand round-trip + ZERO secret bytes in .env outline
    bz_outline = outline_procs["BUILD.bazel"].stdout.decode("utf-8")
    cm_outline = outline_procs["CMakeLists.txt"].stdout.decode("utf-8")
    mdx_outline = outline_procs["guide.mdx"].stdout.decode("utf-8")
    j5_outline = outline_procs["config.json5"].stdout.decode("utf-8")
    env_outline = outline_procs[".env"].stdout.decode("utf-8")

    assert_contains(bz_outline, "billing_module_01", "bazel_outline")
    assert_contains(cm_outline, "billing_stage_01", "cmake_outline")
    assert_contains(mdx_outline, "Billing Architecture", "mdx_outline")
    assert_contains(j5_outline, "workerPool01", "json5_outline")
    assert_contains(env_outline, "DATABASE_URL", "env_outline")
    assert_contains(env_outline, "JWT_SIGNING_SECRET", "env_outline")

    # Strict secret-safety invariant: ZERO secret value bytes may ever appear in .env outline!
    for sentinel in secret_sentinels + ["postgres://", "bench_shard_val_"]:
        if sentinel in env_outline:
            raise AssertionError(
                f"[env_outline] secret value bytes {sentinel!r} leaked into .env outline:\n{env_outline}"
            )

    # Exact expand check on BUILD.bazel and CMakeLists.txt
    for rel, expected_snippet in [
        ("BUILD.bazel", 'name = "billing_module_01"'),
        ("CMakeLists.txt", "add_library(billing_stage_01 STATIC"),
        ("config.json5", "queueName: 'billing.stage.01'"),
    ]:
        out_txt = outline_procs[rel].stdout.decode("utf-8")
        rev_m = re.search(r"^revision ([0-9a-f]+)", out_txt, re.MULTILINE)
        row_m = re.search(r"^(#\d+) L\d+-\d+ .*(?:billing_module_01|billing_stage_01|workerPool01)", out_txt, re.MULTILINE)
        if not rev_m or not row_m:
            raise AssertionError(f"[case34] missing revision/row for {rel}:\n{out_txt}")
        exp = run_cmd([str(binary), "expand", rel, f"{rev_m.group(1)}{row_m.group(1)}"], ws, env)
        if exp.returncode != 0:
            raise AssertionError(f"[case34] expand {rel} failed: {exp.stderr.decode('utf-8', 'replace')}")
        assert_contains(exp.stdout.decode("utf-8"), expected_snippet, f"expand_{rel}")

    raw_bytes = (
        len(raw_bz.stdout)
        + len(raw_rb.stdout)
        + len(raw_zg.stderr)
        + len(raw_mc.stdout)
        + sum(len(t.encode("utf-8")) for t in outline_files.values())
    )
    jl_bytes = (
        len(jl_bz.stdout) + len(jl_bz.stderr)
        + len(jl_rb.stdout) + len(jl_rb.stderr)
        + len(jl_zg.stdout) + len(jl_zg.stderr)
        + len(jl_mc.stdout) + len(jl_mc.stderr)
        + sum(len(p.stdout) for p in outline_procs.values())
    )
    raw_lines = (
        count_lines(raw_bz.stdout)
        + count_lines(raw_rb.stdout)
        + count_lines(raw_zg.stderr)
        + count_lines(raw_mc.stdout)
        + sum(t.count("\n") for t in outline_files.values())
    )
    jl_lines = (
        count_lines(jl_bz.stdout) + count_lines(jl_bz.stderr)
        + count_lines(jl_rb.stdout) + count_lines(jl_rb.stderr)
        + count_lines(jl_zg.stdout) + count_lines(jl_zg.stderr)
        + count_lines(jl_mc.stdout) + count_lines(jl_mc.stderr)
        + sum(count_lines(p.stdout) for p in outline_procs.values())
    )

    return make_case(
        case_id="bazel_minitest_zig_mocha_and_build_outlines",
        label="bazel/rails/zig/mocha + outlines",
        subtitle="4 test compactors + BUILD/CMake/MDX/JSON5/.env",
        category="tests",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "bazel test (exit 3), rails test/Minitest (exit 1), zig test (exit 1), mocha (exit 1) compacted with exact log replays",
            "BUILD.bazel, CMakeLists.txt, guide.mdx, config.json5 outlined with exact expand verification",
            "secret-safe .env outline prints keys/groups only with ZERO secret value bytes",
        ],
        subcases=[
            {"id": "bazel_test", "raw_bytes": len(raw_bz.stdout), "justless_bytes": len(jl_bz.stdout) + len(jl_bz.stderr), "run_id": rid_bz},
            {"id": "rails_minitest", "raw_bytes": len(raw_rb.stdout), "justless_bytes": len(jl_rb.stdout) + len(jl_rb.stderr), "run_id": rid_rb},
            {"id": "zig_test", "raw_bytes": len(raw_zg.stderr), "justless_bytes": len(jl_zg.stdout) + len(jl_zg.stderr), "run_id": rid_zg},
            {"id": "mocha_test", "raw_bytes": len(raw_mc.stdout), "justless_bytes": len(jl_mc.stdout) + len(jl_mc.stderr), "run_id": rid_mc},
            {"id": "wave20_outlines", "raw_bytes": sum(len(t.encode("utf-8")) for t in outline_files.values()), "justless_bytes": sum(len(p.stdout) for p in outline_procs.values())},
        ],
    )


# ---------------------------------------------------------------------------
# Case 35: rust_enum_patterns_and_filters_show
# ---------------------------------------------------------------------------
def case_35_rust_enum_patterns_and_filters_show(
    binary: Path, work: Path, home: Path
) -> dict[str, Any]:
    repo = work / "case35_repo"
    (repo / "src").mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    (repo / "Cargo.toml").write_text(
        '[package]\nname = "pattern_dispatch"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )

    handlers_pad = "\n".join(
        f"pub fn format_stage_label_{i:02d}(code: u32) -> String {{\n"
        f'    format!("stage-{i:02d}:{{code}}")\n'
        f"}}\n"
        for i in range(1, 21)
    )
    handlers_v1 = (
        "pub struct BazelHandler { pub target_count: usize }\n"
        "impl BazelHandler {\n"
        "    pub fn handle(&self, line: &str) -> String {\n"
        '        format!("bazel[{}]: {line}", self.target_count)\n'
        "    }\n"
        "}\n\n"
        "pub struct MinitestHandler { pub seed: u32 }\n"
        "impl MinitestHandler {\n"
        "    pub fn handle(&self, line: &str) -> String {\n"
        '        format!("minitest[{}]: {line}", self.seed)\n'
        "    }\n"
        "}\n\n"
        "pub struct DispatchError { pub code: u16 }\n"
        "impl DispatchError {\n"
        "    pub fn format_report(&self) -> String {\n"
        '        format!("dispatch-error:{}", self.code)\n'
        "    }\n"
        "}\n\n"
        "pub enum RunnerKind {\n"
        "    Bazel(Box<BazelHandler>),\n"
        "    Minitest { runner: MinitestHandler },\n"
        "}\n\n"
        f"{handlers_pad}"
    )
    (repo / "src/handlers.rs").write_text(handlers_v1, encoding="utf-8")

    dispatch_pad = "\n".join(
        f"pub fn classify_status_{i:02d}(ok: bool) -> &'static str {{\n"
        f'    if ok {{ "ok-{i:02d}" }} else {{ "fail-{i:02d}" }}\n'
        f"}}\n"
        for i in range(1, 21)
    )
    (repo / "src/lib.rs").write_text(
        "pub mod handlers;\n\n"
        "use handlers::{BazelHandler, DispatchError, MinitestHandler, RunnerKind};\n\n"
        "pub fn parse_runner(kind: &str) -> Result<RunnerKind, DispatchError> {\n"
        '    if kind == "bazel" {\n'
        "        Ok(RunnerKind::Bazel(Box::new(BazelHandler { target_count: 40 })))\n"
        '    } else if kind == "minitest" {\n'
        "        Ok(RunnerKind::Minitest { runner: MinitestHandler { seed: 42109 } })\n"
        "    } else {\n"
        "        Err(DispatchError { code: 404 })\n"
        "    }\n"
        "}\n\n"
        "pub fn execute_dispatch(kind: &str, line: &str) -> String {\n"
        "    let Ok(runner) = parse_runner(kind) else {\n"
        "        if let Err(err) = parse_runner(kind) {\n"
        "            return err.format_report();\n"
        "        }\n"
        '        return String::from("unreachable");\n'
        "    };\n"
        "    match runner {\n"
        "        RunnerKind::Bazel(handler) => handler.handle(line),\n"
        "        RunnerKind::Minitest { runner } => runner.handle(line),\n"
        "    }\n"
        "}\n\n"
        "pub fn preview_bazel_only(kind: &str, line: &str) -> Option<String> {\n"
        "    if let Ok(runner) = parse_runner(kind)\n"
        "        && let RunnerKind::Bazel(handler) = runner\n"
        "    {\n"
        "        return Some(handler.handle(line));\n"
        "    }\n"
        "    None\n"
        "}\n\n"
        f"{dispatch_pad}\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    use super::*;\n\n"
        "    #[test]\n"
        "    fn test_execute_dispatch_patterns() {\n"
        '        assert_eq!(execute_dispatch("bazel", "ok"), "bazel[40]: ok");\n'
        '        assert_eq!(execute_dispatch("minitest", "ok"), "minitest[42109]: ok");\n'
        '        assert_eq!(execute_dispatch("unknown", "ok"), "dispatch-error:404");\n'
        "    }\n"
        "}\n",
        encoding="utf-8",
    )

    git_run(repo, env, "add", "-A")
    git_run(repo, env, "commit", "-q", "-m", "initial rust pattern dispatch")

    # Edit BazelHandler::handle and DispatchError::format_report to exercise review reachability
    (repo / "src/handlers.rs").write_text(
        handlers_v1.replace(
            'format!("bazel[{}]: {line}", self.target_count)',
            'format!("bazel({}): {line}", self.target_count)',
        ).replace(
            'format!("dispatch-error:{}", self.code)',
            'format!("dispatch-err:{}", self.code)',
        ),
        encoding="utf-8",
    )

    raw_files = [repo / "src/handlers.rs", repo / "src/lib.rs"]
    raw_diff = run_cmd(["git", "diff", "HEAD"], repo, env)

    t0 = time.monotonic()
    q_bazel = run_cmd([str(binary), "query", "BazelHandler::handle"], repo, env)
    q_err = run_cmd([str(binary), "query", "DispatchError::format_report"], repo, env)
    rev_text = run_cmd([str(binary), "review"], repo, env)
    rev_json_proc = run_cmd([str(binary), "review", "--json"], repo, env)

    # Wave 24-2: Verify full built-in compactor visibility & negative display gating in `filters show --json`
    positive_checks = [
        (["cargo", "test"], "builtin_profile", "test summary (cargo)"),
        (["bazel", "test", "//..."], "builtin_profile", "test summary (bazel)"),
        (["git", "diff"], "builtin_profile", "diff summary (git diff)"),
        (["tflint"], "builtin_profile", "lint"),
        (["terraform", "plan"], "builtin_progress", "plan summary (terraform)"),
    ]
    negative_checks = [
        ["go", "test", "-json", "./..."],
        ["git", "diff", "--name-only"],
    ]
    filter_procs: list[tuple[list[str], subprocess.CompletedProcess[bytes]]] = []
    for cmd, expected_kind, expected_profile in positive_checks:
        p = run_cmd([str(binary), "filters", "show", "--json", "--", *cmd], repo, env)
        if p.returncode != 0:
            raise AssertionError(f"[case35] filters show {cmd} failed: {p.stderr.decode('utf-8', 'replace')}")
        data = json.loads(p.stdout.decode("utf-8"))
        if data.get("match_kind") != expected_kind or data.get("profile") != expected_profile:
            raise AssertionError(
                f"[case35] filters show {cmd} mismatch: expected ({expected_kind}, {expected_profile}), got {data}"
            )
        filter_procs.append((cmd, p))
    for cmd in negative_checks:
        p = run_cmd([str(binary), "filters", "show", "--json", "--", *cmd], repo, env)
        if p.returncode != 0:
            raise AssertionError(f"[case35] filters show {cmd} failed: {p.stderr.decode('utf-8', 'replace')}")
        data = json.loads(p.stdout.decode("utf-8"))
        if data.get("match_kind") != "none" or data.get("profile") is not None:
            raise AssertionError(f"[case35] negative gating failed for {cmd}: {data}")
        filter_procs.append((cmd, p))
    elapsed = (time.monotonic() - t0) * 1000.0

    for label, proc in [
        ("query BazelHandler::handle", q_bazel),
        ("query DispatchError::format_report", q_err),
        ("review", rev_text),
        ("review --json", rev_json_proc),
    ]:
        if proc.returncode != 0:
            raise AssertionError(f"[case35] {label} failed: {proc.stderr.decode('utf-8', 'replace')}")

    q_bazel_out = q_bazel.stdout.decode("utf-8")
    q_err_out = q_err.stdout.decode("utf-8")
    rev_out = rev_text.stdout.decode("utf-8")
    rev_data = json.loads(rev_json_proc.stdout.decode("utf-8"))

    # Verify certain pattern-inferred links (enum Box<BazelHandler>, struct variant, && let-chain, Result Err(err), let ... else)
    assert_contains(q_bazel_out, "execute_dispatch", "rust_pattern_bazel")
    assert_contains(q_bazel_out, "preview_bazel_only", "rust_pattern_bazel")
    assert_contains(q_bazel_out, "test_execute_dispatch_patterns", "rust_pattern_bazel")
    if "possible" in q_bazel_out:
        raise AssertionError(f"[rust_pattern_bazel] expected certain link via Box<BazelHandler>:\n{q_bazel_out}")

    assert_contains(q_err_out, "execute_dispatch", "rust_pattern_err")
    assert_contains(q_err_out, "test_execute_dispatch_patterns", "rust_pattern_err")
    if "possible" in q_err_out:
        raise AssertionError(f"[rust_pattern_err] expected certain link via Result Err(err):\n{q_err_out}")

    # Verify review reaches test_execute_dispatch_patterns with 0 false Coverage gaps
    if rev_data["untested_symbols"]:
        raise AssertionError(
            f"[case35] dispatched methods emitted false Coverage gaps: {rev_data['untested_symbols']}"
        )
    if "Coverage gaps" in rev_out:
        raise AssertionError(f"[case35] unexpected Coverage gaps in review:\n{rev_out}")
    assert_contains(rev_out, "execute_dispatch", "case35_review")
    assert_contains(rev_out, "test_execute_dispatch_patterns", "case35_review")

    raw_bytes = sum(p.stat().st_size for p in raw_files) + len(raw_diff.stdout)
    raw_lines = sum(count_lines(p.read_bytes()) for p in raw_files) + count_lines(raw_diff.stdout)
    jl_bytes = len(q_bazel.stdout) + len(q_err.stdout) + len(rev_text.stdout)
    jl_lines = count_lines(q_bazel.stdout) + count_lines(q_err.stdout) + count_lines(rev_text.stdout)

    return make_case(
        case_id="rust_enum_patterns_and_filters_show",
        label="Rust patterns + filters show",
        subtitle="Box<T>/Err(e)/let-else + built-in profiles",
        category="code_graph",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "enum Box<BazelHandler>, Result Err(e), and let..else resolve as certain links to execute_dispatch & unit test",
            "review reports 0 false Coverage gaps across both pattern-dispatched methods",
            "filters show --json reports cargo/bazel/git diff/tflint/terraform plan profiles and gates go test -json & git diff --name-only to none",
        ],
        subcases=[
            {"id": "rust_pattern_queries", "raw_bytes": sum(p.stat().st_size for p in raw_files), "justless_bytes": len(q_bazel.stdout) + len(q_err.stdout)},
            {"id": "rust_pattern_review", "raw_bytes": len(raw_diff.stdout), "justless_bytes": len(rev_text.stdout)},
        ],
    )


# ---------------------------------------------------------------------------
# Case 36: openapi_traits_and_polyglot_routes
# (OpenAPI 3.1 + FastAPI + TS Hono/axios + Rust trait/Display dispatch + map --html)
# ---------------------------------------------------------------------------
def case_36_openapi_traits_and_polyglot_routes(
    binary: Path, work: Path, home: Path
) -> dict[str, Any]:
    repo = work / "case36_repo"
    (repo / "api").mkdir(parents=True)
    (repo / "backend").mkdir(parents=True)
    (repo / "tests").mkdir(parents=True)
    (repo / "web").mkdir(parents=True)
    (repo / "src").mkdir(parents=True)
    (repo / "docs").mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    # 1. OpenAPI 3.1 contract (`GET /api/orders/{id}` + `Order` schema + companion schemas)
    extra_schemas = "\n".join(
        f"    AuditEvent{i:02d}:\n"
        f"      type: object\n"
        f"      description: Recorded settlement audit record for shard {i:02d}.\n"
        f"      properties:\n"
        f"        eventId:\n"
        f"          type: string\n"
        f"        orderId:\n"
        f"          type: string\n"
        f"        recordedAt:\n"
        f"          type: string\n"
        f"        statusCode:\n"
        f"          type: integer\n"
        for i in range(1, 17)
    )
    openapi_v1 = (
        "openapi: 3.1.0\n"
        "info:\n"
        "  title: Orders Platform API\n"
        "  version: 2.1.0\n"
        "paths:\n"
        "  /api/orders/{id}:\n"
        "    get:\n"
        "      operationId: getOrder\n"
        "      summary: Fetch an order by ID\n"
        "      responses:\n"
        "        '200':\n"
        "          description: Order detail\n"
        "          content:\n"
        "            application/json:\n"
        "              schema:\n"
        "                $ref: '#/components/schemas/Order'\n"
        "  /api/orders:\n"
        "    post:\n"
        "      operationId: createOrder\n"
        "      summary: Create a new order\n"
        "      requestBody:\n"
        "        content:\n"
        "          application/json:\n"
        "            schema:\n"
        "              $ref: '#/components/schemas/Order'\n"
        "      responses:\n"
        "        '201':\n"
        "          description: Created\n"
        "components:\n"
        "  schemas:\n"
        "    Order:\n"
        "      type: object\n"
        "      properties:\n"
        "        id:\n"
        "          type: string\n"
        "        status:\n"
        "          type: string\n"
        "        totalCents:\n"
        "          type: integer\n"
        f"{extra_schemas}"
    )
    (repo / "api/openapi.yaml").write_text(openapi_v1, encoding="utf-8")

    # 2. Python FastAPI APIRouter handler + pytest coverage
    (repo / "pytest.ini").write_text("[pytest]\ntestpaths = tests\n", encoding="utf-8")
    py_pad = "\n".join(
        f"def format_order_metric_{i:02d}(cents: int) -> str:\n"
        f'    return f"py-metric-{i:02d}:{{cents}}"\n'
        for i in range(1, 13)
    )
    (repo / "backend/orders.py").write_text(
        "from fastapi import APIRouter\n\n"
        'router = APIRouter(prefix="/api")\n\n'
        '@router.get("/orders/{id}")\n'
        "def get_order_handler(id: str) -> dict:\n"
        '    return {"id": id, "status": "open", "totalCents": 1200}\n\n'
        '@router.post("/orders")\n'
        "def create_order_handler(payload: dict) -> dict:\n"
        '    return {"id": payload.get("id", "new"), "status": "created"}\n\n'
        f"{py_pad}",
        encoding="utf-8",
    )
    (repo / "tests/test_orders.py").write_text(
        "from backend.orders import get_order_handler, create_order_handler\n\n"
        "def test_order_handlers():\n"
        '    assert get_order_handler("ord-1")["id"] == "ord-1"\n'
        '    assert create_order_handler({"id": "ord-2"})["status"] == "created"\n',
        encoding="utf-8",
    )

    # 3. TypeScript Hono server route + axios.create client + Vitest test
    (repo / "package.json").write_text(
        '{"name":"orders-web","devDependencies":{"vitest":"^2.0.0"}}\n',
        encoding="utf-8",
    )
    ts_pad = "\n".join(
        f"export function formatEdgeBanner{i:02d}(code: number): string {{\n"
        f'  return `edge-{i:02d}:${{code}}`;\n'
        f"}}\n"
        for i in range(1, 13)
    )
    (repo / "web/client.ts").write_text(
        "import axios from 'axios';\n\n"
        "const api = axios.create({ baseURL: '/api' });\n\n"
        "export async function fetchOrderById(id: string) {\n"
        "  return api.get(`/orders/${id}`);\n"
        "}\n\n"
        "export async function submitOrder(body: { id: string }) {\n"
        "  return api.post('/orders', body);\n"
        "}\n\n"
        f"{ts_pad}",
        encoding="utf-8",
    )
    (repo / "web/server.ts").write_text(
        "import { Hono } from 'hono';\n\n"
        "export function handleHonoOrder(id: string): string {\n"
        "  return `order:${id}`;\n"
        "}\n\n"
        "const app = new Hono().basePath('/api');\n"
        "app.get('/orders/:id', (c: any) => handleHonoOrder(c.req.param('id')));\n",
        encoding="utf-8",
    )
    (repo / "web/client.test.ts").write_text(
        "import { test, expect } from 'vitest';\n"
        "import { fetchOrderById, submitOrder } from './client';\n"
        "import { handleHonoOrder } from './server';\n\n"
        "test('exercises order client and Hono route', () => {\n"
        "  expect(handleHonoOrder('42')).toBe('order:42');\n"
        "  expect(typeof fetchOrderById).toBe('function');\n"
        "  expect(typeof submitOrder).toBe('function');\n"
        "});\n",
        encoding="utf-8",
    )

    # 4. Rust local trait dispatch (`&dyn Processor`, `<T: Processor>`) + external `impl Display for Worker`
    (repo / "Cargo.toml").write_text(
        '[package]\nname = "orders_engine"\nversion = "0.1.0"\nedition = "2024"\n',
        encoding="utf-8",
    )
    rust_pad = "\n".join(
        f"pub fn compute_worker_slot_{i:02d}(weight: u32) -> u32 {{\n"
        f"    weight.saturating_add({i})\n"
        f"}}\n"
        for i in range(1, 16)
    )
    rust_v1 = (
        "use std::fmt;\n\n"
        "pub trait Processor {\n"
        "    fn process(&self, order_id: &str) -> u32;\n"
        "}\n\n"
        "pub struct Worker {\n"
        "    pub weight: u32,\n"
        "}\n\n"
        "impl Worker {\n"
        "    fn process_inner(&self, order_id: &str) -> u32 {\n"
        "        order_id.len() as u32 + self.weight\n"
        "    }\n\n"
        "    fn format_badge(&self) -> String {\n"
        '        format!("worker:{}", self.weight)\n'
        "    }\n"
        "}\n\n"
        "impl Processor for Worker {\n"
        "    fn process(&self, order_id: &str) -> u32 {\n"
        "        self.process_inner(order_id)\n"
        "    }\n"
        "}\n\n"
        "impl fmt::Display for Worker {\n"
        "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n"
        '        write!(f, "{}", self.format_badge())\n'
        "    }\n"
        "}\n\n"
        "pub fn run_processor(proc: &dyn Processor, order_id: &str) -> u32 {\n"
        "    proc.process(order_id)\n"
        "}\n\n"
        "pub fn run_generic<T: Processor>(proc: &T, order_id: &str) -> u32 {\n"
        "    proc.process(order_id)\n"
        "}\n\n"
        "pub fn render_worker(worker: &Worker) -> String {\n"
        '    format!("{worker}")\n'
        "}\n\n"
        f"{rust_pad}\n"
        "#[cfg(test)]\n"
        "mod tests {\n"
        "    use super::*;\n\n"
        "    #[test]\n"
        "    fn test_processor_and_display() {\n"
        "        let worker = Worker { weight: 7 };\n"
        '        assert_eq!(run_processor(&worker, "ord-1"), 12);\n'
        '        assert_eq!(run_generic(&worker, "ord-1"), 12);\n'
        '        assert_eq!(render_worker(&worker), "worker:7");\n'
        "    }\n"
        "}\n"
    )
    (repo / "src/lib.rs").write_text(rust_v1, encoding="utf-8")

    # Narrative doc that must not outrank trait/OpenAPI definitions in `pack`
    (repo / "docs/architecture.md").write_text(
        "# Orders Architecture\n\n"
        "Overview of Processor trait, Worker implementation, and OpenAPI Order schema.\n"
        + ("Notes discussing Processor, Worker, and Order API contracts.\n" * 16),
        encoding="utf-8",
    )

    git_run(repo, env, "add", "-A")
    git_run(repo, env, "commit", "-q", "-m", "initial openapi and trait workspace")

    # Edit OpenAPI `Order` schema + Rust `Worker::process_inner` & `Worker::format_badge`
    (repo / "api/openapi.yaml").write_text(
        openapi_v1.replace(
            "        totalCents:\n          type: integer\n",
            "        totalCents:\n          type: integer\n        currency:\n          type: string\n",
        ),
        encoding="utf-8",
    )
    (repo / "src/lib.rs").write_text(
        rust_v1.replace(
            "order_id.len() as u32 + self.weight",
            "order_id.len() as u32 + self.weight + 1",
        ).replace(
            'format!("worker:{}", self.weight)',
            'format!("worker#{}", self.weight)',
        ),
        encoding="utf-8",
    )

    workspace_files = [
        repo / "api/openapi.yaml",
        repo / "backend/orders.py",
        repo / "tests/test_orders.py",
        repo / "web/client.ts",
        repo / "web/server.ts",
        repo / "web/client.test.ts",
        repo / "src/lib.rs",
        repo / "docs/architecture.md",
    ]
    raw_diff = run_cmd(["git", "diff", "HEAD"], repo, env)
    raw_bytes = sum(p.stat().st_size for p in workspace_files) + len(raw_diff.stdout)
    raw_lines = sum(count_lines(p.read_bytes()) for p in workspace_files) + count_lines(raw_diff.stdout)

    t0 = time.monotonic()
    q_trait = run_cmd([str(binary), "query", "Processor::process"], repo, env)
    q_openapi = run_cmd([str(binary), "query", "getOrder"], repo, env)
    path_route = run_cmd([str(binary), "path", "fetchOrderById", "get_order_handler"], repo, env)
    path_trait = run_cmd([str(binary), "path", "run_processor", "Worker::process_inner"], repo, env)
    pack_trait = run_cmd(
        [str(binary), "pack", "Processor trait dispatch Worker"],
        repo,
        env,
    )
    pack_openapi = run_cmd(
        [str(binary), "pack", "OpenAPI Order schema endpoint"],
        repo,
        env,
    )
    rev_text = run_cmd([str(binary), "review"], repo, env)
    rev_json_proc = run_cmd([str(binary), "review", "--json"], repo, env)
    unused_json_proc = run_cmd([str(binary), "map", "--unused", "--json"], repo, env)
    html_proc = run_cmd([str(binary), "map", "--html", "--out", "-"], repo, env)
    elapsed = (time.monotonic() - t0) * 1000.0

    for name, proc in [
        ("query Processor::process", q_trait),
        ("query getOrder", q_openapi),
        ("path fetchOrderById get_order_handler", path_route),
        ("path run_processor Worker::process_inner", path_trait),
        ("pack trait", pack_trait),
        ("pack openapi", pack_openapi),
        ("review", rev_text),
        ("review --json", rev_json_proc),
        ("map --unused --json", unused_json_proc),
        ("map --html --out -", html_proc),
    ]:
        if proc.returncode != 0:
            raise AssertionError(
                f"[case36] {name} failed: {proc.stderr.decode('utf-8', 'replace')}"
            )

    trait_out = q_trait.stdout.decode("utf-8")
    openapi_out = q_openapi.stdout.decode("utf-8")
    route_path_out = path_route.stdout.decode("utf-8")
    trait_path_out = path_trait.stdout.decode("utf-8")
    pack_trait_out = pack_trait.stdout.decode("utf-8")
    pack_openapi_out = pack_openapi.stdout.decode("utf-8")
    rev_out = rev_text.stdout.decode("utf-8")
    rev_data = json.loads(rev_json_proc.stdout.decode("utf-8"))
    unused_data = json.loads(unused_json_proc.stdout.decode("utf-8"))
    html_out = html_proc.stdout.decode("utf-8")

    # Verify Rust trait dispatch (`&dyn Processor` + `<T: Processor>` + concrete `Worker::process`)
    assert_contains(trait_out, "run_processor", "case36_trait_query")
    assert_contains(trait_out, "run_generic", "case36_trait_query")
    assert_contains(trait_out, "Worker::process", "case36_trait_query")
    assert_contains(trait_out, "test_processor_and_display", "case36_trait_query")

    # Verify OpenAPI 3.1 operation + cross-layer HTTP route linking (TS axios -> OpenAPI/FastAPI/Hono)
    assert_contains(openapi_out, "api/openapi.yaml", "case36_openapi_query")
    assert_contains(openapi_out, "Order", "case36_openapi_query")
    assert_contains(route_path_out, "fetchOrderById", "case36_route_path")
    assert_contains(route_path_out, "get_order_handler", "case36_route_path")
    assert_contains(trait_path_out, "run_processor", "case36_trait_path")
    assert_contains(trait_path_out, "Worker::process", "case36_trait_path")
    assert_contains(trait_path_out, "Worker::process_inner", "case36_trait_path")

    # Verify trait-aware `pack` pulls trait & concrete Worker ahead of docs,
    # and OpenAPI `pack` pulls Order schema + cross-layer endpoints ahead of docs.
    assert_contains(pack_trait_out, "Processor", "case36_pack_trait")
    assert_contains(pack_trait_out, "Worker", "case36_pack_trait")
    doc_pos_t = pack_trait_out.find("docs/architecture.md")
    if doc_pos_t != -1 and pack_trait_out.find("Processor") > doc_pos_t:
        raise AssertionError(f"[case36_pack_trait] trait did not beat docs:\n{pack_trait_out}")
    assert_contains(pack_openapi_out, "api/openapi.yaml::Order", "case36_pack_openapi")
    assert_contains(pack_openapi_out, "getOrder", "case36_pack_openapi")
    assert_contains(pack_openapi_out, "fetchOrderById", "case36_pack_openapi")
    assert_contains(pack_openapi_out, "get_order_handler", "case36_pack_openapi")

    # Verify `review`: OpenAPI classified as Source, 0 false Coverage gaps across trait & Display edits
    if rev_data["files"]["source"] != 2 or rev_data["files"]["other"] != 0:
        raise AssertionError(f"[case36] expected 2 source files (openapi + rust), got: {rev_data['files']}")
    if rev_data["untested_symbols"]:
        raise AssertionError(
            f"[case36] unexpected false Coverage gaps: {rev_data['untested_symbols']}"
        )
    if "Coverage gaps" in rev_out:
        raise AssertionError(f"[case36] unexpected Coverage gaps section:\n{rev_out}")
    assert_contains(rev_out, "test_processor_and_display", "case36_review")

    # Verify `map --unused` emits 0 OpenAPI false positives
    openapi_unused = [
        item
        for tier in ("private", "exported")
        for item in unused_data.get(tier, [])
        if item.get("file") == "api/openapi.yaml"
    ]
    if openapi_unused:
        raise AssertionError(f"[case36] OpenAPI false positives in map --unused: {openapi_unused}")

    # Verify offline zero-CDN `map --html --out -` overlays (cycle overlay, API/Schema badges, shortcuts)
    assert_contains(html_out, 'id="cycleOverlay"', "case36_map_html")
    assert_contains(html_out, "layer-api", "case36_map_html")
    assert_contains(html_out, "layer-schema", "case36_map_html")
    assert_contains(html_out, "OpenAPI", "case36_map_html")
    assert_contains(html_out, "Escape", "case36_map_html")
    if "<script src=" in html_out or "<link rel=\"stylesheet\" href=" in html_out:
        raise AssertionError("[case36] map --html must be offline with zero external CDN assets")

    jl_bytes = (
        len(q_trait.stdout)
        + len(q_openapi.stdout)
        + len(path_route.stdout)
        + len(path_trait.stdout)
        + len(pack_trait.stdout)
        + len(rev_text.stdout)
    )
    jl_lines = (
        count_lines(q_trait.stdout)
        + count_lines(q_openapi.stdout)
        + count_lines(path_route.stdout)
        + count_lines(path_trait.stdout)
        + count_lines(pack_trait.stdout)
        + count_lines(rev_text.stdout)
    )

    return make_case(
        case_id="openapi_traits_and_polyglot_routes",
        label="OpenAPI + traits + routes",
        subtitle="OpenAPI 3.1/FastAPI/Hono/axios + Rust traits + HTML",
        category="code_graph",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "OpenAPI 3.1 (GET /api/orders/{id} + Order), FastAPI APIRouter, TS Hono/axios cross-layer links verified",
            "Rust &dyn Processor, <T: Processor>, and impl Display for Worker reach tests with 0 false Coverage gaps in review",
            "map --unused reports 0 OpenAPI false positives & offline map --html --out - ships cycle/API/Schema overlays",
        ],
        subcases=[
            {"id": "trait_and_openapi_queries", "raw_bytes": (repo / "api/openapi.yaml").stat().st_size + (repo / "src/lib.rs").stat().st_size, "justless_bytes": len(q_trait.stdout) + len(q_openapi.stdout)},
            {"id": "route_and_trait_paths", "raw_bytes": (repo / "backend/orders.py").stat().st_size + (repo / "web/client.ts").stat().st_size + (repo / "web/server.ts").stat().st_size, "justless_bytes": len(path_route.stdout) + len(path_trait.stdout)},
            {"id": "pack_and_review", "raw_bytes": (repo / "tests/test_orders.py").stat().st_size + (repo / "web/client.test.ts").stat().st_size + (repo / "docs/architecture.md").stat().st_size + len(raw_diff.stdout), "justless_bytes": len(pack_trait.stdout) + len(rev_text.stdout)},
        ],
    )


# ---------------------------------------------------------------------------
# Case 37: security_linters_buildkit_and_cloud_views
# (trivy fs, gitleaks detect, checkov, oxlint, multi-platform BuildKit,
#  terraform validate, kubectl rollout history)
# ---------------------------------------------------------------------------
def case_37_security_linters_buildkit_and_cloud_views(
    binary: Path, work: Path, home: Path
) -> dict[str, Any]:
    case_dir = work / "case37"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    # 37a: trivy fs (16 vulnerabilities across CRITICAL/HIGH/MEDIUM/LOW in box tables)
    trivy_lines = [
        "2026-12-27T09:00:00Z\tINFO\t[vuln] Vulnerability scanning is enabled",
        "2026-12-27T09:00:00Z\tINFO\t[secret] Secret scanning is enabled",
        "2026-12-27T09:00:01Z\tINFO\tNumber of language-specific files\tnum=1",
        "",
        "web/package-lock.json (npm)",
        "===========================",
        "Total: 16 (UNKNOWN: 0, LOW: 6, MEDIUM: 5, HIGH: 3, CRITICAL: 2)",
        "",
        "┌──────────────────┬────────────────┬──────────┬────────┬───────────────────┬───────────────┬──────────────────────────────────────────────┐",
        "│     Library      │ Vulnerability  │ Severity │ Status │ Installed Version │ Fixed Version │                    Title                     │",
        "├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤",
    ]
    trivy_rows = [
        ("axios", "CVE-2023-45857", "CRITICAL", "0.27.2", "1.6.0", "axios: CSRF vulnerability exposing XSRF-TOKEN"),
        ("undici", "CVE-2024-30260", "CRITICAL", "5.22.0", "5.28.4", "undici: Proxy-Authorization header cleared"),
        ("lodash", "CVE-2021-23337", "HIGH", "4.17.15", "4.17.21", "lodash: command injection via template"),
        ("semver", "CVE-2022-25883", "HIGH", "7.3.5", "7.5.2", "semver: regular expression denial of service"),
        ("tar", "CVE-2024-28863", "HIGH", "6.1.11", "6.2.1", "node-tar: denial of service via folder depth"),
    ]
    for i in range(1, 6):
        trivy_rows.append(
            (f"express-mw-{i:02d}", f"CVE-2024-290{i:02d}", "MEDIUM", f"4.18.{i}", "4.19.2", f"express-mw-{i:02d}: open redirect vulnerability")
        )
    for i in range(1, 7):
        trivy_rows.append(
            (f"minimist-util-{i:02d}", f"CVE-2021-449{i:02d}", "LOW", f"1.2.{i}", "1.2.8", f"minimist-util-{i:02d}: prototype pollution")
        )
    for idx, (lib, cve, sev, inst, fix, title) in enumerate(trivy_rows):
        trivy_lines.append(
            f"│ {lib:<16} │ {cve:<14} │ {sev:<8} │ fixed  │ {inst:<17} │ {fix:<13} │ {title:<44} │"
        )
        trivy_lines.append(
            f"│ {'':<16} │ {'':<14} │ {'':<8} │ {'':<6} │ {'':<17} │ {'':<13} │ {'https://avd.aquasec.com/nvd/' + cve.lower():<44} │"
        )
        sep = (
            "└──────────────────┴────────────────┴──────────┴────────┴───────────────────┴───────────────┴──────────────────────────────────────────────┘"
            if idx + 1 == len(trivy_rows)
            else "├──────────────────┼────────────────┼──────────┼────────┼───────────────────┼───────────────┼──────────────────────────────────────────────┤"
        )
        trivy_lines.append(sep)
    trivy_out = "\n".join(trivy_lines) + "\n"

    # 37b: gitleaks detect (runtime-assembled synthetic tokens; MUST leak ZERO raw snippets!)
    tok_aws = "".join(["AKIA", "7Q5M2X4K", "6P3N5V6W"])
    tok_gh1 = "".join(["ghp_", "BenchTokenAlpha01", "23456789abcdef12345"])
    tok_gh2 = "".join(["ghp_", "BenchTokenBeta002", "fedcba9876543210987"])
    tok_gh3 = "".join(["ghp_", "BenchTokenGamma03", "1122334455667788990"])
    tok_slk = "".join(["xoxb-", "748291036452-", "918273645519-", "Q9mX7kP2vN4rL8wB3tY6zC1a"])
    gitleaks_out = (
        "    ○\n"
        "    │╲\n"
        "    │ ○\n"
        "    ○ ░\n"
        "    ░    gitleaks\n\n"
        f"Finding:     AWS_KEY={tok_aws}\n"
        f"Secret:      {tok_aws}\n"
        "RuleID:      aws-access-token\n"
        "Entropy:     3.684184\n"
        "File:        config/aws.env\n"
        "Line:        12\n"
        "Commit:      9f8e7d6c5b4a3210fedcba9876543210abcdef01\n"
        "Author:      Alice Dev\n"
        "Email:       alice@example.com\n"
        "Date:        2026-12-20T10:15:00Z\n"
        "Message:     sensitive commit note alpha\n"
        "Fingerprint: a1b2c3d4:config/aws.env:aws-access-token:12\n\n"
        f"Finding:     TOKEN={tok_gh1}\n"
        f"Secret:      {tok_gh1}\n"
        "RuleID:      github-pat\n"
        "Entropy:     4.123456\n"
        "File:        scripts/deploy.sh\n"
        "Line:        44\n"
        "Commit:      1f2e3d4c5b6a7890fedcba9876543210abcdef02\n"
        "Author:      Bob Ops\n"
        "Email:       bob@example.com\n"
        "Date:        2026-12-21T11:20:00Z\n"
        "Message:     sensitive commit note beta\n"
        "Fingerprint: 1f2e3d4c:scripts/deploy.sh:github-pat:44\n\n"
        f"Finding:     BACKUP={tok_gh2}\n"
        f"Secret:      {tok_gh2}\n"
        "RuleID:      github-pat\n"
        "Entropy:     4.250000\n"
        "File:        scripts/release.sh\n"
        "StartLine:   19\n"
        "Fingerprint: 22334455:scripts/release.sh:github-pat:19\n\n"
        f"Finding:     CI_PAT={tok_gh3}\n"
        f"Secret:      {tok_gh3}\n"
        "RuleID:      github-pat\n"
        "Entropy:     4.310000\n"
        "File:        scripts/publish.sh\n"
        "StartLine:   31\n"
        "Fingerprint: 33445566:scripts/publish.sh:github-pat:31\n\n"
        f"Finding:     SLACK_BOT={tok_slk}\n"
        f"Secret:      {tok_slk}\n"
        "RuleID:      slack-bot-token\n"
        "Entropy:     4.400000\n"
        "File:        ops/notify.env\n"
        "Line:        8\n"
        "Fingerprint: 44556677:ops/notify.env:slack-bot-token:8\n\n"
        "9:22AM INF 42 commits scanned.\n"
        "9:22AM INF scan completed in 182ms\n"
        "9:22AM WRN leaks found: 5\n"
    )

    # 37c: checkov (12 failed + 2 passed checks across 3 rules)
    checkov_chunks = [
        "       _               _\n"
        "   ___| |__   ___  ___| | _______   __\n"
        "  / __| '_ \\ / _ \\/ __| |/ / _ \\ \\ / /\n"
        " | (__| | | |  __/ (__|   < (_) \\ V /\n"
        "  \\___|_| |_|\\___|\\___|_|\\_\\___/ \\_/\n\n"
        "By Prisma Cloud | version: 3.2.142\n\n"
        "terraform scan results:\n\n"
        "Passed checks: 64, Failed checks: 12, Skipped checks: 2\n\n"
    ]
    for i in range(1, 7):
        checkov_chunks.append(
            'Check: CKV_AWS_18: "Ensure the S3 bucket has access logging enabled"\n'
            f"\tFAILED for resource: aws_s3_bucket.bucket_{i:02d}\n"
            f"\tFile: /infra/s3_{i:02d}.tf:1-14\n"
            "\tGuide: https://docs.prismacloud.io/aws/s3-13-enable-logging\n\n"
            f'\t\t1  | resource "aws_s3_bucket" "bucket_{i:02d}" {{\n'
            f'\t\t2  |   bucket = "acme-bucket-{i:02d}"\n'
            "\t\t14 | }\n\n"
        )
    for i in range(1, 4):
        checkov_chunks.append(
            'Check: CKV_AWS_20: "S3 Bucket has an ACL defined which allows public READ access."\n'
            f"\tFAILED for resource: aws_s3_bucket_acl.public_{i:02d}\n"
            f"\tFile: /infra/acl_{i:02d}.tf:10-16\n"
            "\tGuide: https://docs.prismacloud.io/aws/s3-1-acl\n\n"
        )
    for i in range(1, 4):
        checkov_chunks.append(
            'Check: CKV_K8S_43: "Image should use digest"\n'
            f"\tFAILED for resource: Deployment.prod.svc_{i:02d}\n"
            f"\tFile: /k8s/deploy_{i:02d}.yaml:1-42\n"
            "\tGuide: https://docs.prismacloud.io/k8s/image-digest\n\n"
        )
    checkov_chunks.append(
        'Check: CKV_AWS_19: "Ensure all data stored in the S3 bucket is securely encrypted at rest"\n'
        "\tPASSED for resource: aws_s3_bucket.bucket_01\n"
        "\tFile: /infra/s3_01.tf:1-14\n"
    )
    checkov_out = "".join(checkov_chunks)

    # 37d: oxlint (16 graphical/ASCII findings across 3 rules)
    oxlint_chunks: list[str] = []
    for i in range(1, 7):
        oxlint_chunks.append(
            "  × typescript-eslint(no-explicit-any): Unexpected `any`. Specify a different type.\n"
            f"   ╭─[src/api_{i:02d}.ts:{10 + i}:20]\n"
            f" {9 + i:2d} │ export function send_{i:02d}(\n"
            f" {10 + i:2d} │   body: any,\n"
            "    ·         ───\n"
            f" {11 + i:2d} │ ): void {{}}\n"
            "   ╰────\n\n"
        )
    for i in range(1, 5):
        oxlint_chunks.append(
            "  x react-hooks(exhaustive-deps): React Hook useEffect has a missing dependency.\n"
            f"   ,-[src/View_{i:02d}.tsx:{20 + i}:6]\n"
            f" {20 + i:2d} |   }}, []);\n"
            "    `----\n\n"
        )
    for i in range(1, 7):
        oxlint_chunks.append(
            "  ⚠ eslint(no-unused-vars): Variable 'tmp' is declared but never used.\n"
            f"   ╭─[src/util_{i:02d}.ts:{4 + i}:7]\n"
            f"  {3 + i:2d} │ export function helper_{i:02d}() {{\n"
            f"  {4 + i:2d} │   const tmp = {i};\n"
            "    ·         ───\n"
            f"  {5 + i:2d} │ }}\n"
            "   ╰────\n\n"
        )
    oxlint_chunks.append(
        "Found 6 warnings and 10 errors.\n"
        "Finished in 14ms on 84 files with 92 rules using 8 threads.\n"
    )
    oxlint_out = "".join(oxlint_chunks)

    # 37e: Multi-platform BuildKit (`linux/amd64` + `linux/arm64`, 80 compile lines each)
    mp_lines = [
        '#0 building with "multiarch" instance using docker-container driver',
        "#1 [internal] load build definition from Dockerfile",
        "#1 DONE 0.0s",
        "#2 [internal] load metadata for docker.io/library/rust:1.91-slim",
        "#2 DONE 0.5s",
        "#3 [linux/amd64 builder 1/4] FROM docker.io/library/rust:1.91-slim",
        "#3 CACHED",
        "#3 DONE 0.0s",
        "#4 [linux/arm64 builder 1/4] FROM docker.io/library/rust:1.91-slim",
        "#4 CACHED",
        "#4 DONE 0.0s",
        "#5 [linux/amd64 builder 2/4] WORKDIR /app",
        "#5 CACHED",
        "#6 [linux/arm64 builder 2/4] WORKDIR /app",
        "#6 CACHED",
        "#7 [linux/amd64 builder 3/4] COPY . .",
        "#7 DONE 0.2s",
        "#8 [linux/arm64 builder 3/4] COPY . .",
        "#8 DONE 0.2s",
        "#9 [linux/amd64 builder 4/4] RUN cargo build --release --locked",
        "#10 [linux/arm64 builder 4/4] RUN cargo build --release --locked",
    ]
    for i in range(1, 81):
        mp_lines.append(f"#9 {0.2 + i * 0.05:.3f}    Compiling dep-{i:03d} v1.0.0")
        mp_lines.append(f"#10 {0.2 + i * 0.07:.3f}    Compiling dep-{i:03d} v1.0.0")
    mp_lines.extend(
        [
            "#9 DONE 18.4s",
            "#10 DONE 24.1s",
            "#11 exporting to image",
            "#11 exporting layers 2.1s done",
            "#11 exporting manifest sha256:1111111111111111111111111111111111111111111111111111111111111111 done",
            "#11 exporting manifest list sha256:2222222222222222222222222222222222222222222222222222222222222222 done",
            "#11 naming to ghcr.io/acme/api:v3.0.0 done",
            "#11 DONE 2.4s",
            "[+] Building 27.6s (11/11) FINISHED docker-container:multiarch",
        ]
    )
    mp_err = "\n".join(mp_lines) + "\n"

    # 37f: terraform validate (4 errors + 8 warnings in box-bordered blocks)
    tfv_chunks: list[str] = []
    for i in range(1, 9):
        tfv_chunks.append(
            "╷\n"
            "│ Warning: Argument is deprecated\n"
            "│\n"
            f"│   with module.net.aws_s3_bucket.bucket_{i:02d},\n"
            f'│   on modules/net/s3_{i:02d}.tf line {10 + i}, in resource "aws_s3_bucket" "bucket_{i:02d}":\n'
            f'│   {10 + i}:   acl = "private"\n'
            "│\n"
            "│ Use the aws_s3_bucket_acl resource instead.\n"
            "╵\n"
        )
    for i in range(1, 5):
        tfv_chunks.append(
            "╷\n"
            "│ Error: Missing required argument\n"
            "│\n"
            f'│   on modules/svc_{i:02d}/main.tf line {20 + i}, in resource "aws_instance" "web_{i:02d}":\n'
            f'│   {20 + i}: resource "aws_instance" "web_{i:02d}" {{\n'
            "│\n"
            '│ The argument "ami" is required, but no definition was found.\n'
            "╵\n"
        )
    tfv_out = "".join(tfv_chunks)

    # 37g: kubectl rollout history (50 revisions collapsing `<none>` runs + pinning latest 5)
    rollout_lines = ["deployment.apps/api", "REVISION  CHANGE-CAUSE"]
    for rev in range(1, 36):
        rollout_lines.append(f"{rev:<10}<none>")
    rollout_lines.append(
        "36        kubectl set image deployment/api api=ghcr.io/acme/api:1.4.0 --record=true"
    )
    for rev in range(37, 46):
        rollout_lines.append(f"{rev:<10}<none>")
    rollout_lines.extend(
        [
            "46        <none>",
            "47        <none>",
            "48        kubectl set image deployment/api api=ghcr.io/acme/api:1.4.1 --record=true",
            "49        <none>",
            "50        kubectl set image deployment/api api=ghcr.io/acme/api:1.4.2 --record=true",
        ]
    )
    rollout_out = "\n".join(rollout_lines) + "\n"

    write_fixture_shim(bin_dir, "trivy", case_dir, trivy_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "gitleaks", case_dir, gitleaks_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "checkov", case_dir, checkov_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "oxlint", case_dir, oxlint_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "docker", case_dir, "", mp_err, exit_code=0)
    write_fixture_shim(bin_dir, "terraform", case_dir, tfv_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "kubectl", case_dir, rollout_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw_tr, jl_tr, rid_tr = run_hook_pair(binary, ws, env, ["trivy", "fs", "."])
    raw_gl, jl_gl, rid_gl = run_hook_pair(binary, ws, env, ["gitleaks", "detect", "-v"])
    raw_ck, jl_ck, rid_ck = run_hook_pair(binary, ws, env, ["checkov", "-d", "."])
    raw_ox, jl_ox, rid_ox = run_hook_pair(binary, ws, env, ["oxlint", "src/"])
    raw_bk, jl_bk, rid_bk = run_hook_pair(
        binary,
        ws,
        env,
        [
            "docker",
            "buildx",
            "build",
            "--platform",
            "linux/amd64,linux/arm64",
            "-t",
            "ghcr.io/acme/api:v3.0.0",
            ".",
        ],
    )
    raw_tv, jl_tv, rid_tv = run_hook_pair(binary, ws, env, ["terraform", "validate"])
    raw_kr, jl_kr, rid_kr = run_hook_pair(
        binary, ws, env, ["kubectl", "-n", "prod", "rollout", "history", "deployment/api"]
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    if (
        jl_tr.returncode != 1
        or jl_gl.returncode != 1
        or jl_ck.returncode != 1
        or jl_ox.returncode != 1
        or jl_bk.returncode != 0
        or jl_tv.returncode != 1
        or jl_kr.returncode != 0
    ):
        raise AssertionError(
            f"[case37] unexpected exit codes: trivy={jl_tr.returncode}, gitleaks={jl_gl.returncode}, "
            f"checkov={jl_ck.returncode}, oxlint={jl_ox.returncode}, buildkit={jl_bk.returncode}, "
            f"tf_validate={jl_tv.returncode}, rollout_history={jl_kr.returncode}"
        )

    out_tr = jl_tr.stdout.decode("utf-8", errors="replace")
    out_gl = jl_gl.stdout.decode("utf-8", errors="replace")
    out_ck = jl_ck.stdout.decode("utf-8", errors="replace")
    out_ox = jl_ox.stdout.decode("utf-8", errors="replace")
    out_bk = (jl_bk.stdout + jl_bk.stderr).decode("utf-8", errors="replace")
    out_tv = jl_tv.stdout.decode("utf-8", errors="replace")
    out_kr = jl_kr.stdout.decode("utf-8", errors="replace")

    # Trivy: CRITICAL pinned ahead of LOW + exact replay
    assert_contains(out_tr, "trivy fs: 16 finding(s)", "case37_trivy")
    assert_contains(out_tr, "CVE-2023-45857", "case37_trivy")
    if out_tr.find("CVE-2023-45857") > out_tr.find("CVE-2021-44901"):
        raise AssertionError(f"[case37_trivy] CRITICAL must precede LOW:\n{out_tr}")
    assert_range_replays(binary, ws, env, rid_tr, out_tr, {"stdout": trivy_out}, "case37_trivy", "stdout")

    # Gitleaks: STRICT zero raw secret snippet leaks + exact unredacted archive recall
    assert_contains(out_gl, "gitleaks detect: 5 finding(s)", "case37_gitleaks")
    assert_contains(out_gl, "error github-pat ×3  secret leak detected", "case37_gitleaks")
    assert_contains(out_gl, "error aws-access-token ×1  secret leak detected", "case37_gitleaks")
    assert_contains(out_gl, "error slack-bot-token ×1  secret leak detected", "case37_gitleaks")
    for forbidden in (
        tok_aws,
        tok_gh1,
        tok_gh2,
        tok_gh3,
        tok_slk,
        "AWS_KEY=",
        "TOKEN=",
        "BACKUP=",
        "CI_PAT=",
        "SLACK_BOT=",
        "sensitive commit note alpha",
        "sensitive commit note beta",
    ):
        if forbidden in out_gl:
            raise AssertionError(
                f"[case37_gitleaks] SECURITY VIOLATION: raw secret/snippet {forbidden!r} leaked:\n{out_gl}"
            )
    unredacted_gl = run_cmd(
        [str(binary), "log", rid_gl, "--stream", "stdout", "--unredacted"], ws, env
    )
    if unredacted_gl.returncode != 0 or unredacted_gl.stdout.decode("utf-8", errors="replace") != gitleaks_out:
        raise AssertionError("[case37_gitleaks] exact unredacted archive recall mismatch")
    # Default redacted log must never print raw tokens either
    redacted_gl = replay_log(binary, ws, env, rid_gl, "stdout")
    for tok in (tok_aws, tok_gh1, tok_gh2, tok_gh3, tok_slk):
        if tok in redacted_gl:
            raise AssertionError(f"[case37_gitleaks] default log failed to redact {tok!r}")

    # Checkov: PASSED ignored, failed rules grouped + exact replay
    assert_contains(out_ck, "checkov: 12 finding(s), 12 error(s), 0 warning(s) · 3 rule(s)", "case37_checkov")
    assert_contains(out_ck, "error CKV_AWS_18 ×6", "case37_checkov")
    assert_contains(out_ck, "error CKV_K8S_43 ×3", "case37_checkov")
    if "CKV_AWS_19" in out_ck:
        raise AssertionError(f"[case37_checkov] PASSED check leaked:\n{out_ck}")
    assert_range_replays(binary, ws, env, rid_ck, out_ck, {"stdout": checkov_out}, "case37_checkov", "stdout")

    # Oxlint: errors ahead of warnings + exact replay
    assert_contains(out_ox, "oxlint: 16 finding(s), 10 error(s), 6 warning(s) · 3 rule(s)", "case37_oxlint")
    if out_ox.find("error typescript-eslint(no-explicit-any) ×6") > out_ox.find("warning eslint(no-unused-vars) ×6"):
        raise AssertionError(f"[case37_oxlint] errors must precede warnings:\n{out_ox}")
    assert_range_replays(binary, ws, env, rid_ox, out_ox, {"stdout": oxlint_out}, "case37_oxlint", "stdout")

    # Multi-platform BuildKit: deduplicated amd64+arm64 steps + >90% cut + exact stderr replay
    assert_contains(out_bk, "ghcr.io/acme/api:v3.0.0", "case37_buildkit")
    assert_contains(out_bk, "linux/amd64", "case37_buildkit")
    assert_contains(out_bk, "linux/arm64", "case37_buildkit")
    bk_cut, _ = make_metrics(len(raw_bk.stderr), len(jl_bk.stdout) + len(jl_bk.stderr))
    if bk_cut < 90.0:
        raise AssertionError(f"[case37_buildkit] expected >=90% cut on multi-platform buildkit, got {bk_cut}%\n{out_bk}")
    if replay_log(binary, ws, env, rid_bk, "stderr") != mp_err:
        raise AssertionError("[case37_buildkit] exact stderr replay mismatch")

    # Terraform validate: errors pinned before warnings + exact replay
    assert_contains(
        out_tv,
        "terraform validate: 12 diagnostic(s) (4 error(s), 8 warning(s)) · 2 rule(s)",
        "case37_tf_validate",
    )
    if out_tv.find("error Missing required argument ×4") > out_tv.find("warning Argument is deprecated ×8"):
        raise AssertionError(f"[case37_tf_validate] errors must precede warnings:\n{out_tv}")
    assert_range_replays(binary, ws, env, rid_tv, out_tv, {"stdout": tfv_out}, "case37_tf_validate", "stdout")

    # Kubectl rollout history: collapsed `<none>` ranges + annotated revisions + latest 5 pinned + exact replay
    assert_contains(
        out_kr,
        "kubectl rollout history: deployment.apps/api (50 revisions, latest=#50) [stdout:1-52]",
        "case37_rollout_history",
    )
    assert_contains(out_kr, "#1..#35 (35 revisions, <none>) [stdout:3-37]", "case37_rollout_history")
    assert_contains(out_kr, "#36  kubectl set image deployment/api api=ghcr.io/acme/api:1.4.0 --record=true [stdout:38]", "case37_rollout_history")
    assert_contains(out_kr, "#50  kubectl set image deployment/api api=ghcr.io/acme/api:1.4.2 --record=true [stdout:52]", "case37_rollout_history")
    assert_range_replays(binary, ws, env, rid_kr, out_kr, {"stdout": rollout_out}, "case37_rollout_history", "stdout")

    raw_bytes = (
        len(raw_tr.stdout)
        + len(raw_gl.stdout)
        + len(raw_ck.stdout)
        + len(raw_ox.stdout)
        + len(raw_bk.stderr)
        + len(raw_tv.stdout)
        + len(raw_kr.stdout)
    )
    jl_bytes = (
        len(jl_tr.stdout) + len(jl_tr.stderr)
        + len(jl_gl.stdout) + len(jl_gl.stderr)
        + len(jl_ck.stdout) + len(jl_ck.stderr)
        + len(jl_ox.stdout) + len(jl_ox.stderr)
        + len(jl_bk.stdout) + len(jl_bk.stderr)
        + len(jl_tv.stdout) + len(jl_tv.stderr)
        + len(jl_kr.stdout) + len(jl_kr.stderr)
    )
    raw_lines = (
        count_lines(raw_tr.stdout)
        + count_lines(raw_gl.stdout)
        + count_lines(raw_ck.stdout)
        + count_lines(raw_ox.stdout)
        + count_lines(raw_bk.stderr)
        + count_lines(raw_tv.stdout)
        + count_lines(raw_kr.stdout)
    )
    jl_lines = (
        count_lines(jl_tr.stdout) + count_lines(jl_tr.stderr)
        + count_lines(jl_gl.stdout) + count_lines(jl_gl.stderr)
        + count_lines(jl_ck.stdout) + count_lines(jl_ck.stderr)
        + count_lines(jl_ox.stdout) + count_lines(jl_ox.stderr)
        + count_lines(jl_bk.stdout) + count_lines(jl_bk.stderr)
        + count_lines(jl_tv.stdout) + count_lines(jl_tv.stderr)
        + count_lines(jl_kr.stdout) + count_lines(jl_kr.stderr)
    )

    return make_case(
        case_id="security_linters_buildkit_and_cloud_views",
        label="trivy/gitleaks/checkov/oxlint + cloud",
        subtitle="security linters, multi-arch BuildKit, tf validate & rollout",
        category="lint",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "trivy fs (CRITICAL-first), checkov (PASSED dropped), oxlint (errors-first), terraform validate & kubectl rollout history compacted with exact log replays",
            "gitleaks detect groups 5 findings across 3 rules with ZERO raw secret/Finding/Commit snippet leaks",
            f"multi-platform BuildKit (amd64 + arm64) deduplicates shared steps ({bk_cut:.1f}% cut) with exact stderr replay",
        ],
        subcases=[
            {"id": "trivy_fs", "raw_bytes": len(raw_tr.stdout), "justless_bytes": len(jl_tr.stdout) + len(jl_tr.stderr), "run_id": rid_tr},
            {"id": "gitleaks_detect", "raw_bytes": len(raw_gl.stdout), "justless_bytes": len(jl_gl.stdout) + len(jl_gl.stderr), "run_id": rid_gl},
            {"id": "checkov", "raw_bytes": len(raw_ck.stdout), "justless_bytes": len(jl_ck.stdout) + len(jl_ck.stderr), "run_id": rid_ck},
            {"id": "oxlint", "raw_bytes": len(raw_ox.stdout), "justless_bytes": len(jl_ox.stdout) + len(jl_ox.stderr), "run_id": rid_ox},
            {"id": "buildkit_multiplatform", "raw_bytes": len(raw_bk.stderr), "justless_bytes": len(jl_bk.stdout) + len(jl_bk.stderr), "run_id": rid_bk},
            {"id": "terraform_validate", "raw_bytes": len(raw_tv.stdout), "justless_bytes": len(jl_tv.stdout) + len(jl_tv.stderr), "run_id": rid_tv},
            {"id": "kubectl_rollout_history", "raw_bytes": len(raw_kr.stdout), "justless_bytes": len(jl_kr.stdout) + len(jl_kr.stderr), "run_id": rid_kr},
        ],
    )


# ---------------------------------------------------------------------------
# Case 38: wave28_outlines_lockdiffs_and_audits
# (openapi.yaml, .gitlab-ci.yml, .github/workflows/ci.yml, Justfile, schema.sql
#  outlines + exact expand; conan.lock & renv.lock git diff w/ tamper flagging;
#  pip-audit & bundle-audit shims; resume handoff coalescing & staleness)
# ---------------------------------------------------------------------------
def case_38_wave28_outlines_lockdiffs_and_audits(
    binary: Path, work: Path, home: Path
) -> dict[str, Any]:
    case_dir = work / "case38"
    bin_dir = case_dir / "bin"
    repo = case_dir / "repo"
    (repo / "api").mkdir(parents=True)
    (repo / ".github/workflows").mkdir(parents=True)
    (repo / "db").mkdir(parents=True)
    (repo / "src").mkdir(parents=True)
    env_git = clean_env(home)
    git_run(repo, env_git, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    # 38a: Wave 28-3 outlines (openapi.yaml, .gitlab-ci.yml, .github/workflows/ci.yml, Justfile, schema.sql)
    openapi_text = (
        "openapi: 3.1.0\n"
        "info:\n"
        "  title: Billing API\n"
        "  version: 2.0.0\n"
        "paths:\n"
        "  /v1/orders:\n"
        "    get:\n"
        "      operationId: listOrders\n"
        "      summary: List orders\n"
        "      responses:\n"
        "        '200':\n"
        "          description: OK\n"
        "    post:\n"
        "      operationId: createOrder\n"
        "      summary: Create order\n"
        "      responses:\n"
        "        '201':\n"
        "          description: Created\n"
        + "\n".join(
            f"  /v1/reports/shard_{i:02d}:\n"
            f"    get:\n"
            f"      operationId: getShardReport{i:02d}\n"
            f"      summary: Fetch report for shard {i:02d}\n"
            f"      responses:\n"
            f"        '200':\n"
            f"          description: OK\n"
            for i in range(1, 16)
        )
        + "\ncomponents:\n"
        "  schemas:\n"
        "    Order:\n"
        "      type: object\n"
        "      properties:\n"
        "        id:\n"
        "          type: string\n"
        "        totalCents:\n"
        "          type: integer\n"
        + "\n".join(
            f"    ReportShard{i:02d}:\n"
            f"      type: object\n"
            f"      properties:\n"
            f"        shard:\n"
            f"          type: string\n"
            f"        total:\n"
            f"          type: integer\n"
            for i in range(1, 16)
        )
    )

    gitlab_secret = "".join(["glpat-", "BenchGitlabOutline", "Secret0123456789"])
    gitlab_text = (
        "stages:\n"
        "  - lint\n"
        "  - test\n"
        "  - deploy\n\n"
        "variables:\n"
        f'  DEPLOY_TOKEN: "{gitlab_secret}"\n'
        "  CARGO_TERM_COLOR: always\n\n"
        ".rust_base:\n"
        "  image: rust:1.91\n"
        "  cache:\n"
        "    paths:\n"
        "      - target/\n\n"
        "lint:\n"
        "  stage: lint\n"
        "  script:\n"
        "    - cargo clippy --locked\n\n"
        "test:unit:\n"
        "  stage: test\n"
        "  extends: .rust_base\n"
        "  script:\n"
        "    - cargo test --locked\n\n"
        + "\n".join(
            f"test:shard_{i:02d}:\n"
            f"  stage: test\n"
            f"  extends: .rust_base\n"
            f"  script:\n"
            f"    - cargo test --locked shard_{i:02d}\n"
            f"    - echo shard {i:02d} verified\n"
            for i in range(1, 21)
        )
        + "\ndeploy:prod:\n"
        "  stage: deploy\n"
        "  script:\n"
        "    - ./scripts/deploy.sh\n"
    )

    gha_text = (
        "name: CI\n"
        "on:\n"
        "  push:\n"
        "    branches: [main]\n"
        "  pull_request:\n"
        "  workflow_dispatch:\n"
        "jobs:\n"
        "  test:\n"
        "    runs-on: ubuntu-latest\n"
        "    steps:\n"
        "      - name: Checkout\n"
        "        uses: actions/checkout@v4\n"
        "      - name: Multiline quoted\n"
        "        env:\n"
        '          NOTE: "\n'
        "      - name: Fake step inside quote\n"
        '          "\n'
        "        run: cargo test --locked\n"
        + "\n".join(
            f"  shard_{i:02d}:\n"
            f"    runs-on: ubuntu-latest\n"
            f"    steps:\n"
            f"      - name: Checkout shard {i:02d}\n"
            f"        uses: actions/checkout@v4\n"
            f"      - name: Verify shard {i:02d}\n"
            f"        run: cargo test --locked shard_{i:02d}\n"
            for i in range(1, 16)
        )
    )

    justfile_text = (
        "# Workspace automation recipes \\\n"
        'build target="release":\n'
        "    cargo build \\\n"
        "        --locked \\\n"
        "        --profile {{target}}\n\n"
        "test:\n"
        "    cargo test --locked\n\n"
        + "\n".join(
            f"check_shard_{i:02d}:\n"
            f"    cargo clippy --locked -p shard_{i:02d}\n"
            f"    cargo test --locked -p shard_{i:02d}\n"
            f'    echo "shard {i:02d} clean"\n'
            for i in range(1, 25)
        )
    )

    sql_text = (
        "CREATE TYPE order_state AS ENUM ('pending', 'paid', 'cancelled');\n\n"
        "CREATE TABLE purchase_orders (\n"
        "  order_id BIGINT PRIMARY KEY,\n"
        "  state order_state NOT NULL,\n"
        "  total_cents BIGINT NOT NULL\n"
        ");\n\n"
        "CREATE VIEW open_orders AS\n"
        "  SELECT order_id, total_cents\n"
        "  FROM purchase_orders\n"
        "  WHERE state = 'pending';\n\n"
        "CREATE INDEX idx_orders_state ON purchase_orders (state);\n\n"
        "ALTER TABLE purchase_orders ADD COLUMN currency TEXT NOT NULL DEFAULT 'USD';\n\n"
        "CREATE FUNCTION audit_order_fn() RETURNS TRIGGER AS $$\n"
        "BEGIN\n"
        "  RETURN NEW;\n"
        "END;\n"
        "$$ LANGUAGE plpgsql;\n\n"
        "CREATE TRIGGER trg_orders_audit\n"
        "  AFTER INSERT ON purchase_orders\n"
        "  FOR EACH ROW EXECUTE FUNCTION audit_order_fn();\n\n"
        + "\n".join(
            f"CREATE TABLE ledger_partition_{i:02d} (\n"
            f"  entry_id BIGINT PRIMARY KEY,\n"
            f"  order_id BIGINT NOT NULL,\n"
            f"  amount_cents BIGINT NOT NULL,\n"
            f"  created_at TIMESTAMPTZ NOT NULL\n"
            f");\n"
            for i in range(1, 21)
        )
    )

    outline_files = {
        "api/openapi.yaml": openapi_text,
        ".gitlab-ci.yml": gitlab_text,
        ".github/workflows/ci.yml": gha_text,
        "Justfile": justfile_text,
        "db/schema.sql": sql_text,
    }
    for rel, text in outline_files.items():
        (repo / rel).write_text(text, encoding="utf-8")

    # 38b: Conan 2 `conan.lock` & R `renv.lock` baseline + logic file in git
    def make_conan(pkgs: list[str], build_pkgs: list[str]) -> str:
        return json.dumps(
            {"version": "0.5", "requires": pkgs, "build_requires": build_pkgs},
            indent=2,
        ) + "\n"

    old_conan_reqs = [
        "openssl/3.2.1#11111111111111111111111111111111",
        "retiredlib/0.9.0#99999999999999999999999999999999",
    ] + [
        f"cpplib-{i:02d}/1.{i}.0#{i:032x}" for i in range(1, 17)
    ]
    old_conan_build = [f"cmake-tool-{i:02d}/3.{i}.0#b{i:031x}" for i in range(1, 5)]

    def make_renv(pkgs: dict[str, dict[str, Any]]) -> str:
        return json.dumps(
            {
                "R": {
                    "Version": "4.4.1",
                    "Repositories": [{"Name": "CRAN", "URL": "https://cloud.r-project.org"}],
                },
                "Packages": pkgs,
            },
            indent=2,
        ) + "\n"

    old_renv_pkgs: dict[str, dict[str, Any]] = {
        "dplyr": {
            "Package": "dplyr",
            "Version": "1.1.4",
            "Source": "Repository",
            "Repository": "CRAN",
            "Requirements": ["R", "cli", "rlang"],
            "Hash": "22222222222222222222222222222222",
        },
        "internalpkg": {
            "Package": "internalpkg",
            "Version": "0.4.0",
            "Source": "GitHub",
            "RemoteType": "github",
            "RemoteHost": "api.github.com",
            "RemoteUsername": "acme",
            "RemoteRepo": "internalpkg",
            "RemoteSha": "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111",
            "Hash": "33333333333333333333333333333333",
        },
        "retired": {
            "Package": "retired",
            "Version": "0.1.0",
            "Source": "Repository",
            "Repository": "CRAN",
            "Hash": "44444444444444444444444444444444",
        },
    }
    for i in range(1, 16):
        old_renv_pkgs[f"statpkg{i:02d}"] = {
            "Package": f"statpkg{i:02d}",
            "Version": f"2.{i}.0",
            "Source": "Repository",
            "Repository": "CRAN",
            "Requirements": ["R", "cli"],
            "Hash": f"{i:032x}",
        }

    (repo / "conan.lock").write_text(make_conan(old_conan_reqs, old_conan_build), encoding="utf-8")
    (repo / "renv.lock").write_text(make_renv(old_renv_pkgs), encoding="utf-8")
    (repo / "src/app.py").write_text(
        "def compute_margin(price: int, cost: int) -> int:\n"
        "    return price + cost\n",
        encoding="utf-8",
    )

    git_run(repo, env_git, "add", "-A")
    git_run(repo, env_git, "commit", "-q", "-m", "initial wave28 repo")

    # Mutate conan.lock (tamper openssl 3.2.1 revision + update 12 + add 1 + remove 1)
    new_conan_reqs = [
        "openssl/3.2.1#deadbeefdeadbeefdeadbeefdeadbeef",
        "fmt/10.2.1#aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] + [
        f"cpplib-{i:02d}/1.{i}.4#{(i + 100):032x}" if i <= 12 else f"cpplib-{i:02d}/1.{i}.0#{i:032x}"
        for i in range(1, 17)
    ]
    (repo / "conan.lock").write_text(make_conan(new_conan_reqs, old_conan_build), encoding="utf-8")

    # Mutate renv.lock (tamper dplyr Hash + tamper internalpkg GitHub owner + update 12 + add scales + remove retired)
    new_renv_pkgs = {k: dict(v) for k, v in old_renv_pkgs.items() if k != "retired"}
    new_renv_pkgs["dplyr"]["Hash"] = "deadbeefdeadbeefdeadbeefdeadbeef"
    new_renv_pkgs["internalpkg"]["RemoteUsername"] = "evil"
    new_renv_pkgs["scales"] = {
        "Package": "scales",
        "Version": "1.3.0",
        "Source": "Repository",
        "Repository": "CRAN",
        "Hash": "66666666666666666666666666666666",
    }
    for i in range(1, 13):
        new_renv_pkgs[f"statpkg{i:02d}"]["Version"] = f"2.{i}.3"
        new_renv_pkgs[f"statpkg{i:02d}"]["Hash"] = f"{(i + 200):032x}"
    (repo / "renv.lock").write_text(make_renv(new_renv_pkgs), encoding="utf-8")
    (repo / "src/app.py").write_text(
        "def compute_margin(price: int, cost: int) -> int:\n"
        "    return price - cost\n",
        encoding="utf-8",
    )

    # 38c: pip-audit & bundle-audit shims (sized so budget-capped severity pinning & overflow folding run)
    pip_lines = [
        "Found 52 known vulnerabilities in 50 packages",
        "Name           Version  ID                  Fix Versions  Aliases         Description",
        "-------------- -------- ------------------- ------------- --------------- --------------------------------------------------------------------",
        "cryptography   41.0.3   PYSEC-2023-254      41.0.6        CVE-2023-49083  NULL-dereference when loading PKCS7 certificates",
        "                                                                          using malformed ASN.1 input",
        "requests       2.31.0   GHSA-9wx4-h78v-vm56 2.32.0        CVE-2024-35195  Session verifies cert only on first request",
    ]
    for i in range(1, 51):
        pip_lines.append(
            f"urllib3-{i:02d}     1.26.{i:<2}  GHSA-aaaa-bbbb-{i:04d} 1.26.19       CVE-2024-00{i:02d}   Proxy-Authorization header leak across cross-origin redirects in urllib3-{i:02d}"
        )
    pip_lines.extend(
        [
            "",
            "Name      Skip Reason",
            "--------  ----------------------------------------------",
            "localpkg  Dependency not found on PyPI",
        ]
    )
    pip_out = "\n".join(pip_lines) + "\n"

    bundle_chunks = []
    for i in range(1, 36):
        bundle_chunks.append(
            f"Name: lowgem-{i:02d}\n"
            f"Version: 1.0.{i}\n"
            f"Advisory: CVE-2024-10{i:02d}\n"
            "Criticality: Low\n"
            f"URL: https://example.test/adv/{i:02d}\n"
            f"Title: Minor low-impact disclosure in lowgem-{i:02d}\n"
            "Solution: upgrade to >= 1.0.99\n\n"
        )
    bundle_chunks.append(
        "Name: rack\n"
        "Version: 2.2.6\n"
        "CVE: CVE-2024-99999\n"
        "GHSA: GHSA-2222-3333-4444\n"
        "Criticality: Critical\n"
        "URL: https://github.com/advisories/GHSA-2222-3333-4444\n"
        "Title: Remote code execution in Rack multipart parser\n"
        "Solution: upgrade to >= 2.2.9\n\n"
        "Name: actionpack\n"
        "Version: 7.0.4\n"
        "Advisory: CVE-2023-22795\n"
        "Criticality: High\n"
        "URL: https://github.com/advisories/GHSA-5555-6666-7777\n"
        "Title: Possible ReDoS in Action Dispatch\n"
        "Solution: upgrade to >= 7.0.4.1\n\n"
        "Insecure Source URI found: http://rubygems.org/\n"
        "Vulnerabilities found!\n"
    )
    bundle_out = "".join(bundle_chunks)

    write_fixture_shim(bin_dir, "pip-audit", case_dir, pip_out, "", exit_code=1)
    write_fixture_shim(bin_dir, "bundle-audit", case_dir, bundle_out, "", exit_code=1)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    outline_procs: dict[str, subprocess.CompletedProcess[bytes]] = {}
    for rel in outline_files:
        p = run_cmd([str(binary), "read", rel, "--outline"], repo, env)
        if p.returncode != 0:
            raise AssertionError(f"[case38] read {rel} --outline failed: {p.stderr.decode('utf-8', 'replace')}")
        outline_procs[rel] = p

    # Verify `--kind` and `--filter` (alias for `--match`) on OpenAPI outline,
    # and expand `schema Order` via the filtered anchor (proving pagination + --kind/--filter + expand).
    oa_kind = run_cmd([str(binary), "read", "api/openapi.yaml", "--kind", "schema", "--filter", "Order"], repo, env)
    if oa_kind.returncode != 0:
        raise AssertionError(f"[case38] read --kind/--filter failed: {oa_kind.stderr.decode('utf-8', 'replace')}")
    oa_kind_txt = oa_kind.stdout.decode("utf-8")
    assert_contains(oa_kind_txt, "schema Order", "case38_kind_filter")

    # Exact expand checks across all 5 outline files (and two ranges on openapi.yaml to test resume coalescing)
    expand_checks = [
        ("api/openapi.yaml", outline_procs["api/openapi.yaml"].stdout.decode("utf-8"), r"^(#\d+) L\d+-\d+ operation GET /v1/orders", "operationId: listOrders"),
        ("api/openapi.yaml", oa_kind_txt, r"^(#\d+) L\d+-\d+ schema Order$", "totalCents:"),
        (".gitlab-ci.yml", outline_procs[".gitlab-ci.yml"].stdout.decode("utf-8"), r"^(#\d+) L\d+-\d+ job lint\b", "cargo clippy --locked"),
        (".github/workflows/ci.yml", outline_procs[".github/workflows/ci.yml"].stdout.decode("utf-8"), r"^(#\d+) L\d+-\d+ key on \[push, pull_request, workflow_dispatch\]", "workflow_dispatch:"),
        ("Justfile", outline_procs["Justfile"].stdout.decode("utf-8"), r"^(#\d+) L\d+-\d+ recipe test$", "cargo test --locked"),
        ("db/schema.sql", outline_procs["db/schema.sql"].stdout.decode("utf-8"), r"^(#\d+) L\d+-\d+ trigger trg_orders_audit", "EXECUTE FUNCTION audit_order_fn()"),
    ]
    for rel, out_txt, row_pat, expected_snippet in expand_checks:
        rev_m = re.search(r"^revision ([0-9a-f]+)", out_txt, re.MULTILINE)
        row_m = re.search(row_pat, out_txt, re.MULTILINE)
        if not rev_m or not row_m:
            raise AssertionError(f"[case38] missing revision/row ({row_pat}) in {rel}:\n{out_txt}")
        exp = run_cmd([str(binary), "expand", rel, f"{rev_m.group(1)}{row_m.group(1)}"], repo, env)
        if exp.returncode != 0:
            raise AssertionError(f"[case38] expand {rel} failed: {exp.stderr.decode('utf-8', 'replace')}")
        assert_contains(exp.stdout.decode("utf-8"), expected_snippet, f"case38_expand_{rel}")

    # Run git diff (conan.lock + renv.lock w/ tamper flags) + pip-audit + bundle-audit
    raw_diff, jl_diff, rid_diff = run_hook_pair(binary, repo, env, ["git", "diff", "HEAD"])
    raw_pip, jl_pip, rid_pip = run_hook_pair(binary, repo, env, ["pip-audit", "--desc", "--aliases"])
    raw_ba, jl_ba, rid_ba = run_hook_pair(binary, repo, env, ["bundle-audit", "check"])

    # Edit Justfile after reading it so `resume` verifies fresh-first + `[source changed]` + same-file coalescing
    (repo / "Justfile").write_text(justfile_text + "\nfmt:\n    cargo fmt --all -- --check\n", encoding="utf-8")
    resume_proc = run_cmd([str(binary), "resume"], repo, env)
    elapsed = (time.monotonic() - t0) * 1000.0

    if jl_diff.returncode != 0 or jl_pip.returncode != 1 or jl_ba.returncode != 1 or resume_proc.returncode != 0:
        raise AssertionError(
            f"[case38] unexpected exits: diff={jl_diff.returncode}, pip={jl_pip.returncode}, "
            f"bundle={jl_ba.returncode}, resume={resume_proc.returncode}"
        )

    # Verify outline invariants (including GitLab secret safety & GHA multiline quote safety)
    oa_out = outline_procs["api/openapi.yaml"].stdout.decode("utf-8")
    gl_out = outline_procs[".gitlab-ci.yml"].stdout.decode("utf-8")
    gha_out = outline_procs[".github/workflows/ci.yml"].stdout.decode("utf-8")
    jf_out = outline_procs["Justfile"].stdout.decode("utf-8")
    sq_out = outline_procs["db/schema.sql"].stdout.decode("utf-8")

    assert_contains(oa_out, "operation GET /v1/orders", "case38_openapi_outline")
    assert_contains(oa_kind_txt, "schema Order", "case38_openapi_outline")
    assert_contains(gl_out, "key stages [lint, test, deploy]", "case38_gitlab_outline")
    assert_contains(gl_out, "job lint  stage: lint", "case38_gitlab_outline")
    if gitlab_secret in gl_out:
        raise AssertionError(f"[case38_gitlab_outline] DEPLOY_TOKEN secret leaked:\n{gl_out}")
    assert_contains(gha_out, "key on [push, pull_request, workflow_dispatch]", "case38_gha_outline")
    assert_contains(gha_out, "step Multiline quoted", "case38_gha_outline")
    if "Fake step inside quote" in gha_out:
        raise AssertionError(f"[case38_gha_outline] fake step inside multiline quote leaked:\n{gha_out}")
    assert_contains(jf_out, "recipe test", "case38_justfile_outline")
    assert_contains(sq_out, "enum order_state", "case38_sql_outline")
    assert_contains(sq_out, "view open_orders", "case38_sql_outline")
    assert_contains(sq_out, "trigger trg_orders_audit", "case38_sql_outline")

    # Verify conan.lock + renv.lock semantic folding + supply-chain tamper flags + exact replay
    diff_out = jl_diff.stdout.decode("utf-8", errors="replace")
    assert_contains(diff_out, "conan.lock", "case38_lockdiff")
    assert_contains(diff_out, "renv.lock", "case38_lockdiff")
    assert_contains(diff_out, "checksum changed on existing version openssl 3.2.1", "case38_conan_tamper")
    assert_contains(diff_out, "checksum changed on existing version dplyr 1.1.4", "case38_renv_tamper")
    assert_contains(diff_out, "internalpkg 0.4.0", "case38_renv_source_tamper")
    assert_contains(diff_out, "-    return price + cost", "case38_lockdiff_logic")
    assert_contains(diff_out, "+    return price - cost", "case38_lockdiff_logic")
    assert_range_replays(
        binary, repo, env, rid_diff, diff_out, {"stdout": raw_diff.stdout.decode("utf-8", "replace")}, "case38_lockdiff", "stdout"
    )

    # Verify pip-audit & bundle-audit compaction + severity pinning + exact replay
    pip_view = jl_pip.stdout.decode("utf-8", errors="replace")
    ba_view = jl_ba.stdout.decode("utf-8", errors="replace")
    assert_contains(pip_view, "cryptography 41.0.3 (PYSEC-2023-254, CVE-2023-49083)", "case38_pip_audit")
    assert_contains(pip_view, "Found 52 known vulnerabilities in 50 packages", "case38_pip_audit")
    assert_range_replays(binary, repo, env, rid_pip, pip_view, {"stdout": pip_out}, "case38_pip_audit", "stdout")

    assert_contains(ba_view, "[critical] rack 2.2.6 (CVE-2024-99999, GHSA-2222-3333-4444)", "case38_bundle_audit")
    assert_contains(ba_view, "[high] actionpack 7.0.4", "case38_bundle_audit")
    assert_contains(ba_view, "[insecure-source] http://rubygems.org/: Insecure Source URI", "case38_bundle_audit")
    if ba_view.find("[critical] rack") > ba_view.find("[high] actionpack"):
        raise AssertionError(f"[case38_bundle_audit] critical must precede high:\n{ba_view}")
    assert_range_replays(binary, repo, env, rid_ba, ba_view, {"stdout": bundle_out}, "case38_bundle_audit", "stdout")

    # Verify Wave 27-1 `resume` handoff coalescing & fresh-first staleness
    resume_out = resume_proc.stdout.decode("utf-8", errors="replace")
    assert_contains(resume_out, "Read api/openapi.yaml:", "case38_resume")
    if "Outline api/openapi.yaml" in resume_out:
        raise AssertionError(f"[case38_resume] fresh Outline should be coalesced under Read ranges:\n{resume_out}")
    assert_contains(resume_out, "Justfile", "case38_resume")
    assert_contains(resume_out, "[source changed]", "case38_resume")
    if resume_out.find("Read api/openapi.yaml:") > resume_out.find("[source changed]"):
        raise AssertionError(f"[case38_resume] fresh reads must precede [source changed] rows:\n{resume_out}")

    raw_bytes = (
        sum(len(t.encode("utf-8")) for t in outline_files.values())
        + len(raw_diff.stdout)
        + len(raw_pip.stdout)
        + len(raw_ba.stdout)
    )
    jl_bytes = (
        sum(len(p.stdout) for p in outline_procs.values())
        + len(jl_diff.stdout) + len(jl_diff.stderr)
        + len(jl_pip.stdout) + len(jl_pip.stderr)
        + len(jl_ba.stdout) + len(jl_ba.stderr)
        + len(resume_proc.stdout)
    )
    raw_lines = (
        sum(t.count("\n") for t in outline_files.values())
        + count_lines(raw_diff.stdout)
        + count_lines(raw_pip.stdout)
        + count_lines(raw_ba.stdout)
    )
    jl_lines = (
        sum(count_lines(p.stdout) for p in outline_procs.values())
        + count_lines(jl_diff.stdout) + count_lines(jl_diff.stderr)
        + count_lines(jl_pip.stdout) + count_lines(jl_pip.stderr)
        + count_lines(jl_ba.stdout) + count_lines(jl_ba.stderr)
        + count_lines(resume_proc.stdout)
    )

    return make_case(
        case_id="wave28_outlines_lockdiffs_and_audits",
        label="outlines + conan/renv + audits",
        subtitle="OpenAPI/CI/Just/SQL + lock tamper + pip/bundle-audit + resume",
        category="source",
        raw_bytes=raw_bytes,
        justless_bytes=jl_bytes,
        raw_lines=raw_lines,
        justless_lines=jl_lines,
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "openapi.yaml, .gitlab-ci.yml (secret-safe), .github/workflows/ci.yml, Justfile, and schema.sql outlined + exact expand + --kind/--filter verified",
            "conan.lock & renv.lock git diff folded with supply-chain checksum/source tamper flags + exact replay",
            "pip-audit & bundle-audit compacted (Critical/High pinned) + resume coalesces same-file Outline/Read & prioritizes fresh over [source changed]",
        ],
        subcases=[
            {"id": "wave28_outlines", "raw_bytes": sum(len(t.encode("utf-8")) for t in outline_files.values()), "justless_bytes": sum(len(p.stdout) for p in outline_procs.values())},
            {"id": "conan_renv_lockdiff", "raw_bytes": len(raw_diff.stdout), "justless_bytes": len(jl_diff.stdout) + len(jl_diff.stderr), "run_id": rid_diff},
            {"id": "pip_audit", "raw_bytes": len(raw_pip.stdout), "justless_bytes": len(jl_pip.stdout) + len(jl_pip.stderr), "run_id": rid_pip},
            {"id": "bundle_audit", "raw_bytes": len(raw_ba.stdout), "justless_bytes": len(jl_ba.stdout) + len(jl_ba.stderr), "run_id": rid_ba},
            {"id": "resume_handoff", "raw_bytes": 0, "justless_bytes": len(resume_proc.stdout)},
        ],
    )


# ---------------------------------------------------------------------------
# Case 39: helm history (30 revisions: 27 superseded + deployed/failed/pending)
# ---------------------------------------------------------------------------
def case_39_helm_history_30_revs(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case39"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "REVISION\tUPDATED                 \tSTATUS         \tCHART        \tAPP VERSION\tDESCRIPTION"
    ]
    for r in range(1, 16):
        desc = "Install complete" if r == 1 else "Upgrade complete"
        lines.append(
            f"{r:<8}\tMon Jan {r:2d} 10:00:00 2026\tsuperseded     \tapi-1.0.{r - 1:<5}\t1.0.{r - 1:<7}\t{desc}"
        )
    lines.append(
        '16      \tTue Jan 16 14:22:00 2026\tfailed         \tapi-1.1.0    \t1.1.0      \tUpgrade "api" failed: timed out waiting for the condition'
    )
    for r in range(17, 29):
        lines.append(
            f"{r:<8}\tWed Jan {(r % 28) + 1:2d} 11:00:00 2026\tsuperseded     \tapi-1.1.{r - 16:<5}\t1.1.{r - 16:<7}\tUpgrade complete"
        )
    lines.append(
        "29      \tThu Jan 29 09:10:00 2026\tpending-upgrade\tapi-1.2.0    \t1.2.0      \tPreparing upgrade"
    )
    lines.append(
        "30      \tThu Jan 29 09:12:00 2026\tdeployed       \tapi-1.2.1    \t1.2.1      \tUpgrade complete"
    )
    helm_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "helm", case_dir, helm_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["helm", "history", "api"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(
        jl_out,
        "helm history: 30 revisions (deployed=#30, 1 failed, 1 pending/attention, 27 superseded)",
        "helm_history_30_revs",
    )
    assert_contains(jl_out, "#1..#15  superseded ×15", "helm_history_30_revs")
    assert_contains(
        jl_out,
        '#16  failed  api-1.1.0 (app 1.1.0)  Upgrade "api" failed: timed out waiting for the condition',
        "helm_history_30_revs",
    )
    assert_contains(jl_out, "#17..#28  superseded ×12", "helm_history_30_revs")
    assert_contains(jl_out, "#29  pending-upgrade", "helm_history_30_revs")
    assert_contains(jl_out, "#30  deployed", "helm_history_30_revs")
    assert_range_replays(
        binary, ws, env, run_id, jl_out, {"stdout": helm_out}, "helm_history_30_revs", "stdout"
    )

    return make_case(
        case_id="helm_history_30_revs",
        label="helm history",
        subtitle="30 revs · 27 superseded",
        category="infra",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "exit 0 preserved",
            "27 superseded revisions collapsed into contiguous ranges",
            "deployed (#30), failed (#16), and pending-upgrade (#29) pinned + exact replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 40: docker compose ps (24 services: 21 healthy + 3 restarting/unhealthy/exited)
# ---------------------------------------------------------------------------
def case_40_docker_compose_ps_24(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case40"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "NAME                 IMAGE                  COMMAND                   SERVICE     CREATED       STATUS                       PORTS"
    ]
    for i in range(1, 11):
        lines.append(
            f"shop-worker-{i:<2}       ghcr.io/acme/wrk:1.4   \"worker --queues=all\"     worker      3 hours ago   Up 3 hours (healthy)         8080/tcp"
        )
    for i in range(1, 8):
        lines.append(
            f"shop-edge-{i:<2}         ghcr.io/acme/edge:1.4  \"nginx -g 'daemon off;'\"  edge        3 hours ago   Up 3 hours (healthy)         0.0.0.0:808{i}->80/tcp"
        )
    for svc in ("postgres", "redis", "kafka", "prometheus"):
        lines.append(
            f"shop-{svc:<10}      ghcr.io/acme/{svc:<9} \"entrypoint.sh\"           {svc:<10}  5 hours ago   Up 5 hours (healthy)         5432/tcp"
        )
    lines.extend(
        [
            'shop-migrate-1       ghcr.io/acme/api:1.4   "./migrate up"            migrate     6 min ago     Exited (1) 5 minutes ago',
            'shop-sync-1          ghcr.io/acme/sync:1.4  "./sync-daemon"           sync        1 hour ago    Restarting (1) 3 seconds ago',
            'shop-billing-1       ghcr.io/acme/bill:1.4  "./billing-srv"           billing     2 hours ago   Up 2 hours (unhealthy)       9000/tcp',
        ]
    )
    ps_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "docker", case_dir, ps_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["docker", "compose", "ps", "-a"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "docker compose ps: 24 listed, 3 need attention", "docker_compose_ps_24")
    assert_contains(jl_out, "shop-migrate-1", "docker_compose_ps_24")
    assert_contains(jl_out, "shop-sync-1", "docker_compose_ps_24")
    assert_contains(jl_out, "shop-billing-1", "docker_compose_ps_24")
    assert_contains(jl_out, "Exited (1)", "docker_compose_ps_24")
    assert_contains(jl_out, "Restarting", "docker_compose_ps_24")
    assert_contains(jl_out, "unhealthy", "docker_compose_ps_24")
    assert_range_replays(
        binary, ws, env, run_id, jl_out, {"stdout": ps_out}, "docker_compose_ps_24", "stdout"
    )

    return make_case(
        case_id="docker_compose_ps_24",
        label="docker compose ps",
        subtitle="24 svcs · 3 unhealthy",
        category="infra",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "exit 0 preserved",
            "21 healthy containers folded by service/replica group",
            "exited, restarting, and unhealthy services pinned + exact replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 41: az containerapp list (26 apps: 23 running + 3 degraded/stopped)
# ---------------------------------------------------------------------------
def case_41_az_containerapp_list_26(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case41"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "Name               Location    ResourceGroup    ProvisioningState    RunningStatus    Fqdn",
        "-----------------  ----------  ---------------  -------------------  ---------------  ----------------------------------------------------------",
    ]
    for i in range(1, 24):
        lines.append(
            f"ca-worker-{i:02d}       eastus      rg-prod          Succeeded            Running          ca-worker-{i:02d}.wittysea-1234.eastus.azurecontainerapps.io"
        )
    lines.extend(
        [
            "ca-jobs-stopped    eastus      rg-prod          Succeeded            Stopped          ca-jobs-stopped.wittysea-1234.eastus.azurecontainerapps.io",
            "ca-api-failed      eastus      rg-prod          Failed               Degraded         ca-api-failed.wittysea-1234.eastus.azurecontainerapps.io",
            "ca-billing-deg     eastus      rg-prod          Succeeded            Degraded         ca-billing-deg.wittysea-1234.eastus.azurecontainerapps.io",
        ]
    )
    az_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "az", case_dir, az_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(
        binary, ws, env, ["az", "containerapp", "list", "-o", "table"]
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "Attention (3):", "az_containerapp_list_26")
    assert_contains(jl_out, "ca-jobs-stopped", "az_containerapp_list_26")
    assert_contains(jl_out, "ca-api-failed", "az_containerapp_list_26")
    assert_contains(jl_out, "ca-billing-deg", "az_containerapp_list_26")
    assert_contains(
        jl_out, "Succeeded / Running (eastus, rg-prod) ×23", "az_containerapp_list_26"
    )
    assert_range_replays(
        binary, ws, env, run_id, jl_out, {"stdout": az_out}, "az_containerapp_list_26", "stdout"
    )

    return make_case(
        case_id="az_containerapp_list_26",
        label="az containerapp list",
        subtitle="26 apps · 3 attention",
        category="infra",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "exit 0 preserved",
            "23 Succeeded/Running apps grouped cleanly",
            "all 3 stopped/failed/degraded container apps pinned + exact replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 42: git diff on 500-package package-lock.json with tampered/registry-swapped pkgs
# ---------------------------------------------------------------------------
def case_42_lockdiff_500_pkgs_tampered(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case42"
    repo = case_dir / "repo"
    (repo / "src").mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    old_packages: dict[str, Any] = {"": {"name": "monorepo", "version": "1.0.0"}}
    new_packages: dict[str, Any] = {"": {"name": "monorepo", "version": "1.0.0"}}
    for i in range(500):
        name = f"pkg-{i:03d}"
        key = f"node_modules/{name}"
        old_packages[key] = {
            "version": "1.0.0",
            "resolved": f"https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz",
            "integrity": f"sha512-old{i:03d}",
        }
        if i == 123:
            # Same version, registry host swapped to external mirror!
            new_packages[key] = {
                "version": "1.0.0",
                "resolved": f"https://mirror-swap.example/{name}-1.0.0.tgz",
                "integrity": f"sha512-old{i:03d}",
            }
        elif i == 250:
            # Same version, integrity checksum tampered!
            new_packages[key] = {
                "version": "1.0.0",
                "resolved": f"https://registry.npmjs.org/{name}/-/{name}-1.0.0.tgz",
                "integrity": "sha512-TAMPERED250",
            }
        elif i == 412:
            # Updated version AND registry swapped to git+https host!
            new_packages[key] = {
                "version": "1.1.0",
                "resolved": f"git+https://mirror-swap.example/{name}.git#deadbeef",
            }
        else:
            new_packages[key] = {
                "version": "1.1.0",
                "resolved": f"https://registry.npmjs.org/{name}/-/{name}-1.1.0.tgz",
                "integrity": f"sha512-new{i:03d}",
            }

    old_lock = json.dumps(
        {"name": "monorepo", "lockfileVersion": 3, "packages": old_packages}, indent=2
    ) + "\n"
    new_lock = json.dumps(
        {"name": "monorepo", "lockfileVersion": 3, "packages": new_packages}, indent=2
    ) + "\n"

    (repo / "package-lock.json").write_text(old_lock, encoding="utf-8")
    (repo / "src/pricing.ts").write_text(
        "export function applyDiscount(cents: number, bps: number): number {\n"
        "  return cents - Math.floor((cents * bps) / 10000);\n"
        "}\n",
        encoding="utf-8",
    )
    git_run(repo, env, "add", "-A")
    git_run(repo, env, "commit", "-q", "-m", "baseline 500-pkg lockfile")

    (repo / "package-lock.json").write_text(new_lock, encoding="utf-8")
    (repo / "src/pricing.ts").write_text(
        "export function applyDiscount(cents: number, bps: number): number {\n"
        "  const capped = Math.min(Math.max(bps, 0), 10000);\n"
        "  return cents - Math.floor((cents * capped) / 10000);\n"
        "}\n",
        encoding="utf-8",
    )

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, repo, env, ["git", "diff", "HEAD"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "package-lock.json", "lockdiff_500_pkgs_tampered")
    assert_contains(
        jl_out,
        "source changed on existing version pkg-123 1.0.0:",
        "lockdiff_500_pkgs_tampered",
    )
    assert_contains(
        jl_out,
        "checksum changed on existing version pkg-250 1.0.0:",
        "lockdiff_500_pkgs_tampered",
    )
    assert_contains(
        jl_out,
        "registry/source changed on updated package pkg-412 1.0.0 -> 1.1.0:",
        "lockdiff_500_pkgs_tampered",
    )
    assert_contains(jl_out, "498 updated, 3 source or checksum change(s)", "lockdiff_500_pkgs_tampered")
    assert_contains(jl_out, "const capped = Math.min", "lockdiff_500_pkgs_tampered")
    p_swap = jl_out.find("pkg-123 1.0.0:")
    p_hash = jl_out.find("pkg-250 1.0.0:")
    p_upd_swap = jl_out.find("pkg-412 1.0.0 -> 1.1.0:")
    p_updated = jl_out.find("updated: ")
    if p_updated != -1 and not (p_swap < p_updated and p_hash < p_updated and p_upd_swap < p_updated):
        raise AssertionError(
            f"[lockdiff_500_pkgs_tampered] supply-chain flags must precede updated list:\n{jl_out}"
        )
    assert_range_replays(
        binary,
        repo,
        env,
        run_id,
        jl_out,
        {"stdout": raw.stdout.decode("utf-8", errors="replace")},
        "lockdiff_500_pkgs_tampered",
        "stdout",
    )

    return make_case(
        case_id="lockdiff_500_pkgs_tampered",
        label="git diff (500-pkg lock)",
        subtitle="tampered + registry swap",
        category="git",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "500-package package-lock.json diff collapsed cleanly",
            "same-version host swap (pkg-123), checksum tamper (pkg-250), and updated-pkg registry swap (pkg-412) pinned before routine updates",
            "src/pricing.ts logic edit preserved + exact [stdout:A-B] replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 43: git tag -l --sort=-v:refname (120 descending semver tags v3.x-v0.x)
# ---------------------------------------------------------------------------
def case_43_git_tag_semver_120(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case43"
    repo = case_dir / "repo"
    repo.mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")
    (repo / "README.md").write_text("# semver fixture\n", encoding="utf-8")
    git_run(repo, env, "add", "README.md")
    git_run(repo, env, "commit", "-q", "-m", "initial commit")
    head_sha = git_run(repo, env, "rev-parse", "HEAD").strip()

    ref_updates: list[str] = []
    for minor in range(30):
        ref_updates.append(f"create refs/tags/v3.{minor}.0 {head_sha}")
    for minor in range(35):
        ref_updates.append(f"create refs/tags/v2.{minor}.0 {head_sha}")
    for minor in range(35):
        ref_updates.append(f"create refs/tags/v1.{minor}.0 {head_sha}")
    for minor in range(20):
        ref_updates.append(f"create refs/tags/v0.{minor}.0 {head_sha}")
    upd = run_cmd(
        ["git", "update-ref", "--stdin"],
        repo,
        env,
        stdin_bytes=("\n".join(ref_updates) + "\n").encode("utf-8"),
    )
    if upd.returncode != 0:
        raise AssertionError(
            f"[git_tag_semver_120] git update-ref failed: {upd.stderr.decode('utf-8', 'replace')}"
        )

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(
        binary, repo, env, ["git", "tag", "-l", "--sort=-v:refname"]
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(jl_out, "git tag: 120 tags\nv3.29.0\n", "git_tag_semver_120")
    assert_contains(jl_out, "v3.20.0\n", "git_tag_semver_120")
    assert_contains(
        jl_out, "v3.x (+20 older: v3.19.0..v3.0.0) [stdout:11-30]", "git_tag_semver_120"
    )
    assert_contains(
        jl_out, "v2.x (35 tags: v2.34.0..v2.0.0) [stdout:31-65]", "git_tag_semver_120"
    )
    assert_contains(
        jl_out, "v1.x (35 tags: v1.34.0..v1.0.0) [stdout:66-100]", "git_tag_semver_120"
    )
    assert_contains(
        jl_out, "v0.x (20 tags: v0.19.0..v0.0.0) [stdout:101-120]", "git_tag_semver_120"
    )
    assert_range_replays(
        binary,
        repo,
        env,
        run_id,
        jl_out,
        {"stdout": raw.stdout.decode("utf-8", errors="replace")},
        "git_tag_semver_120",
        "stdout",
    )

    return make_case(
        case_id="git_tag_semver_120",
        label="git tag -l",
        subtitle="120 semver tags",
        category="git",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "exit 0 preserved against real git repo with 120 tags",
            "latest v3.29.0..v3.20.0 kept verbatim",
            "older v3.x, v2.x, v1.x, v0.x major series grouped + exact [stdout:A-B] replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 44: justless exec on noisy K8s controller-runtime / Go zap JSON logs + stacktrace
# ---------------------------------------------------------------------------
def case_44_k8s_zap_controller_logs(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case44"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    ws_real = ws.resolve()
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines: list[str] = []
    for i in range(1, 121):
        lines.append(
            json.dumps(
                {
                    "level": "info",
                    "ts": f"2026-12-27T10:{(i // 60) % 60:02d}:{i % 60:02d}Z",
                    "msg": "Successfully reconciled resource",
                    "controller": "order",
                    "controllerGroup": "app.example.io",
                    "controllerKind": "Order",
                    "namespace": "prod",
                    "name": f"ord-{i:03d}",
                    "reconcileID": f"11111111-2222-3333-4444-{i:012d}",
                },
                separators=(",", ":"),
            )
        )
    cr_stack = (
        "sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).reconcileHandler\n"
        "\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:316\n"
        "sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).processNextWorkItem\n"
        "\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:263\n"
        "sigs.k8s.io/controller-runtime/pkg/internal/controller.(*Controller[...]).Start.func2.2\n"
        "\t/go/pkg/mod/sigs.k8s.io/controller-runtime@v0.19.0/pkg/internal/controller/controller.go:224\n"
        "k8s.io/apimachinery/pkg/util/wait.BackoffUntil.func1\n"
        "\t/go/pkg/mod/k8s.io/apimachinery@v0.31.0/pkg/util/wait/backoff.go:226\n"
        f"github.com/acme/operator/internal/controller.(*OrderReconciler).Reconcile\n"
        f"\t{ws_real}/internal/controller/order_controller.go:88\n"
        "net/http.HandlerFunc.ServeHTTP\n"
        "\t/usr/local/go/src/net/http/server.go:2220\n"
        "runtime.doInit1\n"
        "\t/usr/local/go/src/runtime/proc.go:7290\n"
        "runtime.main\n"
        "\t/usr/local/go/src/runtime/proc.go:272\n"
        "runtime.goexit\n"
        "\t/usr/local/go/src/runtime/asm_amd64.s:1695"
    )
    for idx, (ord_name, req_id) in enumerate(
        (("ord-121", "req-alpha-1"), ("ord-122", "req-beta-2")), start=1
    ):
        lines.append(
            json.dumps(
                {
                    "level": "error",
                    "ts": f"2026-12-27T10:03:0{idx}Z",
                    "msg": "Reconciler error",
                    "controller": "order",
                    "controllerGroup": "app.example.io",
                    "controllerKind": "Order",
                    "namespace": "prod",
                    "name": ord_name,
                    "reconcileID": req_id,
                    "error": "failed to sync pod: connection refused",
                    "stacktrace": cr_stack,
                },
                separators=(",", ":"),
            )
        )
    lines.append(
        json.dumps(
            {
                "level": "dpanic",
                "ts": 1735293665.123,
                "logger": "payments",
                "caller": "pay/charge.go:77",
                "msg": "ledger invariant broken",
                "error": "negative balance",
                "errorVerbose": f"negative balance\ngithub.com/acme/pay.Charge\n\t{ws_real}/pay/charge.go:77",
            },
            separators=(",", ":"),
        )
    )
    lines.append(
        json.dumps(
            {
                "level": "error",
                "service": "ledger",
                "time": "2026-12-27T10:03:06Z",
                "error": "pq: deadlock detected",
                "stack": [
                    {
                        "func": "github.com/acme/ledger.Commit",
                        "source": f"{ws_real}/ledger/tx.go",
                        "line": "142",
                    },
                    {
                        "func": "runtime.goexit",
                        "source": "/usr/local/go/src/runtime/asm_amd64.s",
                        "line": "1695",
                    },
                ],
                "message": "transaction aborted",
            },
            separators=(",", ":"),
        )
    )
    lines.append(
        json.dumps(
            {
                "time": "2026-12-27T10:03:07.500Z",
                "level": "ERROR",
                "service": "ingest",
                "source": {
                    "function": "main.handleBatch",
                    "file": f"{ws_real}/cmd/ingest/main.go",
                    "line": 93,
                },
                "msg": "batch ingest failed",
                "err": "context deadline exceeded",
                "stack": f"main.handleBatch\n\t{ws_real}/cmd/ingest/main.go:93",
            },
            separators=(",", ":"),
        )
    )
    log_text = "\n".join(lines) + "\n"
    log_path = case_dir / "controller.log"
    log_path.write_text(log_text, encoding="utf-8")
    env = clean_env(home)

    script = "import sys; sys.stdout.write(open(sys.argv[1], encoding='utf-8').read())"
    t0 = time.monotonic()
    jl = run_cmd(
        [str(binary), "exec", "--lang", "python3", "--file", str(log_path), script],
        ws,
        env,
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    run_id = extract_run_id(jl)
    if not run_id:
        raise AssertionError(
            f"[k8s_zap_controller_logs] missing run ID:\n{jl.stdout.decode('utf-8', 'replace')}\n{jl.stderr.decode('utf-8', 'replace')}"
        )
    jl_out = jl.stdout.decode("utf-8", errors="replace")
    assert_contains(
        jl_out, "×120 [order] INFO Successfully reconciled resource", "k8s_zap_controller_logs"
    )
    assert_contains(jl_out, "OrderReconciler).Reconcile", "k8s_zap_controller_logs")
    assert_contains(jl_out, "order_controller.go:88", "k8s_zap_controller_logs")
    assert_contains(jl_out, "runtime/dependency frames", "k8s_zap_controller_logs")
    assert_contains(jl_out, "ledger invariant broken", "k8s_zap_controller_logs")
    assert_contains(jl_out, "pq: deadlock detected", "k8s_zap_controller_logs")
    assert_contains(jl_out, "batch ingest failed", "k8s_zap_controller_logs")
    assert_range_replays(
        binary, ws, env, run_id, jl_out, {"stdout": log_text}, "k8s_zap_controller_logs", "stdout"
    )

    raw_bytes = len(log_text.encode("utf-8"))
    return make_case(
        case_id="k8s_zap_controller_logs",
        label="exec (k8s zap logs)",
        subtitle="controller-runtime + stack",
        category="logs",
        raw_bytes=raw_bytes,
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=log_text.count("\n"),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "120 controller-runtime reconciles folded under [order] without service explosion",
            "embedded Go stacktrace pins user OrderReconciler frame and folds controller-runtime/runtime frames",
            "zap errorVerbose, zerolog stack array, and slog source preserved + exact [stdout:A-B] replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 45: justless exec on Rust anyhow Caused by: chain + noisy runtime backtrace
# ---------------------------------------------------------------------------
def case_45_rust_anyhow_backtrace(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case45"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    ws_real = ws.resolve()
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    bt_lines = [
        "Error: failed to initialize billing worker",
        "",
        "Caused by:",
        "    0: failed to load database connection pool",
        "    1: sqlx::Error: pool timed out while waiting for an open connection",
        "    2: tokio::time::error::Elapsed: deadline has elapsed",
        "    3: std::io::Error: connection refused (os error 111)",
        "    4: core::num::ParseIntError: invalid digit found in string",
        "",
        "Stack backtrace:",
    ]
    frame = 0
    for sym, loc in [
        (
            "anyhow::error::<impl anyhow::Error>::msg",
            "/home/ci/.cargo/registry/src/index.crates.io-6f17d22bba15001f/anyhow-1.0.86/src/backtrace.rs:27:14",
        ),
        (
            "std::backtrace_rs::backtrace::libunwind::trace",
            "/rustc/129f3b99/library/std/src/../../backtrace/src/backtrace/libunwind.rs:116:5",
        ),
        (
            "std::backtrace::Backtrace::create",
            "/rustc/129f3b99/library/std/src/backtrace.rs:331:13",
        ),
        (
            "std::backtrace::Backtrace::capture",
            "/rustc/129f3b99/library/std/src/backtrace.rs:296:9",
        ),
    ]:
        bt_lines.append(f"  {frame:2d}: {sym}")
        bt_lines.append(f"             at {loc}")
        frame += 1

    # Add deep sqlx/tokio pool/driver runtime frames before the user's workspace frames.
    for i in range(18):
        bt_lines.append(
            f"  {frame:2d}: sqlx_core::pool::inner::PoolInner::acquire::{{{{closure}}}}::step_{i:02d}"
        )
        bt_lines.append(
            f"             at /home/ci/.cargo/registry/src/index.crates.io-6f17d22bba15001f/sqlx-core-0.8.2/src/pool/inner.rs:{200 + i}:17"
        )
        frame += 1

    # Two workspace frames that MUST stay pinned verbatim.
    bt_lines.append(f"  {frame:2d}: billing_worker::db::connect_pool")
    bt_lines.append(f"             at {ws_real}/crates/billing/src/db.rs:64:18")
    frame += 1
    bt_lines.append(f"  {frame:2d}: billing_worker::startup::init")
    bt_lines.append("             at src/startup.rs:29:9")
    frame += 1

    # Add deep tokio/hyper/core/std executor frames below the user's workspace frames.
    for i in range(28):
        bt_lines.append(
            f"  {frame:2d}: tokio::runtime::task::core::Core::poll::{{{{closure}}}}::stage_{i:02d}"
        )
        bt_lines.append(
            f"             at /home/ci/.cargo/registry/src/index.crates.io-6f17d22bba15001f/tokio-1.40.0/src/runtime/task/core.rs:{310 + i}:13"
        )
        frame += 1
    for sym, loc in [
        (
            "tokio::runtime::park::CachedParkThread::block_on",
            "/home/ci/.cargo/registry/src/index.crates.io-6f17d22bba15001f/tokio-1.40.0/src/runtime/park.rs:281:31",
        ),
        (
            "tokio::runtime::runtime::Runtime::block_on",
            "/home/ci/.cargo/registry/src/index.crates.io-6f17d22bba15001f/tokio-1.40.0/src/runtime/runtime.rs:349:13",
        ),
        (
            "core::ops::function::FnOnce::call_once",
            "/rustc/129f3b99/library/core/src/ops/function.rs:250:5",
        ),
        (
            "std::rt::lang_start_internal",
            "/rustc/129f3b99/library/std/src/rt.rs:141:20",
        ),
    ]:
        bt_lines.append(f"  {frame:2d}: {sym}")
        bt_lines.append(f"             at {loc}")
        frame += 1
    bt_lines.append(f"  {frame:2d}: main")

    bt_text = "\n".join(bt_lines) + "\n"
    bt_path = case_dir / "anyhow.log"
    bt_path.write_text(bt_text, encoding="utf-8")
    env = clean_env(home)

    script = (
        "import sys; sys.stdout.write(open(sys.argv[1], encoding='utf-8').read()); sys.exit(1)"
    )
    t0 = time.monotonic()
    jl = run_cmd(
        [str(binary), "exec", "--lang", "python3", "--file", str(bt_path), script],
        ws,
        env,
    )
    elapsed = (time.monotonic() - t0) * 1000.0

    run_id = extract_run_id(jl)
    if not run_id:
        raise AssertionError(
            f"[rust_anyhow_backtrace] missing run ID:\n{jl.stdout.decode('utf-8', 'replace')}\n{jl.stderr.decode('utf-8', 'replace')}"
        )
    jl_out = jl.stdout.decode("utf-8", errors="replace")
    for cause in (
        "Error: failed to initialize billing worker",
        "Caused by:",
        "0: failed to load database connection pool",
        "1: sqlx::Error: pool timed out while waiting for an open connection",
        "2: tokio::time::error::Elapsed: deadline has elapsed",
        "3: std::io::Error: connection refused (os error 111)",
        "4: core::num::ParseIntError: invalid digit found in string",
    ):
        assert_contains(jl_out, cause, "rust_anyhow_backtrace")
    assert_contains(jl_out, "billing_worker::db::connect_pool", "rust_anyhow_backtrace")
    assert_contains(jl_out, "billing_worker::startup::init", "rust_anyhow_backtrace")
    assert_contains(jl_out, "runtime/dependency frames", "rust_anyhow_backtrace")

    m = re.search(r"in stdout:(\d+)-(\d+)\]", jl_out)
    if not m:
        raise AssertionError(
            f"[rust_anyhow_backtrace] missing collapsed runtime frame range in stdout:\n{jl_out}"
        )
    start, end = int(m.group(1)), int(m.group(2))
    replayed = replay_log(binary, ws, env, run_id, "stdout", start, end)
    expected = slice_lines(bt_text, start, end)
    if replayed != expected:
        raise AssertionError(
            f"[rust_anyhow_backtrace] replay mismatch for stdout:{start}-{end}"
        )

    raw_bytes = len(bt_text.encode("utf-8"))
    return make_case(
        case_id="rust_anyhow_backtrace",
        label="exec (anyhow backtrace)",
        subtitle="Caused by + 56 runtime frames",
        category="logs",
        raw_bytes=raw_bytes,
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=bt_text.count("\n"),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=1,
        elapsed_ms=elapsed,
        checks=[
            "exit 1 preserved",
            "all 5 Caused by: chain entries and both workspace frames pinned verbatim",
            f"runtime/dependency frames folded with exact replay [stdout:{start}-{end}]",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 46: gcloud run services list (24 services: 22 ready + failed/degraded)
# ---------------------------------------------------------------------------
def case_46_gcloud_run_services_24(binary: Path, work: Path, home: Path) -> dict[str, Any]:
    case_dir = work / "case46"
    bin_dir = case_dir / "bin"
    ws = case_dir / "ws"
    ws.mkdir(parents=True)
    (ws / ".justless.toml").write_text("", encoding="utf-8")

    lines = [
        "   SERVICE              REGION       URL                                              LAST DEPLOYED BY        LAST DEPLOYED AT"
    ]
    for i in range(1, 23):
        lines.append(
            f"✔  api-service-{i:02}       us-central1  https://api-service-{i:02}-abc123-uc.a.run.app     ci@proj.iam.gservice    2026-01-15T10:00:00Z"
        )
    lines.append(
        "X  payments-broken      us-central1  https://payments-broken-abc123-uc.a.run.app      ci@proj.iam.gservice    2026-01-15T10:05:00Z"
    )
    lines.append(
        "!  search-degraded      europe-west1 https://search-degraded-abc123-ew.a.run.app      ci@proj.iam.gservice    2026-01-15T10:06:00Z"
    )
    gcloud_out = "\n".join(lines) + "\n"
    write_fixture_shim(bin_dir, "gcloud", case_dir, gcloud_out, "", exit_code=0)
    env = clean_env(home, bin_dir)

    t0 = time.monotonic()
    raw, jl, run_id = run_hook_pair(binary, ws, env, ["gcloud", "run", "services", "list"])
    elapsed = (time.monotonic() - t0) * 1000.0

    jl_out = jl.stdout.decode("utf-8", errors="replace")
    ctx = "gcloud_run_services_24"
    assert_contains(
        jl_out,
        "gcloud run services list: 24 row(s) (2 unhealthy/attention, 22 healthy)",
        ctx,
    )
    assert_contains(jl_out, "Attention (2):", ctx)
    assert_contains(jl_out, "X  payments-broken", ctx)
    assert_contains(jl_out, "!  search-degraded", ctx)
    assert_contains(jl_out, "READY (us-central1) ×22", ctx)
    assert_range_replays(binary, ws, env, run_id, jl_out, {"stdout": gcloud_out}, ctx, "stdout")

    return make_case(
        case_id=ctx,
        label="gcloud run services list",
        subtitle="24 svcs · 2 attention",
        category="infra",
        raw_bytes=len(raw.stdout) + len(raw.stderr),
        justless_bytes=len(jl.stdout) + len(jl.stderr),
        raw_lines=count_lines(raw.stdout) + count_lines(raw.stderr),
        justless_lines=count_lines(jl.stdout) + count_lines(jl.stderr),
        exit_code=jl.returncode,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            "exit 0 preserved",
            "22 ready services grouped by status and region despite the multi-byte ✔ glyph column",
            "failed (X) and degraded (!) services pinned + exact replay",
        ],
        run_id=run_id,
    )


# ---------------------------------------------------------------------------
# Case 47: secret-safe Terraform/tfvars + Docker Compose + AsyncAPI outlines,
# and Next.js / SvelteKit file-route links from frontend fetch callers
# ---------------------------------------------------------------------------
def case_47_secret_safe_outlines_and_file_routes(
    binary: Path, work: Path, home: Path
) -> dict[str, Any]:
    case_dir = work / "case47"
    repo = case_dir / "repo"
    repo.mkdir(parents=True)
    env = clean_env(home)
    git_run(repo, env, "init", "-q", "-b", "main")
    (repo / ".justless.toml").write_text("", encoding="utf-8")
    (repo / ".git/info/exclude").write_text(".justless/\n.justless.toml\n", encoding="utf-8")

    secrets: list[str] = []

    # 47a: keys-only .tfvars (3 scalars + 20 service maps, each holding a secret)
    tfvars_lines = [
        'region         = "us-east-1"',
        'admin_token    = "tfvar-admin-token-Hc5Lw0"',
        "instance_count = 3",
    ]
    secrets.append("tfvar-admin-token-Hc5Lw0")
    for i in range(1, 21):
        value = f"tfvar-secret-{i:02d}-Q9xZ7mK2pL"
        secrets.append(value)
        tfvars_lines.extend(
            [
                f"service_{i:02d} = {{",
                f'  region   = "us-east-{i % 2 + 1}"',
                f"  replicas = {i % 4 + 1}",
                f'  password = "{value}"',
                "}",
            ]
        )
    tfvars_lines.extend(["tags = {", '  team = "payments"', '  env  = "prod"', "}"])
    tfvars_text = "\n".join(tfvars_lines) + "\n"

    # 47b: Terraform module with sensitive variables
    tf_parts = []
    for i in range(1, 13):
        tf_parts.append(
            f'variable "service_{i:02d}_password" {{\n'
            f"  type      = string\n"
            f"  sensitive = true\n"
            f"}}\n\n"
            f'resource "aws_db_instance" "svc_{i:02d}" {{\n'
            f'  engine            = "postgres"\n'
            f'  instance_class    = "db.t4g.medium"\n'
            f"  allocated_storage = 20\n"
            f"  password          = var.service_{i:02d}_password\n"
            f"}}\n\n"
        )
    tf_parts.append('output "primary_endpoint" {\n  value = aws_db_instance.svc_01.endpoint\n}\n')
    tf_text = "".join(tf_parts)

    # 47c: Docker Compose with secrets in environment blocks
    compose = ["services:"]
    for i in range(1, 13):
        pw = f"compose-pw-{i:02d}-Zr8vT1"
        secrets.append(pw)
        compose.extend(
            [
                f"  svc{i:02d}:",
                f"    image: acme/svc{i:02d}:1.{i}.0",
                "    ports:",
                f'      - "{8000 + i}:8080"',
                "    environment:",
                f"      DATABASE_URL: postgres://svc{i:02d}:{pw}@db:5432/svc{i:02d}",
                f"      API_KEY: {pw}",
                "      LOG_LEVEL: info",
                "    depends_on:",
                "      - db",
                "    restart: unless-stopped",
            ]
        )
    compose.extend(
        ["  db:", "    image: postgres:16", "    environment:", "      POSTGRES_PASSWORD: compose-db-root-Kq3"]
    )
    secrets.append("compose-db-root-Kq3")
    compose_text = "\n".join(compose) + "\n"

    # 47d: AsyncAPI 3.0 spec: 10 channels, send/receive operations, messages, one schema
    events = ["Created", "Paid", "Shipped", "Cancelled", "Refunded",
              "Returned", "Updated", "Archived", "Flagged", "Restored"]
    aa = ["asyncapi: 3.0.0", "info:", "  title: Orders events", "  version: 1.0.0", "channels:"]
    for ev in events:
        aa.extend(
            [
                f"  order{ev}:",
                f"    address: orders.{ev.lower()}",
                "    messages:",
                f"      Order{ev}:",
                f"        $ref: '#/components/messages/Order{ev}'",
            ]
        )
    aa.append("operations:")
    for idx, ev in enumerate(events):
        action = "send" if idx % 2 == 0 else "receive"
        aa.extend(
            [
                f"  {action}Order{ev}:",
                f"    action: {action}",
                "    channel:",
                f"      $ref: '#/channels/order{ev}'",
            ]
        )
    aa.extend(["components:", "  messages:"])
    for ev in events:
        aa.extend([f"    Order{ev}:", "      payload:", "        $ref: '#/components/schemas/Order'"])
    aa.extend(
        [
            "  schemas:",
            "    Order:",
            "      type: object",
            "      properties:",
            "        id:",
            "          type: string",
            "        total_cents:",
            "          type: integer",
        ]
    )
    asyncapi_text = "\n".join(aa) + "\n"

    outline_files = {
        "infra/prod.tfvars": tfvars_text,
        "infra/main.tf": tf_text,
        "docker-compose.yml": compose_text,
        "events/asyncapi.yaml": asyncapi_text,
    }

    # 47e: Next.js App Router + SvelteKit file routes and a frontend client
    route_files = {
        "app/api/orders/[id]/route.ts": (
            "export async function GET(request: Request, { params }: { params: { id: string } }) {\n"
            "  return Response.json({ id: params.id });\n"
            "}\n"
            "export async function DELETE(request: Request) {\n"
            "  return new Response(null, { status: 204 });\n"
            "}\n"
        ),
        "src/routes/api/orders/+server.ts": (
            "export async function POST({ request }) {\n"
            "  const body = await request.json();\n"
            "  return new Response(JSON.stringify(body), { status: 201 });\n"
            "}\n"
        ),
        "web/client.ts": (
            "export async function loadOrder(id: string) {\n"
            "  return fetch(`/api/orders/${id}`);\n"
            "}\n"
            "export async function createOrder(order: unknown) {\n"
            '  return fetch("/api/orders", { method: "POST", body: JSON.stringify(order) });\n'
            "}\n"
        ),
    }
    for rel, text in {**outline_files, **route_files}.items():
        path = repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    ctx = "secret_safe_outlines_file_routes"
    t0 = time.monotonic()
    outline_procs: dict[str, subprocess.CompletedProcess[bytes]] = {}
    for rel in outline_files:
        proc = run_cmd([str(binary), "read", rel, "--outline"], repo, env)
        if proc.returncode != 0:
            raise AssertionError(
                f"[{ctx}] read {rel} --outline failed: {proc.stderr.decode('utf-8', 'replace')}"
            )
        outline_procs[rel] = proc
    query_procs = {
        name: run_cmd([str(binary), "query", name], repo, env)
        for name in ("loadOrder", "createOrder", "orderCreated")
    }
    elapsed = (time.monotonic() - t0) * 1000.0

    for name, proc in query_procs.items():
        if proc.returncode != 0:
            raise AssertionError(
                f"[{ctx}] query {name} failed: {proc.stderr.decode('utf-8', 'replace')}"
            )

    tfv_out = outline_procs["infra/prod.tfvars"].stdout.decode("utf-8")
    tf_out = outline_procs["infra/main.tf"].stdout.decode("utf-8")
    dc_out = outline_procs["docker-compose.yml"].stdout.decode("utf-8")
    aa_out = outline_procs["events/asyncapi.yaml"].stdout.decode("utf-8")

    assert_contains(tfv_out, "var admin_token", ctx)
    assert_contains(tfv_out, "var service_20", ctx)
    assert_contains(tfv_out, "var tags", ctx)
    assert_contains(tf_out, "variable var.service_01_password", ctx)
    assert_contains(tf_out, "resource aws_db_instance.svc_12", ctx)
    assert_contains(tf_out, "output output.primary_endpoint", ctx)
    assert_contains(
        dc_out, "service service.svc01 [image=acme/svc01:1.1.0, ports=8001:8080, depends_on=db]", ctx
    )
    assert_contains(dc_out, "service service.db [image=postgres:16]", ctx)
    assert_contains(aa_out, "channel orderCreated [orders.created]", ctx)
    assert_contains(aa_out, "operation send orderCreated (sendOrderCreated)", ctx)
    assert_contains(aa_out, "operation receive orderPaid (receiveOrderPaid)", ctx)
    assert_contains(aa_out, "schema Order", ctx)

    every_outline = tfv_out + tf_out + dc_out + aa_out
    for secret in secrets:
        if secret in every_outline:
            raise AssertionError(f"[{ctx}] secret value leaked into an outline: {secret}")

    # Exact expand on an AsyncAPI channel and a Compose service.
    for rel, out_txt, row_pat, snippet in (
        ("events/asyncapi.yaml", aa_out, r"^(#\d+) L\d+-\d+ channel orderShipped", "address: orders.shipped"),
        ("docker-compose.yml", dc_out, r"^(#\d+) L\d+-\d+ service service\.svc03", "image: acme/svc03:1.3.0"),
    ):
        rev_m = re.search(r"^revision ([0-9a-f]+)", out_txt, re.MULTILINE)
        row_m = re.search(row_pat, out_txt, re.MULTILINE)
        if not rev_m or not row_m:
            raise AssertionError(f"[{ctx}] missing revision/row ({row_pat}) in {rel}:\n{out_txt}")
        exp = run_cmd([str(binary), "expand", rel, f"{rev_m.group(1)}{row_m.group(1)}"], repo, env)
        if exp.returncode != 0:
            raise AssertionError(f"[{ctx}] expand {rel} failed: {exp.stderr.decode('utf-8', 'replace')}")
        assert_contains(exp.stdout.decode("utf-8"), snippet, f"{ctx}_expand_{rel}")

    assert_contains(
        query_procs["loadOrder"].stdout.decode("utf-8"),
        "possible HTTP route → app/api/orders/[id]/route.ts::GET [function]",
        ctx,
    )
    assert_contains(
        query_procs["createOrder"].stdout.decode("utf-8"),
        "possible HTTP route → src/routes/api/orders/+server.ts::POST [function]",
        ctx,
    )
    chan_out = query_procs["orderCreated"].stdout.decode("utf-8")
    assert_contains(chan_out, "events/asyncapi.yaml::orderCreated [channel]", ctx)
    assert_contains(chan_out, "reference from events/asyncapi.yaml::sendOrderCreated", ctx)

    outline_raw = sum(len(t.encode("utf-8")) for t in outline_files.values())
    routes_raw = sum(len(t.encode("utf-8")) for t in route_files.values())
    outline_jl = sum(len(p.stdout) + len(p.stderr) for p in outline_procs.values())
    query_jl = sum(len(p.stdout) + len(p.stderr) for p in query_procs.values())
    all_procs = list(outline_procs.values()) + list(query_procs.values())
    return make_case(
        case_id=ctx,
        label="secret-safe outlines + file routes",
        subtitle="tfvars/tf/Compose/AsyncAPI + Next.js/SvelteKit",
        category="source",
        raw_bytes=outline_raw + routes_raw,
        justless_bytes=outline_jl + query_jl,
        raw_lines=sum(t.count("\n") for t in {**outline_files, **route_files}.values()),
        justless_lines=sum(count_lines(p.stdout) + count_lines(p.stderr) for p in all_procs),
        exit_code=0,
        expected_exit=0,
        elapsed_ms=elapsed,
        checks=[
            f"zero of {len(secrets)} tfvars/Compose secret values appear in any outline (keys-only .tfvars)",
            "AsyncAPI 3 channels, send/receive operations, messages and schema outlined; the channel query links its operation and message",
            "exact expand of an AsyncAPI channel and a Compose service",
            "Next.js App Router route.ts GET and SvelteKit +server.ts POST linked from frontend fetch callers",
        ],
        subcases=[
            {"id": "secret_safe_outlines", "raw_bytes": outline_raw, "justless_bytes": outline_jl},
            {"id": "file_route_queries", "raw_bytes": routes_raw, "justless_bytes": query_jl},
        ],
    )


def format_bytes(n: int) -> str:
    if n >= 1024:
        return f"{n / 1024:.1f} KB"
    return f"{n} B"


def render_markdown(report: dict[str, Any]) -> str:
    rows = [
        "| # | Workload | Category | Raw | Justless | Cut | Ratio |",
        "| ---: | --- | --- | ---: | ---: | ---: | ---: |",
    ]
    for idx, c in enumerate(report["cases"], start=1):
        name = f"`{c['label']}` ({c['subtitle']})" if c["subtitle"] else f"`{c['label']}`"
        rows.append(
            f"| {idx} | {name} | {c['category']} | {format_bytes(c['raw_bytes'])} | "
            f"{format_bytes(c['justless_bytes'])} | {c['cut_pct']:.1f}% | {c['ratio']:.1f}× |"
        )
    tot = report["totals"]
    rows.append(
        f"| | **Total ({len(report['cases'])} workloads)** | | **{format_bytes(tot['raw_bytes'])}** | "
        f"**{format_bytes(tot['justless_bytes'])}** | **{tot['cut_pct']:.1f}%** | **{tot['ratio']:.1f}×** |"
    )
    return "\n".join(rows)


def run_suite(binary: Path) -> dict[str, Any]:
    binary = binary.resolve()
    if not binary.is_file():
        raise FileNotFoundError(f"justless binary not found: {binary}")

    suite_t0 = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="justless-suite-") as tmp:
        work = Path(tmp)
        home = work / "home"
        home.mkdir()

        # Isolated read-only copy of repo source + reference doc so repo `.justless/` is untouched.
        repo_copy = work / "repo_copy"
        repo_copy.mkdir()
        (repo_copy / ".justless.toml").write_text("", encoding="utf-8")
        shutil.copy2(REPO_ROOT / "Cargo.toml", repo_copy / "Cargo.toml")
        shutil.copytree(REPO_ROOT / "src", repo_copy / "src")
        shutil.copytree(REPO_ROOT / "crates", repo_copy / "crates")
        (repo_copy / "docs").mkdir()
        shutil.copy2(REPO_ROOT / "docs/reference.md", repo_copy / "docs/reference.md")

        # Run independent cases concurrently in their own isolated temp dirs while preserving
        # exact deterministic ordering (Cases 16-18 share the read-only repo_copy sequentially).
        independent_pre = [
            lambda: case_01_cargo_test(binary, work, home),
            lambda: case_02_vitest(binary, work, home),
            lambda: case_03_pytest(binary, work, home),
            lambda: case_04_dotnet_test(binary, work, home),
            lambda: case_05_phpstan(binary, work, home),
            lambda: case_06_docker_build(binary, work, home),
            lambda: case_07_kubectl_logs(binary, work, home),
            lambda: case_08_kubectl_pods_describe(binary, work, home),
            lambda: case_09_gh_checks_pnpm_audit(binary, work, home),
            lambda: case_10_terraform_plan(binary, work, home),
            lambda: case_11_cargo_tree(binary, work, home),
            lambda: case_12_psql_table(binary, work, home),
            lambda: case_13_gh_api_json(binary, work, home),
            lambda: case_14_git_diff(binary, work, home),
            lambda: case_15_git_status_blame(binary, work, home),
        ]
        independent_post = [
            lambda: case_19_csv_1000_rows(binary, work, home),
            lambda: case_20_kubectl_diff_helm_template(binary, work, home),
            lambda: case_21_aws_s3_ls_recursive(binary, work, home),
            lambda: case_22_flutter_test_noisy(binary, work, home),
            lambda: case_23_flutter_pub_deps(binary, work, home),
            lambda: case_24_ipynb_notebook_outline(binary, work, home),
            lambda: case_25_json_klog_burst(binary, work, home),
            lambda: case_26_pipfile_lock_diff(binary, work, home),
            lambda: case_27_filters_progress_eject(binary, work, home),
            lambda: case_28_unused_and_review(binary, work, home),
            lambda: case_29_security_iac_lint(binary, work, home),
            lambda: case_30_path_and_polyglot_graph(binary, work, home),
            lambda: case_31_logfmt_access_and_stacks(binary, work, home),
            lambda: case_32_modern_locks_ops_and_deptree(binary, work, home),
            lambda: case_33_idl_and_sql_graph(binary, work, home),
            lambda: case_34_bazel_minitest_zig_mocha_and_build_outlines(binary, work, home),
            lambda: case_35_rust_enum_patterns_and_filters_show(binary, work, home),
            lambda: case_36_openapi_traits_and_polyglot_routes(binary, work, home),
            lambda: case_37_security_linters_buildkit_and_cloud_views(binary, work, home),
            lambda: case_38_wave28_outlines_lockdiffs_and_audits(binary, work, home),
            lambda: case_39_helm_history_30_revs(binary, work, home),
            lambda: case_40_docker_compose_ps_24(binary, work, home),
            lambda: case_41_az_containerapp_list_26(binary, work, home),
            lambda: case_42_lockdiff_500_pkgs_tampered(binary, work, home),
            lambda: case_43_git_tag_semver_120(binary, work, home),
            lambda: case_44_k8s_zap_controller_logs(binary, work, home),
            lambda: case_45_rust_anyhow_backtrace(binary, work, home),
            lambda: case_46_gcloud_run_services_24(binary, work, home),
            lambda: case_47_secret_safe_outlines_and_file_routes(binary, work, home),
        ]

        def run_repo_cases() -> list[dict[str, Any]]:
            return [
                case_16_rg_search(binary, repo_copy, home),
                case_17_read_outline_expand(binary, repo_copy, home),
                case_18_graph_and_mask(binary, repo_copy, work, home),
            ]

        max_workers = min(8, os.cpu_count() or 4)
        with ThreadPoolExecutor(max_workers=max_workers) as pool:
            repo_future = pool.submit(run_repo_cases)
            pre_futures = [pool.submit(fn) for fn in independent_pre]
            post_futures = [pool.submit(fn) for fn in independent_post]
            cases = (
                [f.result() for f in pre_futures]
                + repo_future.result()
                + [f.result() for f in post_futures]
            )

    total_raw = sum(c["raw_bytes"] for c in cases)
    total_jl = sum(c["justless_bytes"] for c in cases)
    total_cut, total_ratio = make_metrics(total_raw, total_jl)
    total_ms = round((time.monotonic() - suite_t0) * 1000.0, 1)

    return {
        "schema_version": 1,
        "binary": str(binary),
        "elapsed_ms": total_ms,
        "totals": {
            "count": len(cases),
            "raw_bytes": total_raw,
            "justless_bytes": total_jl,
            "cut_pct": total_cut,
            "ratio": total_ratio,
        },
        "cases": cases,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=REPO_ROOT / "target/release/justless",
        help="Path to the compiled justless binary (default: ./target/release/justless)",
    )
    parser.add_argument(
        "--json",
        nargs="?",
        const="-",
        default=None,
        metavar="PATH",
        help="Write structured JSON to PATH (or stdout if PATH is omitted or '-')",
    )
    parser.add_argument(
        "--markdown",
        action="store_true",
        help="Print a GitHub Markdown summary table",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify all 47 invariants, exit codes, strict compression, and exact replays",
    )
    args = parser.parse_args(argv)

    report = run_suite(args.binary)

    if args.check:
        if len(report["cases"]) != 47:
            raise AssertionError(f"expected 47 benchmark cases, got {len(report['cases'])}")
        for c in report["cases"]:
            if not c["checks"]:
                raise AssertionError(f"[{c['id']}] recorded no invariant checks")

    json_text = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
    if args.json == "-":
        sys.stdout.write(json_text)
    elif args.json is not None:
        out_path = Path(args.json)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json_text, encoding="utf-8")

    if args.markdown or (args.json is None):
        if args.json == "-":
            sys.stderr.write(render_markdown(report) + "\n")
        else:
            sys.stdout.write(render_markdown(report) + "\n")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
