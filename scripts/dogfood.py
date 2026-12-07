#!/usr/bin/env python3
"""Measure how Justless serves the agents that develop it.

`net` replays a frozen copy of Claude Code transcripts through the post-run
hooks of two Justless builds. Each build runs in its own clone of the
repository, with fresh `.justless/` state and its own HOME and XDG folders,
so neither sees the other's state, the live `.justless/` or real agent
settings. Results go through in timestamp order. Both builds are compared on
the results that both replayed without error.

Net kept out is the bytes the hooks kept out, minus the bytes agents are
expected to fetch back because a result was shortened.
- A fetch-back is a call, within RECOVERY_WINDOW calls and before any edit,
  that retrieves the result's run, runs the same command in the same folder
  again, or reads, searches or diffs a file whose content the result showed.
- Agents make such calls after results that were not shortened too, so only
  the excess counts: for each command family, the fetch-back rate after live
  previews and outlines minus the rate after the family's unchanged results,
  pulled toward the excess pooled over all families and never below 0.
- Each expected fetch-back costs the bytes such fetches returned, at most the
  result's own size, plus CALL_BYTES for the call.
- Context the hooks add counts against the build.

The gate fails, exiting 1, when:
- nothing replayed;
- the new build fails on a result the old one replayed;
- the new build keeps out less than the old one.

`live` prints diagnostics for transcripts since a date:
- how often Justless touched shell calls, and which subcommands agents typed;
- reads that returned more than `read_outline_lines` lines, ranged reads of
  larger files, and symbol-shaped greps;
- output cut with `| head`, recoveries and identical reruns;
- Justless's own error messages, failed edits, and commands auto mode sent
  back because a hook rewrote them.
Each live session is a different task, so these show trends, not proof.

Both print counts, byte totals, family labels and subcommand names only,
never transcript text.

The replay is an estimate:
- it covers results that reached the model unchanged, plus results a live
  hook shortened whose run is still archived;
- it uses the files of the cloned commit;
- it cannot see pre-command routing;
- it cannot see how an agent would have acted on a different result.
"""

import argparse
import collections
import concurrent.futures
import datetime
import glob
import json
import os
import re
import shlex
import stat
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import context_spend as spend  # noqa: E402  transcript helpers and run-footer patterns

# One extra tool call costs about as much as 3.5 KB of output kept until the
# session ends (docs/benchmarks.md, "Clearing old tool results").
CALL_BYTES = 3584
READ_OUTLINE_LINES = 600
# Claude Code saves Bash output over PERSIST_CHARS characters to a file and
# shows the model its first PREVIEW_CHARS (`justless_hooks::postroute`).
PERSIST_CHARS = 30_000
PREVIEW_CHARS = 2_000
HOOKS = {"Bash": "after-bash", "Read": "after-read", "Grep": "after-search", "Glob": "after-search"}
ISOLATED = (
    "HOME",
    "XDG_STATE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "GEMINI_CONFIG_DIR",
    "GEMINI_CLI_HOME",
    "JUSTLESS_TEST_AGY_CONFIG_DIR",
    "JUSTLESS_TEST_AGY_HOME",
    "JUSTLESS_TEST_CURSOR_CONFIG_DIR",
    "JUSTLESS_TEST_GEMINI_CONFIG_DIR",
)
DROPPED = ("CLAUDE_PROJECT_DIR", "JUSTLESS_SESSION", "JUSTLESS_DISABLE")
TWO_WORDS = {"git", "cargo", "justless", "npm", "pnpm", "go", "docker", "kubectl", "gh"}
# Steps that set a command line up rather than name what it runs.
FILLER = {"cd", "pushd", "popd", "date", "echo", "printf", "export", "set", "true", ":", "pwd", "sleep", "clear"}
SUBCOMMANDS = set(
    "affected code context discover doctor edit exec expand find help history index init learn log lookup map mask "
    "mcp move pack path proxy query read recall rename resume review rewrite run search stats statusline test wrap "
    "hook-claude hook-agy hook-codex hook-cursor hook-gemini hook-copilot".split()
)
# A family's rates are pulled toward the pooled ones as if it had PRIOR_RESULTS
# more results at those rates, so a family seen a few times is priced mostly
# from the pool.
PRIOR_RESULTS = 10
RECOVERY_WINDOW = 10
LINE_CAP = 8_000_000
EDITS = {"Edit", "MultiEdit", "Write", "NotebookEdit"}
SOURCE = (
    ".rs .py .ts .tsx .js .jsx .mjs .cjs .go .java .kt .scala .c .h .cc .cpp .hpp .cs .swift .rb .php .ex .exs"
    " .lua .zig .sh .sql"
).split()
IDENTIFIER = re.compile(r"\\?b?[A-Za-z_][A-Za-z0-9_]{2,}(?:\\b)?")
DEFINITION = re.compile(
    r"\b(?:fn|struct|enum|trait|impl|class|def|type|const|static|mod|interface|func)\b\s*\\?s?[+*]?\s*[A-Za-z_]"
)
HEAD_CUT = re.compile(r"\|\s*head\s+(?:-n\s*)?-?(\d+)\s*$")
# Programs whose output shows the content of the files they name, so a later
# read of such a file may fetch what a shortened result left out.
READERS = set(
    "cat sed head tail nl less more bat awk cut sort uniq column jq yq grep rg ag xxd od strings diff".split()
)
GIT_READERS = {"diff", "show", "blame"}
JUSTLESS_READERS = {"expand", "code", "read", "context", "log", "search", "recall"}
FILE_NAME = re.compile(r"[^/]*[^/.]\.[A-Za-z0-9]{1,8}\Z")
RAW_READ = re.compile(
    r"(?:^|[;&|]\s*)(?:sed\s+-n\s+'?[\d,]+p'?|cat|head(?:\s+-n?\s*\d+)?|tail(?:\s+-n?\s*\d+)?)\s+([^\s;&|<>'\"]+)"
)
GREP = re.compile(r"(?:^|[;&|]\s*)(?:grep|rg)\s+((?:-\S+\s+)*)(['\"]?)(.+?)\2(?:\s|$)")
# Justless's own error messages: its `justless: ` prefix, except the notice
# that it waits for a lock, and argument errors, which start with a capital
# letter unlike the compiler and lint output that `justless run` passes on.
OWN_ERROR = re.compile(r"(?m)^justless: (?!waiting for )|^error: [A-Z]")
BOUNCE = "auto mode classifier gave no verdict"
RECALL = "[justless recall"
ARCHIVED = "ok, rebuilt from the run archive"


def nbytes(value):
    return len(value.encode("utf-8", "surrogatepass"))


def text(content):
    """A result's text, with any lone surrogate replaced so it encodes."""
    if isinstance(content, list):
        content = "".join(
            part["text"] for part in content if isinstance(part, dict) and isinstance(part.get("text"), str)
        )
    if not isinstance(content, str):
        return ""
    try:
        content.encode("utf-8")
    except UnicodeEncodeError:
        content = content.encode("utf-8", "surrogatepass").decode("utf-8", "replace")
    return content


def string(value):
    return value if isinstance(value, str) else ""


def transcripts(corpus):
    for path in sorted(glob.glob(os.path.join(corpus, "**", "*.jsonl"), recursive=True)):
        if "/memory/" not in path:
            yield path, "agents" if "/subagents/" in path else "main"


def entries(path):
    with open(path, encoding="utf-8", errors="surrogateescape") as handle:
        for line in handle:
            try:
                entry = json.loads(line)
            except (json.JSONDecodeError, UnicodeDecodeError):
                continue
            if isinstance(entry, dict):
                yield entry


def calls(path):
    """Each tool call of one transcript in order, paired with its result, with
    every field checked for type. Only `assistant` and `user` entries count,
    since `api-request-blob` entries repeat earlier messages, and a call the
    transcript wrote twice is yielded once."""
    pending, done = {}, set()
    agent = os.path.basename(path)[len("agent-") : -len(".jsonl")] if "/subagents/" in path else ""
    for entry in entries(path):
        if entry.get("type") not in ("assistant", "user"):
            continue
        message = entry.get("message")
        parts = message.get("content") if isinstance(message, dict) else None
        if not isinstance(parts, list):
            continue
        for part in parts:
            if not isinstance(part, dict):
                continue
            kind = part.get("type")
            key = part.get("id") if kind == "tool_use" else part.get("tool_use_id")
            if not isinstance(key, str) or key in done:
                continue
            if kind == "tool_use":
                args = part.get("input")
                pending[key] = (string(part.get("name")), args if isinstance(args, dict) else {})
            elif kind == "tool_result" and key in pending:
                done.add(key)
                name, args = pending.pop(key)
                content = part.get("content")
                response = entry.get("toolUseResult")
                yield {
                    "name": name,
                    "input": args,
                    "command": string(args.get("command")),
                    "file": string(args.get("file_path")),
                    "content": content if isinstance(content, (str, list)) else "",
                    "response": response if isinstance(response, dict) else None,
                    "error": part.get("is_error") is True,
                    "stamp": string(entry.get("timestamp")),
                    "cwd": string(entry.get("cwd")),
                    "session": string(entry.get("sessionId")),
                    "agent": string(entry.get("agentId")) or agent,
                }


def split_words(segment):
    try:
        return shlex.split(segment)
    except ValueError:
        return [word.strip("\"'") for word in segment.split()]


def steps(command, cwd=""):
    """The steps of a command line that run something, each as its words
    without assignments and the folder it runs in after any earlier `cd`."""
    base = cwd or "/"
    for segment in spend.SEGMENT.split(command):
        words = [word for word in split_words(segment) if not spend.ASSIGNMENT.match(word)]
        if not words:
            continue
        head = os.path.basename(words[0])
        if head in ("cd", "pushd") and len(words) > 1:
            base = os.path.normpath(os.path.join(base, os.path.expanduser(words[1])))
        elif head not in FILLER:
            yield words, base


def family(name, command):
    """A short label for a call: the tool, or the program of a shell command's
    first step (two words for programs with subcommands)."""
    if name != "Bash":
        return name or "other tool"
    for words, _ in steps(command):
        head = os.path.basename(words[0])
        if head in TWO_WORDS and len(words) > 1 and not words[1].startswith("-"):
            return f"{head} {words[1]}"
        return head
    return "other"


def shown_bytes(name, value):
    """The bytes a tool result gives the model, measured like the status line
    (`justless_state::statusline::payload`), plus Bash's two streams, or the
    preview Claude Code shows of a Bash output it saved to a file."""
    if not isinstance(value, dict):
        return 0
    if name == "Bash":
        stdout = string(value.get("stdout"))
        if value.get("persistedOutputPath"):
            return nbytes(stdout[:PREVIEW_CHARS])
        return nbytes(stdout) + nbytes(string(value.get("stderr")))
    if name == "Read":
        file = value.get("file")
        return nbytes(string(file.get("content"))) if isinstance(file, dict) else 0
    if name == "Grep" and value.get("mode") == "content":
        return nbytes(string(value.get("content")))
    names = value.get("filenames")
    names = [item for item in names if isinstance(item, str)] if isinstance(names, list) else []
    return sum(nbytes(item) for item in names) + max(len(names) - 1, 0)


def live_marker(call):
    """How a live hook already changed a result: a run footer on its last line
    that matches the result's size (as `context_spend.result` checks), an
    outline, or a recall marker of a grouped or outlined result. None when the
    result reached the model as the tool returned it."""
    body = text(call["content"])
    if call["name"] == "Bash":
        item = spend.result("Bash", {"command": call["command"]}, body)
        if item["how"] in ("clipped", "named"):
            return "footer", item.get("run")
        return None, None
    if call["name"] == "Read" and (spend.OUTLINE.search(body[:160]) or RECALL in body[:200]):
        return "outline", None
    if call["name"] in ("Grep", "Glob") and RECALL in body:
        return "recall", None
    return None, None


def replayable(call, roots, archive):
    """Why a result can or cannot be replayed: `ok`, ARCHIVED, or a reason to
    skip it. None for calls that are not hook results at all."""
    if call["name"] not in HOOKS or call["error"] or call["response"] is None:
        return None
    if call["name"] == "Bash" and not isinstance(call["response"].get("stdout"), str):
        return None
    if call["name"] == "Read":
        file = call["response"].get("file")
        if not isinstance(file, dict) or not isinstance(file.get("content"), str):
            return None
    if not any(call["cwd"] == root or call["cwd"].startswith(root + os.sep) for root in roots):
        return "outside the repository"
    if call["name"] == "Bash" and spend.runs_tool(call["command"]):
        return "a justless command the agent typed"
    kind, run = live_marker(call)
    if kind == "footer":
        if run and os.path.isfile(os.path.join(archive, run, "stdout")):
            return ARCHIVED
        return "shortened live, run no longer archived"
    if kind == "outline":
        return "outlined live, original not archived"
    if kind == "recall":
        return "grouped live, original not archived"
    return "ok"


def original(call, archive, folder):
    """A live-shortened Bash result with both streams restored from its run.
    Output Claude Code would have saved to a file gets that shape back: its
    first PERSIST_CHARS characters, and a copy of the whole in `folder`."""
    _, run = live_marker(call)
    dropped = ("persistedOutputPath", "persistedOutputSize")
    response = {key: value for key, value in call["response"].items() if key not in dropped}
    streams = {}
    for stream in ("stdout", "stderr"):
        with open(os.path.join(archive, run, stream), "rb") as handle:
            streams[stream] = handle.read().decode("utf-8", "replace")
    response.update(streams)
    if len(streams["stdout"]) + len(streams["stderr"]) > PERSIST_CHARS:
        whole = streams["stdout"] + streams["stderr"]
        path = os.path.join(folder, f"{run}.txt")
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(whole)
        response.update(
            stdout=whole[:PERSIST_CHARS], stderr="", persistedOutputPath=path, persistedOutputSize=nbytes(whole)
        )
    return response


def named_files(words, base):
    """Absolute paths of the files that words name: arguments with an extension,
    resolved against `base`, without a `:LINE` or `#ANCHOR` suffix or a `REV:`
    prefix."""
    found = set()
    for word in words:
        if word.startswith("-"):
            continue
        word = word.split("#", 1)[0]
        for candidate in (word.split(":", 1)[0], word.rsplit(":", 1)[-1]):
            if FILE_NAME.match(os.path.basename(candidate)):
                path = os.path.normpath(os.path.join(base, os.path.expanduser(candidate)))
                if not path.startswith(("/dev/", "/proc/")):
                    found.add(path)
                break
    return found


def reader_files(words, base):
    """The files one step reads, searches or diffs; empty for other programs."""
    head = os.path.basename(words[0])
    if head == "git" and len(words) > 1 and words[1] in GIT_READERS:
        return named_files(words[2:], base)
    if head == "justless":
        rest = words[1:]
        if rest[:1] == ["--root"]:
            rest = rest[2:]
        elif rest[:1] and rest[0].startswith("--root="):
            rest = rest[1:]
        return named_files(rest[1:], base) if rest[:1] and rest[0] in JUSTLESS_READERS else set()
    return named_files(words[1:], base) if head in READERS else set()


def shown_files(call):
    """Files whose content a result showed: the file a Read returned, or those
    the first step of a shell command read, searched or diffed."""
    if call["name"] == "Read":
        return {os.path.normpath(call["file"])} if call["file"] else set()
    for words, base in steps(call["command"], call["cwd"]):
        return reader_files(words, base)
    return set()


def read_files(call):
    """Files a call reads, searches or diffs, in any step."""
    if call["name"] == "Read":
        return {os.path.normpath(call["file"])} if call["file"] else set()
    if call["name"] != "Bash":
        return set()
    found = set()
    for words, base in steps(call["command"], call["cwd"]):
        found |= reader_files(words, base)
    return found


def counted(call):
    """Whether a call is a Bash or Read result the replay could price: it has a
    result, did not fail, and is not a `justless` command the agent typed."""
    if call["name"] not in ("Bash", "Read") or call["response"] is None or call["error"]:
        return False
    return not (call["name"] == "Bash" and spend.runs_tool(call["command"]))


def recovery_model(corpus):
    """Per family, after live previews and outlines ("short") and after results
    that reached the model unchanged ("plain"): how many results, how many an
    agent fetched again within RECOVERY_WINDOW calls and before any edit, and
    the bytes those fetches returned. A fetch retrieves the result's run, runs
    the same command in the same folder again, or reads a file whose content
    the result showed."""
    model = {kind: collections.defaultdict(collections.Counter) for kind in ("short", "plain")}
    for path, _ in transcripts(corpus):
        recent = {"short": [], "plain": []}
        for call in calls(path):
            # After an edit, running or reading the same thing again checks the
            # change; it does not fetch what the earlier result left out.
            if call["name"] in EDITS:
                for kind, items in recent.items():
                    recent[kind] = [item for item in items if item["run"]]
                    for item in recent[kind]:
                        item["files"], item["command"] = set(), None
                continue
            command = call["command"] if call["name"] == "Bash" else ""
            ids = set(spend.RUN.findall(command)) if command and spend.runs_tool(command) else set()
            files = read_files(call)
            for kind, items in recent.items():
                for item in items:
                    if (
                        (item["run"] and item["run"] in ids)
                        or (command and command == item["command"] and call["cwd"] == item["cwd"])
                        or files & item["files"]
                    ):
                        items.remove(item)
                        bucket = model[kind][item["family"]]
                        bucket["fetched"] += 1
                        bucket["fetched bytes"] += nbytes(text(call["content"]))
                        break
            if counted(call):
                marker, run = live_marker(call)
                kind = "short" if marker in ("footer", "outline") else "plain"
                label = family(call["name"], command)
                model[kind][label]["results"] += 1
                recent[kind].append(
                    {
                        "run": run,
                        "command": command,
                        "cwd": call["cwd"],
                        "files": shown_files(call),
                        "family": label,
                        "age": -1,
                    }
                )
            for kind, items in recent.items():
                for item in items:
                    item["age"] += 1
                recent[kind] = [item for item in items if item["age"] < RECOVERY_WINDOW]
    return model


def ratio(part, whole):
    return part / whole if whole else 0.0


class Prices:
    """Expected fetch-back bytes a shortened result causes, by family: the
    fetch-back rate after the family's live previews and outlines above the
    rate after its unchanged results, pulled toward the excess pooled over all
    families and never below 0, times the bytes such a fetch returned (at most
    the result's own size) plus CALL_BYTES."""

    def __init__(self, model):
        short, plain = model["short"], model["plain"]
        self.short = sum(short.values(), collections.Counter())
        self.plain = sum(plain.values(), collections.Counter())
        base = ratio(self.plain["fetched"], self.plain["results"])
        self.plain_rate = {
            label: (bucket["fetched"] + PRIOR_RESULTS * base) / (bucket["results"] + PRIOR_RESULTS)
            for label, bucket in plain.items()
        }
        excess = {
            label: bucket["fetched"] - bucket["results"] * self.plain_rate.get(label, base)
            for label, bucket in short.items()
        }
        self.pooled = max(0.0, ratio(sum(excess.values()), self.short["results"]))
        self.excess = {
            label: max(0.0, (excess[label] + PRIOR_RESULTS * self.pooled) / (short[label]["results"] + PRIOR_RESULTS))
            for label in short
        }
        self.each_pooled = ratio(self.short["fetched bytes"], self.short["fetched"])
        self.each = {
            label: ratio(bucket["fetched bytes"], bucket["fetched"]) if bucket["fetched"] else self.each_pooled
            for label, bucket in short.items()
        }

    def cost(self, label, raw):
        rate = self.excess.get(label, self.pooled)
        return rate * (min(self.each.get(label, self.each_pooled), raw) + CALL_BYTES)

    def summary(self):
        return {
            "shortened results": self.short["results"],
            "fetched after shortened": self.short["fetched"],
            "unchanged results": self.plain["results"],
            "fetched after unchanged": self.plain["fetched"],
            "pooled excess rate": round(self.pooled, 4),
        }


def remap(value, swap):
    if isinstance(value, str):
        return swap(value)
    if isinstance(value, list):
        return [remap(item, swap) for item in value]
    if isinstance(value, dict):
        return {key: remap(item, swap) for key, item in value.items()}
    return value


def inside_project(folder):
    """Whether a folder or any folder above it holds `.justless/` or `.git`."""
    path = os.path.realpath(folder)
    while True:
        if os.path.isdir(os.path.join(path, ".justless")) or os.path.exists(os.path.join(path, ".git")):
            return True
        if os.path.dirname(path) == path:
            return False
        path = os.path.dirname(path)


def isolated_env(folder):
    env = dict(os.environ)
    for key in ISOLATED:
        path = os.path.join(folder, key.lower())
        os.makedirs(path, mode=0o700, exist_ok=True)
        env[key] = path
    for key in DROPPED:
        env.pop(key, None)
    return env


def revision(binary):
    try:
        output = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=10).stdout
    except (OSError, subprocess.TimeoutExpired):
        return "?"
    found = re.search(r"revision ([0-9a-f]{7})", output)
    return found.group(1) if found else "?"


def replay(binary, records, repo, roots, folder):
    """Runs every record through one build in its own clone and state. Returns
    one outcome per record: ("ok", raw, shown, added), ("skip", why) or
    ("error", why)."""
    clone = os.path.join(folder, "checkout")
    subprocess.run(["git", "clone", "--quiet", "--no-local", repo, clone], check=True)
    real_clone = os.path.realpath(clone)
    env = isolated_env(os.path.join(folder, "env"))
    # Agent worktrees under `.claude/worktrees/NAME` were checkouts of the same
    # repository, so their paths map onto the clone as the repository's do.
    worktrees = [re.compile(re.escape(root) + r"/\.claude/worktrees/[^/]+") for root in roots]

    def swap(value):
        for pattern in worktrees:
            value = pattern.sub(clone, value)
        for root in roots:
            value = value.replace(root, clone)
        return value

    outcomes = []
    for record in records:
        payload = remap(record["payload"], swap)
        cwd = payload["cwd"]
        real = os.path.realpath(cwd)
        if real != real_clone and not real.startswith(real_clone + os.sep):
            outcomes.append(("skip", "cwd outside the clone"))
            continue
        if not os.path.isdir(cwd):
            outcomes.append(("skip", "missing cwd"))
            continue
        raw = shown_bytes(record["name"], payload["tool_response"])
        try:
            run = subprocess.run(
                [binary, "hook-claude", HOOKS[record["name"]]],
                input=json.dumps(payload).encode(),
                cwd=cwd,
                env=env,
                capture_output=True,
                timeout=30,
            )
        except subprocess.TimeoutExpired:
            outcomes.append(("error", "timeout"))
            continue
        if run.returncode != 0:
            outcomes.append(("error", f"exit {run.returncode}"))
            continue
        try:
            reply = json.loads(run.stdout) if run.stdout.strip() else {}
        except ValueError:
            outcomes.append(("error", "output is not JSON"))
            continue
        hook = reply.get("hookSpecificOutput") if isinstance(reply, dict) else None
        hook = hook if isinstance(hook, dict) else {}
        updated = hook.get("updatedToolOutput")
        context = hook.get("additionalContext")
        added = nbytes(context) if isinstance(context, str) else 0
        shown = (shown_bytes(record["name"], updated) if isinstance(updated, dict) else raw) + added
        outcomes.append(("ok", raw, shown, added))
    return outcomes


def kb(value):
    return f"{value / 1000:,.1f} KB"


def tally(outcomes, records, common, prices):
    totals = collections.Counter()
    families = collections.defaultdict(collections.Counter)
    for index in common:
        _, raw, shown, added = outcomes[index]
        label = records[index]["family"]
        fetch = prices.cost(label, raw) if shown < raw else 0.0
        for bucket in (totals, families[label]):
            bucket["results"] += 1
            bucket["raw"] += raw
            bucket["shown"] += shown
            bucket["added"] += added
            bucket["fetch"] += fetch
            bucket["shortened"] += shown < raw
    totals["net"] = totals["raw"] - totals["shown"] - totals["fetch"]
    for bucket in families.values():
        bucket["net"] = bucket["raw"] - bucket["shown"] - bucket["fetch"]
    return totals, families


def command_net(options):
    repo = os.path.abspath(options.repo)
    roots = sorted({repo, os.path.realpath(repo)}, key=len, reverse=True)
    corpus = os.path.abspath(os.path.expanduser(options.corpus))
    archive = os.path.abspath(options.archive or os.path.join(repo, ".justless", "runs"))
    builds = {"old": os.path.abspath(options.old), "new": os.path.abspath(options.new)}
    if not os.path.isdir(corpus):
        sys.exit(f"dogfood: no transcripts in {corpus}")
    for binary in builds.values():
        if not os.access(binary, os.X_OK):
            sys.exit(f"dogfood: {binary} is not an executable")
    base = os.environ.get("TMPDIR") or "/var/tmp"
    if inside_project(base):
        sys.exit(f"dogfood: {base} is inside a project; set TMPDIR to a folder outside any repository")
    scratch = tempfile.mkdtemp(prefix="dogfood-", dir=base)
    os.chmod(scratch, 0o700)
    persisted = os.path.join(scratch, "persisted")
    os.makedirs(persisted, mode=0o700)

    reasons = collections.Counter()
    records = []
    for path, _ in transcripts(corpus):
        for call in calls(path):
            why = replayable(call, roots, archive)
            if why is None:
                continue
            reasons[why] += 1
            if why not in ("ok", ARCHIVED):
                continue
            payload = {
                "hook_event_name": "PostToolUse",
                "tool_name": call["name"],
                "tool_input": call["input"],
                "tool_response": original(call, archive, persisted) if why == ARCHIVED else call["response"],
                "cwd": call["cwd"],
                "session_id": call["session"],
            }
            if call["agent"]:
                payload["agent_id"] = call["agent"]
            records.append(
                {
                    "name": call["name"],
                    "family": family(call["name"], call["command"]),
                    "stamp": call["stamp"],
                    "payload": payload,
                }
            )
    records.sort(key=lambda record: record["stamp"])
    if options.limit:
        records = records[: options.limit]
    prices = Prices(recovery_model(corpus))
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        futures = {
            label: pool.submit(replay, binary, records, repo, roots, os.path.join(scratch, label))
            for label, binary in builds.items()
        }
        outcomes = {label: future.result() for label, future in futures.items()}

    old, new = outcomes["old"], outcomes["new"]
    common = [index for index in range(len(records)) if old[index][0] == "ok" and new[index][0] == "ok"]
    regressions = [index for index in range(len(records)) if new[index][0] == "error" and old[index][0] != "error"]
    summary = {
        "corpus results": sum(reasons.values()),
        "rebuilt from the run archive": reasons[ARCHIVED],
        "skipped": {reason: count for reason, count in sorted(reasons.items()) if reason not in ("ok", ARCHIVED)},
        "compared": len(common),
        "scratch": scratch,
        "fetch-backs": prices.summary(),
        "builds": {},
    }
    for label in builds:
        totals, families = tally(outcomes[label], records, common, prices)
        errors = collections.Counter(outcome[1] for outcome in outcomes[label] if outcome[0] == "error")
        skips = collections.Counter(outcome[1] for outcome in outcomes[label] if outcome[0] == "skip")
        summary["builds"][label] = {
            "revision": revision(builds[label]),
            "shortened": totals["shortened"],
            "raw bytes": totals["raw"],
            "shown bytes": totals["shown"],
            "added context bytes": totals["added"],
            "expected fetch-back bytes": round(totals["fetch"]),
            "net bytes": round(totals["net"]),
            "errors": dict(errors),
            "skipped": dict(skips),
            "families": {name: round(bucket["net"]) for name, bucket in families.items()},
        }
    less = [index for index in common if new[index][2] < old[index][2]]
    more = [index for index in common if new[index][2] > old[index][2]]
    summary["new build shows less"] = {"results": len(less), "bytes": sum(old[i][2] - new[i][2] for i in less)}
    summary["new build shows more"] = {"results": len(more), "bytes": sum(new[i][2] - old[i][2] for i in more)}
    delta = summary["builds"]["new"]["net bytes"] - summary["builds"]["old"]["net bytes"]
    summary["delta net bytes"] = delta
    if not common:
        verdict = "fail: no result replayed on both builds"
    elif regressions:
        verdict = f"fail: the new build failed on {len(regressions)} results the old one replayed"
    elif delta < -options.tolerance:
        verdict = f"fail: the new build keeps out {kb(-delta)} less"
    else:
        verdict = "pass"
    summary["verdict"] = verdict
    if options.json:
        print(json.dumps(summary, indent=2, sort_keys=True))
    else:
        report(summary)
    if verdict != "pass":
        sys.exit(1)


def report(summary):
    print(
        f"Corpus: {summary['corpus results']:,} Bash, Read, Grep and Glob results; {summary['compared']:,} compared "
        f"in {summary['scratch']}, {summary['rebuilt from the run archive']:,} of them rebuilt from the run archive"
    )
    for reason, count in summary["skipped"].items():
        print(f"  skipped, {reason}: {count:,}")
    fetches = summary["fetch-backs"]
    print(
        f"Live fetch-backs within {RECOVERY_WINDOW} calls: {fetches['fetched after shortened']:,} of "
        f"{fetches['shortened results']:,} shortened results, {fetches['fetched after unchanged']:,} of "
        f"{fetches['unchanged results']:,} unchanged ones; a shortened result is priced at the excess "
        f"(pooled {fetches['pooled excess rate']:.1%}) times the bytes fetched, plus {CALL_BYTES:,} B a call"
    )
    old, new = summary["builds"]["old"], summary["builds"]["new"]
    rows = [
        ("revision", "revision", str),
        ("shortened results", "shortened", lambda value: f"{value:,}"),
        ("bytes before hooks", "raw bytes", kb),
        ("bytes shown", "shown bytes", kb),
        ("  of which added context", "added context bytes", kb),
        ("expected fetch-back", "expected fetch-back bytes", kb),
        ("net kept out", "net bytes", kb),
    ]
    print(f"{'':28}{'old':>18}{'new':>18}")
    for title, key, show in rows:
        print(f"{title:28}{show(old[key]):>18}{show(new[key]):>18}")
    for label, build in (("old", old), ("new", new)):
        for kind in ("errors", "skipped"):
            for why, count in sorted(build[kind].items()):
                print(f"  {label} build {kind[:-1] if kind == 'errors' else 'skip'}, {why}: {count:,}")
    delta = summary["delta net bytes"]
    print(f"Change in net kept out: {'+' if delta >= 0 else '-'}{kb(abs(delta))}")
    less, more = summary["new build shows less"], summary["new build shows more"]
    if less["results"]:
        print(
            f"  the new build shows less on {less['results']:,} results, {kb(less['bytes'])} in all. Their fetch-back "
            "price is extrapolated from live previews, so a gain from new or deeper cuts is unproven until a later "
            "corpus shows how often agents fetch them back"
        )
    if more["results"]:
        print(f"  the new build shows more on {more['results']:,} results, {kb(more['bytes'])} in all")
    changes = sorted(
        (new["families"].get(name, 0) - old["families"].get(name, 0), name)
        for name in set(old["families"]) | set(new["families"])
    )
    changes = [change for change in changes if change[0]]
    for change, name in (changes[:5] + changes[-5:]) if len(changes) > 10 else changes:
        print(f"  {name}: {'+' if change >= 0 else '-'}{kb(abs(change))}")
    print(f"Gate: {summary['verdict']}")


def head_target(command):
    found = HEAD_CUT.search(command.strip())
    return int(found.group(1)) if found else None


def line_count(path, cache):
    """Lines of a regular file, reading at most LINE_CAP bytes; 0 otherwise."""
    if path not in cache:
        count = 0
        try:
            if stat.S_ISREG(os.stat(path).st_mode):
                with open(path, "rb") as handle:
                    count = handle.read(LINE_CAP).count(b"\n")
        except OSError:
            pass
        cache[path] = count
    return cache[path]


def symbol_grep(command):
    """Whether a `grep` or `rg` searches source for an identifier or a definition."""
    match = GREP.search(command)
    if not match:
        return False
    pattern = match.group(3)
    if not (IDENTIFIER.fullmatch(pattern) or DEFINITION.search(pattern)):
        return False
    rest = command[match.end() :]
    return not rest.strip() or any(ext in rest for ext in SOURCE) or "src" in rest or "crates" in rest


def subcommands(command):
    """The Justless subcommands a command line runs, where a step starts."""
    found = []
    for segment in spend.SEGMENT.split(command):
        words = [word for word in segment.split() if not spend.ASSIGNMENT.match(word)]
        if not words or os.path.basename(words[0].strip("\"'")) != "justless":
            continue
        rest = words[1:]
        if rest[:1] == ["--root"]:
            rest = rest[2:]
        elif rest[:1] and rest[0].startswith("--root="):
            rest = rest[1:]
        if rest:
            found.append(rest[0] if rest[0] in SUBCOMMANDS else "other")
    return found


def command_live(options):
    repo = os.path.abspath(options.repo)
    corpus = os.path.abspath(os.path.expanduser(options.corpus))
    since = options.since or ""
    groups = {"main": collections.Counter(), "agents": collections.Counter()}
    typed = {"main": collections.Counter(), "agents": collections.Counter()}
    lines = {}
    for path, group in transcripts(corpus):
        counts = groups[group]
        seen = set()
        for call in calls(path):
            if call["stamp"] < since:
                continue
            name, command = call["name"], call["command"]
            body = text(call["content"])
            counts[f"bytes {name or 'other tool'}"] += nbytes(body)
            if call["error"] and BOUNCE in body:
                counts["auto-mode bounces after a hook rewrite"] += 1
            if name in EDITS:
                seen.clear()
                if call["error"]:
                    counts["failed edits"] += 1
                continue
            if name == "Read":
                counts["Read calls"] += 1
                file = (call["response"] or {}).get("file")
                file = file if isinstance(file, dict) else {}
                total, returned = file.get("totalLines"), file.get("numLines")
                if live_marker(call)[0] == "outline":
                    counts["Reads outlined by the hook"] += 1
                elif isinstance(returned, int) and returned > READ_OUTLINE_LINES:
                    counts[f"Reads that returned over {READ_OUTLINE_LINES} lines"] += 1
                elif isinstance(total, int) and total > READ_OUTLINE_LINES:
                    counts[f"ranged Reads of files over {READ_OUTLINE_LINES} lines"] += 1
                continue
            if name != "Bash":
                continue
            counts["Bash calls"] += 1
            typed_justless = spend.runs_tool(command)
            if typed_justless or live_marker(call)[0] or "[justless run-" in body:
                counts["Bash calls touched by Justless"] += 1
            if typed_justless:
                typed[group].update(subcommands(command))
                if OWN_ERROR.search(body):
                    counts["Justless error messages in typed commands"] += 1
            if spend.RETRIEVAL.search(command):
                counts["recoveries of a preview"] += 1
            found = RAW_READ.search(command)
            if found and line_count(os.path.join(call["cwd"] or repo, found.group(1)), lines) > READ_OUTLINE_LINES:
                if live_marker(call)[0]:
                    counts[f"shell reads of files over {READ_OUTLINE_LINES} lines, shortened by the hook"] += 1
                elif body.count("\n") >= READ_OUTLINE_LINES:
                    counts[f"shell reads that printed over {READ_OUTLINE_LINES} lines"] += 1
                else:
                    counts[f"ranged shell reads of files over {READ_OUTLINE_LINES} lines"] += 1
            if symbol_grep(command):
                counts["symbol-shaped greps"] += 1
            cut = head_target(command)
            if cut is not None:
                counts["output cut with | head"] += 1
                if body.count("\n") + 1 >= cut:
                    counts["| head cuts that hit their limit"] += 1
            if command in seen:
                counts["identical reruns with no edit between"] += 1
            seen.add(command)
    if options.json:
        print(json.dumps({"since": since, "groups": groups, "justless subcommands typed": typed}, indent=2))
        return
    print(f"Live diagnostics since {since or 'the first transcript'} (main session / subagents)")
    rows = sorted(set(groups["main"]) | set(groups["agents"]))
    for row in rows:
        if not row.startswith("bytes "):
            print(f"  {row}: {groups['main'][row]:,} / {groups['agents'][row]:,}")
    for row in rows:
        if row.startswith("bytes "):
            print(f"  {row[6:]} result bytes: {kb(groups['main'][row])} / {kb(groups['agents'][row])}")
    for group in ("main", "agents"):
        if typed[group]:
            listed = ", ".join(f"{word} {count}" for word, count in typed[group].most_common(12))
            print(f"  justless subcommands typed ({group}): {listed}")


def main():
    repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    slug = re.sub(r"[^A-Za-z0-9]", "-", repo)
    base = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.expanduser("~/.claude")
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--repo", default=repo, help="the checkout the transcripts worked in")
    parser.add_argument(
        "--corpus", default=os.path.join(base, "projects", slug), help="a folder of Claude Code transcripts"
    )
    commands = parser.add_subparsers(dest="command", required=True)
    replaying = commands.add_parser("net", help="replay the corpus through two builds; exit 1 when the new one loses")
    replaying.add_argument("--old", required=True, help="the build to compare against")
    replaying.add_argument("--new", required=True, help="the candidate build")
    replaying.add_argument(
        "--archive", help="a copy of .justless/runs to rebuild live-shortened results from (default: the live one)"
    )
    replaying.add_argument("--tolerance", type=int, default=0, help="bytes of net loss the gate accepts")
    replaying.add_argument("--limit", type=int, default=0, help="replay only the first N results")
    replaying.add_argument("--json", action="store_true")
    diagnosing = commands.add_parser("live", help="usage diagnostics")
    diagnosing.add_argument("--since", help="ISO date or time, such as 2026-12-06")
    diagnosing.add_argument("--json", action="store_true")
    options = parser.parse_args()
    if options.command == "net":
        command_net(options)
        return
    if options.since:
        try:
            datetime.date.fromisoformat(options.since[:10])
        except ValueError:
            parser.error("--since takes an ISO date such as 2026-12-06")
    command_live(options)


if __name__ == "__main__":
    main()
