#!/usr/bin/env python3
"""Measure where the prompt tokens of Claude Code sessions go.

Every request resends the whole conversation, so a tool result is paid for
once when it is written to the prompt cache and again on each later request
that reads it. This reads the Claude Code transcripts of one project and
splits what each request sent between what the session started with, tool
results by tool, what the model wrote and everything else, priced at API list
prices. It then puts three figures on the hooks: what they kept out of the
prompt, what clipping every large Bash and Read result would have kept out,
and how much output one extra tool call costs. It prints token and byte totals
only, never content.

A shortened result counts for what Claude Code would have shown without the
hooks, which is never more than the largest whole result of that tool in the
same transcripts: Claude Code clips a command's output itself. A result counts
for the hooks only when it ends in the marker of a hook-routed run and is as
long as that marker says, which leaves out a marker a test of the tool printed.
A command that runs `justless` itself is not counted for the hooks either.

Last, it replays the clearing `justless wrap claude` asks the API for, as
`plan::decide` in crates/justless_proxy/src/proxy/plan.rs decides it, with the
proxy's defaults or the values given, and prices each clear against the usage
the requests reported. A replay is an estimate: it cannot see what an agent
would have recalled, nor how a smaller prompt would have moved Claude Code's
own summaries, and it does not apply to sessions that already ran through the
proxy, whose transcripts still hold every result.
"""

import argparse
import datetime
import glob
import itertools
import json
import os
import re
import statistics
import time
from collections import Counter

# Dollars per million tokens at API list prices in November 2026: input,
# output, cache read. A cache write costs 1.25 times input for five minutes and
# twice input for an hour. A subscription is billed differently, so the dollar
# figures compare parts of the spend and are not a bill.
RATES = {
    "claude-fable-5-2": (8.0, 40.0, 0.20),
    "claude-opus-5-5": (4.0, 20.0, 0.20),
    "claude-sonnet-5-5": (2.0, 10.0, 0.10),
    "claude-haiku-5-5": (0.10, 0.50, 0.01),
}
CLIP = 4096
# The two footers a clipped run ends in, each with the bytes the command printed.
# The marker a hook-routed run ends in, and the one `justless run` prints when
# an agent or a script types it. Each holds the bytes shown and the bytes printed.
SHOWN = re.compile(r"\[justless (run-\w+) · ([\d.]+) (B|KB|MB|GB) of ([\d.]+) (B|KB|MB|GB) shown")
BYTES = re.compile(r"\[justless (run-\w+)\] exit -?\d+ · (\d+) of (\d+) output bytes")
# What Claude Code adds after a command's output.
TRAILER = re.compile(r"\n+Shell cwd was reset to [^\n]*\s*\Z")
SEGMENT = re.compile(r"&&|\|\||[;|\n(]")
ASSIGNMENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*=(\S*)\Z")
OUTLINE = re.compile(r"revision [0-9a-f]{8,} · (\d+) lines(?: · window L(\d+)-(\d+))?")
RETRIEVAL = re.compile(r"(?:^|[;&|]\s*)justless (?:log|search|recall|expand|context --run)\b")
RUN = re.compile(r"\brun-\w+")
# Kept-out bytes of one clipped result, as the upper edge of each row.
BUCKETS = [(4000, "under 4 KB"), (16000, "4 to 16 KB"), (None, "16 KB or more")]
UNIT = {"B": 1, "KB": 1000, "MB": 1000000, "GB": 1000000000}
# How far a rounded size in a marker can be from the bytes it stands for.
ROUNDING = {"B": 1, "KB": 60, "MB": 60000, "GB": 60000000}
LISTS = ("break even", "sizes", "shortened items", "lives")
ADVICE = "advice the advisor returned"
OTHER = "reminders, attachments and framing"
# What `justless wrap claude` clears with by default: `plan::Options::default`.
# `floor` and `clear-at-least` count the proxy's estimate, UTF-8 bytes / 4, and
# an empty `cold-after` stands for the cache's lifetime plus 15 seconds.
CLEARING = {"keep": "12", "floor": "100000", "clear-at-least": "20000", "payback": "12", "cold-after": ""}
# Where the proxy's idle clock starts: at the previous request's start, as
# `Conversation::last_start` records it, or at the end of its response.
IDLE_FROM = ("start", "end")
MIN_BOUNDARY = 4
PLACEHOLDER_TOKENS = 10
IMAGE_TOKENS = 1600


def size(content):
    """Bytes of text in a message's content."""
    if isinstance(content, str):
        return len(content.encode())
    return sum(
        len(part.get("text", "").encode())
        for part in (content if isinstance(content, list) else [])
        if isinstance(part, dict) and part.get("type") == "text"
    )


def text_of(content):
    if isinstance(content, str):
        return content
    return "".join(part.get("text", "") for part in content or [] if isinstance(part, dict))


def tokens_of(usage):
    """What one pass of a request sent: tokens in all, and its price in input tokens."""
    written = usage.get("cache_creation") or {}
    hour = written.get("ephemeral_1h_input_tokens", 0)
    short = usage.get("cache_creation_input_tokens", 0) - hour
    fresh = usage.get("input_tokens", 0)
    return {
        "input": fresh,
        "read": usage.get("cache_read_input_tokens", 0),
        "written": fresh + short + hour,
        "write cost": fresh + short * 1.25 + hour * 2,
        "out": usage.get("output_tokens", 0),
        "one hour": hour > 0,
    }


def seconds(stamp):
    """Unix seconds of a transcript timestamp, or None."""
    try:
        return datetime.datetime.fromisoformat(str(stamp).replace("Z", "+00:00")).timestamp()
    except ValueError:
        return None


def estimate(content):
    """The proxy's estimate of a result, as `plan::estimate` makes it: its JSON
    bytes / 4, with an image counted as 1,600 tokens. Also the number of images."""
    encoded = lambda value: len(json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode())
    images = [
        part
        for part in (content if isinstance(content, list) else [])
        if isinstance(part, dict) and part.get("type") == "image"
    ]
    bytes_ = encoded(content) - sum(encoded(image) for image in images)
    return -(-bytes_ // 4) + IMAGE_TOKENS * len(images), len(images)


def read_ratio(model):
    """Cache reads as a fraction of the input price: `plan::read_ratio`."""
    if model.startswith(("claude-fable-5-1", "claude-fable-5-2", "claude-mythos-5-1", "claude-mythos-5-2")):
        return 0.025
    if model.startswith(("claude-opus-5-5", "claude-sonnet-5-5")):
        return 0.05
    return 0.10


def payback_ratio(model, one_hour, requests):
    """The smallest ratio of newly cleared tokens to the messages left after a
    move that repays its cache rewrite within `requests` warm requests:
    `plan::payback_ratio`."""
    write, read = (2.0 if one_hour else 1.25), read_ratio(model)
    return (write - read) / (read * requests) if requests else float("inf")


# The table of `payback_ratios_match_the_pricing_table` in plan.rs, so that the
# replay prices a move as the proxy does.
for _model, _five, _hour in [
    ("claude-fable-5-2", 4.083, 6.583),
    ("claude-mythos-5-1-preview", 4.083, 6.583),
    ("claude-opus-5-5", 2.0, 3.25),
    ("claude-sonnet-5-5", 2.0, 3.25),
    ("claude-haiku-5-5", 0.958, 1.583),
    ("claude-opus-4-8", 0.958, 1.583),
]:
    if abs(payback_ratio(_model, False, 12) - _five) > 0.001 or abs(payback_ratio(_model, True, 12) - _hour) > 0.001:
        raise SystemExit(f"payback_ratio for {_model} no longer matches plan.rs")


def runs_tool(command):
    """Whether a command line runs `justless` itself or keeps its binary in a variable."""
    for segment in SEGMENT.split(command):
        for word in segment.split():
            assigned = ASSIGNMENT.match(word)
            if os.path.basename((assigned.group(1) if assigned else word).strip("\"'")) == "justless":
                return True
            if not assigned:
                break
    return False


def result(name, call, content):
    """One tool result: its bytes and, for a Bash or Read result that was
    shortened, what it stood for: the bytes a run printed, or the lines an
    outline replaced. `settle` turns those into bytes kept out."""
    item = {"kind": name or "other tool", "bytes": size(content), "saved": 0, "over": 0, "how": None}
    item["est"], item["images"] = estimate(content)
    if name not in ("Bash", "Read"):
        return item
    text = text_of(content)
    outline = OUTLINE.search(text[:160]) if name == "Read" else None
    # A marker counts as the last line of a result about as long as it says:
    # tests of the tool print markers too, inside longer or shorter output.
    last = TRAILER.sub("", text).rstrip("\n").rsplit("\n", 1)[-1]
    shown, typed = SHOWN.match(last), BYTES.match(last)
    if shown:
        showed, slack = float(shown.group(2)) * UNIT[shown.group(3)], ROUNDING[shown.group(3)]
    elif typed:
        showed, slack = int(typed.group(2)), 1
    if (shown or typed) and -slack <= item["bytes"] - showed <= 400 + slack:
        hooked = shown and not runs_tool(call.get("command", ""))
        item["how"] = "clipped" if hooked else "named"
        item["run"] = (shown or typed).group(1)
        item["stood for"] = int(float(shown.group(4)) * UNIT[shown.group(5)]) if shown else int(typed.group(3))
    elif outline:
        first = int(outline.group(2) or 1)
        last = int(outline.group(3) or outline.group(1))
        item["how"] = "outline"
        item["lines"] = last - first + 1
    elif name == "Read":
        item["lines"] = text.count("\n") + 1
    return item


def settle(sessions):
    """Fill in what each shortened result kept out, and what each whole one
    holds past the clip size. Returns the bytes per line of a whole Read and
    the largest whole result of each tool, which bound what a result stood for."""
    largest, lines, read_bytes = {"Bash": 0, "Read": 0}, 0, 0
    items = [item for requests in sessions for request in requests for item in request["after"]]
    for item in items:
        if item["kind"] in largest and item["how"] is None:
            largest[item["kind"]] = max(largest[item["kind"]], item["bytes"])
            if item.get("lines", 0) > 150:
                lines += item["lines"]
                read_bytes += item["bytes"]
    density = read_bytes / lines if lines else 45.0
    for item in items:
        if item["how"] in ("clipped", "named"):
            item["saved"] = max(0, min(item["stood for"], largest["Bash"] or item["stood for"]) - item["bytes"])
        elif item["how"] == "outline":
            whole = min(item["lines"] * density, largest["Read"] or item["lines"] * density)
            item["saved"] = max(0, int(whole) - item["bytes"])
        elif item["kind"] in largest:
            item["over"] = max(0, item["bytes"] - CLIP)
    return density, largest


def load(path, seen, days):
    """The requests of one transcript in order, each with what it sent and the
    results and messages that followed it. Adds each request's UTC day to `days`.
    The first request also holds the bytes of the messages before it. A request
    starts when the last message it carries was written, and ends with its last
    entry."""
    requests, calls, ids, outlined, runs, position, head, sent_at = [], {}, {}, {}, {}, 0, 0, None
    with open(path, encoding="utf-8", errors="ignore") as handle:
        for line in handle:
            if '"message"' not in line:
                continue
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue
            message = entry.get("message")
            if not isinstance(message, dict):
                continue
            parts = message.get("content")
            stamp = seconds(entry.get("timestamp"))
            if entry.get("type") == "user" and stamp is not None:
                sent_at = stamp
            if entry.get("type") == "assistant":
                usage = message.get("usage")
                if not usage or message.get("model") == "<synthetic>":
                    continue
                key = message.get("id") or entry.get("requestId")
                if key not in ids:
                    if key in seen:
                        continue
                    seen.add(key)
                    days.add(str(entry.get("timestamp") or "")[:10])
                    ids[key] = len(requests)
                    start = sent_at if sent_at is not None else stamp
                    requests.append(
                        {
                            "model": message.get("model"),
                            "calls": 0,
                            "extra": 0.0,
                            "after": [],
                            "at": start,
                            "end": start,
                        }
                    )
                    sent_at = None
                request = requests[ids[key]]
                if stamp is not None:
                    request["end"] = max(request["end"] or stamp, stamp)
                if usage.get("output_tokens", 0) >= request.get("out", 0):
                    # A request that consults the advisor runs the model twice
                    # over the prompt, and the advisor reads the conversation too.
                    passes = [one for one in usage.get("iterations") or [] if isinstance(one, dict)]
                    own = [one for one in passes if one.get("type") == "message"] or [usage]
                    request.update(tokens_of(usage))
                    request["prompt"] = tokens_of(own[0])["read"] + tokens_of(own[0])["written"]
                    request["first written"] = tokens_of(own[0])["written"]
                    request["passes"] = len(own)
                    request["advisor"] = [
                        (one.get("model"), tokens_of(one)) for one in passes if one.get("type") == "advisor_message"
                    ]
                for part in parts if isinstance(parts, list) else []:
                    if isinstance(part, dict) and part.get("type") == "tool_use":
                        request["calls"] += 1
                        calls[part.get("id")] = (ids[key], part.get("name"), part.get("input") or {})
            elif entry.get("type") == "user" and requests:
                results = [
                    part
                    for part in (parts if isinstance(parts, list) else [])
                    if isinstance(part, dict) and part.get("type") == "tool_result"
                ]
                if not results:
                    requests[-1]["after"].append(
                        {"kind": "user", "bytes": size(parts), "saved": 0, "over": 0, "how": None}
                    )
                for part in results:
                    at, name, call = calls.pop(part.get("tool_use_id"), (None, None, {}))
                    position += 1
                    item = result(name, call, part.get("content"))
                    # A call that only fetches what an earlier result left out
                    # is a request the session would not otherwise have made.
                    # It is charged to the result it fetches from, when the
                    # call names that run or reads that file.
                    again, source = False, None
                    if name == "Bash" and RETRIEVAL.search(call.get("command", "")):
                        again = True
                        named = RUN.search(call.get("command", ""))
                        source = runs.get(named.group(0)) if named else None
                    elif name == "Read" and item["how"] is None:
                        seen_at, source = outlined.get(call.get("file_path"), (-99, None))
                        again = position - seen_at <= 20
                    if item["how"] == "outline":
                        outlined[call.get("file_path")] = (position, item)
                    elif item["how"] == "clipped":
                        runs[item["run"]] = item
                    if again and at is not None:
                        requests[at]["extra"] += 1
                        item["again"] = True
                        item["source"] = source if again else None
                    requests[-1]["after"].append(item)
            elif entry.get("type") == "user":
                head += size(parts)
    if requests:
        requests[0]["head"] = head
    return requests


def shrank(before, after):
    """Whether the conversation was summarized between two requests."""
    return after["prompt"] < before["prompt"] - max(2000, before["prompt"] // 20)


def fit(sessions):
    """Tokens one byte of a tool result adds to the next prompt: the median over
    steps that added one large Bash or Read result and what the model wrote."""
    ratios = []
    for requests in sessions:
        for before, after in zip(requests, requests[1:]):
            items = before["after"]
            if len(items) == 1 and items[0]["kind"] in ("Bash", "Read") and items[0]["bytes"] > 6000:
                if before["passes"] == 1 and not shrank(before, after):
                    ratios.append((after["prompt"] - before["prompt"] - before["out"]) / items[0]["bytes"])
    return (statistics.median(ratios) if ratios else None), len(ratios)


def account(requests, per_byte, totals):
    """Split what each request sent between where its tokens came from, and
    price what the hooks kept out and could have kept out."""
    ends, start = {}, 0
    for at in range(1, len(requests) + 1):
        if at == len(requests) or shrank(requests[at - 1], requests[at]):
            for inside in range(start, at):
                ends[inside] = at - 1
            start = at
    held, fresh, before = Counter(), Counter(), None
    for at, request in enumerate(requests):
        rate = RATES.get(request["model"])
        if rate is None:
            totals["unpriced"] += 1
            before = None
            continue
        price, out_price, read_price = (value / 1e6 for value in rate)
        write_price = price * request["write cost"] / request["written"] if request["written"] else price * 1.25
        cost = request["write cost"] * price + request["read"] * read_price
        if before is None or shrank(before, request):
            held = Counter({"carried in" if before is None else "kept after a summary": request["prompt"]})
            fresh = Counter()
        else:
            grown = max(0, request["prompt"] - before["prompt"])
            fresh = Counter({"what the model wrote earlier": before["out"]})
            for item in before["after"]:
                label = "user messages" if item["kind"] == "user" else f"{item['kind']} results"
                if item["how"] in ("clipped", "outline"):
                    label = f"{item['kind']} results the hooks shortened"
                fresh[label] += item["bytes"] * per_byte
            total = sum(fresh.values())
            if total > grown:
                fresh = Counter({label: tokens * grown / total for label, tokens in fresh.items()})
            else:
                fresh[ADVICE if before["advisor"] else OTHER] += grown - total
            held.update(fresh)
            total = sum(held.values())
            if total > request["prompt"] > 0:
                held = Counter({label: tokens * request["prompt"] / total for label, tokens in held.items()})
            # What one token added here costs over the rest of the session, and
            # what one more request costs here.
            life = write_price + read_price * (ends[at] - at)
            one_call = request["prompt"] * read_price
            for item in before["after"]:
                tokens = item["bytes"] * per_byte
                if item["kind"] != "user":
                    # How many later requests read it again.
                    totals["lives"].append((item["bytes"], ends[at] - at))
                if item["kind"] in ("Bash", "Read"):
                    totals["results"] += 1
                    totals["result dollars"] += tokens * life
                    if item["how"] == "named":
                        totals["named"] += 1
                        totals["named bytes"] += item["saved"]
                    elif item["how"]:
                        item["worth"] = item["saved"] * per_byte * life
                        totals["shortened"] += 1
                        totals["saved bytes"] += item["saved"]
                        totals["saved dollars"] += item["worth"]
                        totals["shortened items"].append(item)
                    elif item["over"]:
                        totals["large"] += 1
                        totals["over bytes"] += item["over"]
                        totals["over dollars"] += item["over"] * per_byte * life
                        totals["worth a call"] += item["over"] * per_byte * life > one_call
                        totals["break even"].append(one_call / life / per_byte)
                if item.get("again"):
                    totals["again dollars"] += tokens * life
                    if item.get("source") is not None:
                        source = item["source"]
                        source["fetches"] = source.get("fetches", 0) + 1
                        source["fetched"] = source.get("fetched", 0.0) + tokens * life + cost / max(1, before["calls"])
            if before["calls"] and before["extra"]:
                totals["extra calls"] += before["extra"] / before["calls"]
                totals["extra dollars"] += cost * before["extra"] / before["calls"]
        # New tokens are written to the cache once; everything else is read.
        added = sum(fresh.values())
        new = min(added, request["written"])
        old = max(1.0, sum(held.values()) - new)
        for label, tokens in held.items():
            first = fresh.get(label, 0.0) * new / added if added else 0.0
            totals[("dollars", label)] += first * write_price + (tokens - first) * (cost - new * write_price) / old
            totals[("tokens", label)] += tokens
        totals[("dollars", "writing: thinking, text and tool calls")] += request["out"] * out_price
        advised = 0.0
        for model, sent in request["advisor"]:
            their = RATES.get(model)
            if their:
                advised += (sent["write cost"] * their[0] + sent["read"] * their[2] + sent["out"] * their[1]) / 1e6
                totals["advisor calls"] += 1
                totals["advisor tokens"] += sent["read"] + sent["written"]
                totals["advisor cached"] += sent["read"]
        totals[("dollars", "the advisor reading the conversation")] += advised
        totals["second pass dollars"] += cost * (1 - 1 / request["passes"])
        totals["requests"] += 1
        totals["prompt"] += request["prompt"]
        totals["sent"] += request["read"] + request["written"]
        totals["read"] += request["read"]
        totals["out"] += request["out"]
        totals["dollars"] += cost + request["out"] * out_price + advised
        totals["sizes"].append(request["prompt"])
        before = request


def replay(requests, per_byte, policy, tally):
    """Replay `plan::decide` over one transcript's requests with one policy, and
    price what the clearing would have changed against the usage each request
    reported: the cleared tokens no longer read or written, and the rest of the
    messages written to the cache again by a move on a warm cache."""
    one_hour = any(request.get("one hour") for request in requests)
    cold_after = policy["cold-after"]
    if cold_after is None:
        cold_after = (3600 if one_hour else 300) + 15
    # The proxy estimates UTF-8 bytes / 4, and a token here held 1 / per_byte bytes.
    scale = 1 / (4 * per_byte)
    # The system prompt and tools: the first prompt less the messages before it.
    static = max(0.0, requests[0]["prompt"] - requests[0].get("head", 0) * per_byte)
    uses, boundary, cleared, starts, before = [], 0, 0.0, {}, None
    for request in requests:
        if before is None or shrank(before, request):
            # A summary changes the conversation's first tool call, which keys
            # the proxy's state, so the boundary starts again.
            uses, boundary, cleared, starts = [], 0, 0.0, {}
        else:
            uses += [
                (item["est"], item["bytes"] * per_byte + item["images"] * IMAGE_TOKENS, item["bytes"])
                for item in before["after"]
                if item["kind"] != "user"
            ]
        before = request
        model, now = request["model"] or "", request["at"]
        est_prompt = request["prompt"] * scale
        tally["requests"] += 1
        tally["over floor"] += est_prompt >= policy["floor"]
        # Each model's cache counts as warm within the cold window of its last
        # request; with none known, the request's own model is assumed warm.
        warm = [m for m, start in starts.items() if now is None or cold_after == 0 or now - start <= cold_after]
        cold = cold_after > 0 and bool(starts) and not warm
        target = len(uses) - policy["keep"]
        moved = False
        if target > boundary and target >= MIN_BOUNDARY:
            newly = uses[boundary:target]
            tokens = sum(est for est, _, _ in newly)
            rewrite = max(0.0, (request["prompt"] - static) * scale - sum(est for est, _, _ in uses[:target]))
            rewrite += PLACEHOLDER_TOKENS * target
            threshold = max(payback_ratio(m, one_hour, policy["payback"]) for m in (warm or [model]))
            pays_back = policy["payback"] > 0 and tokens / max(1.0, rewrite) >= threshold
            if est_prompt >= policy["floor"] and tokens >= policy["clear-at-least"] and (cold or pays_back):
                moved, boundary = True, target
                cleared += sum(real for _, real, _ in newly) - PLACEHOLDER_TOKENS * len(newly)
                tally["expired" if cold else "warm"] += 1
                tally["results"] += len(newly)
                tally["bytes"] += sum(size for _, _, size in newly)
                tally["estimated"] += tokens
        clock = request["end"] if policy["idle-from"] == "end" else now
        if clock is not None:
            starts[model] = clock
        rate = RATES.get(model)
        if rate is None:
            tally["unpriced"] += 1
            continue
        price, read_price = rate[0] / 1e6, rate[2] / 1e6
        # A token of the old prompt cost a write if the request wrote most of its
        # prompt to the cache, a read otherwise, and a read on each later pass.
        rewrote = request["first written"] > request["prompt"] / 2
        # A clear the proxy took for one on an expired cache, which the request's
        # own usage shows read most of its prompt from the cache.
        tally["still warm"] += moved and cold and not rewrote
        held = price * request["write cost"] / request["written"] if rewrote and request["written"] else read_price
        held += (request["passes"] - 1) * read_price
        tally["bound"] += held * sum(real for _, real, _ in uses[: max(0, len(uses) - policy["keep"])])
        tally["not sent"] += cleared * request["passes"]
        tally["saved"] += cleared * held
        if moved and not rewrote:
            rest = max(0.0, request["prompt"] - static - cleared - request["first written"])
            tally["rewritten"] += rest
            tally["rewrite cost"] += rest * (price * (2.0 if one_hour else 1.25) - read_price)


def thousands(number):
    """100000 as 100K."""
    return f"{number // 1000}K" if number >= 1000 and number % 1000 == 0 else str(number)


def report_clearing(totals, clearing):
    spent = totals["dollars"]
    print("  clearing old tool results, replayed as `justless wrap claude` would have asked the API to")
    if totals["lives"]:
        weight = sum(size for size, _ in totals["lives"])
        mean = sum(size * life for size, life in totals["lives"]) / weight if weight else 0.0
        median = statistics.median(life for _, life in totals["lives"])
        print(
            f"    a tool result was read again by a median of {median:.0f} later requests, {mean:.0f} weighted by "
            "bytes, before its session ended or was summarized"
        )
    keeps, floors = {}, {}
    for policy, tally in clearing:
        keeps.setdefault(policy["keep"], tally["bound"])
        floors.setdefault(policy["floor"], (tally["over floor"], tally["requests"]))
    for keep, bound in keeps.items():
        print(
            f"    results more than {keep} tool calls old cost ${bound:.0f} to keep, {100 * bound / spent:.1f}% "
            f"of the spend: the most clearing that keeps the newest {keep} can save"
        )
    for floor, (over, requests) in floors.items():
        print(
            f"    the prompt held at least {thousands(floor)} estimated tokens (UTF-8 bytes / 4) on "
            f"{100 * over / max(1, requests):.0f}% of requests"
        )
    print(
        "    keep    floor  at least  payback  cold after  idle from | clears  expired (still warm)  warm |"
        " results    MB | not sent  rewritten |  saved  rewrites     net  of spend"
    )
    for policy, tally in clearing:
        net = tally["saved"] - tally["rewrite cost"]
        after = "TTL + 15s" if policy["cold-after"] is None else f"{policy['cold-after']}s"
        print(
            f"    {policy['keep']:4}  {thousands(policy['floor']):>7}  {thousands(policy['clear-at-least']):>8}  "
            f"{policy['payback']:7}  {after:>10}  {policy['idle-from']:>9} | {tally['expired'] + tally['warm']:6}  "
            f"{tally['expired']:7} {'(' + str(tally['still warm']) + ')':>12}  {tally['warm']:4} | "
            f"{tally['results']:7}  {tally['bytes'] / 1e6:4.1f} | {tally['not sent'] / 1e6:7.1f}M  "
            f"{tally['rewritten'] / 1e6:8.1f}M | ${tally['saved']:5.0f}  ${tally['rewrite cost']:7.0f}  ${net:5.0f}  "
            f"{100 * net / spent:7.1f}%"
        )


def report(name, files, totals, clearing=()):
    requests, spent = totals["requests"], totals["dollars"]
    print()
    print(
        f"{name}: {files} transcript(s), {requests} requests, "
        f"{statistics.median(totals['sizes']) / 1000:.0f}K prompt tokens in the median request"
    )
    print(
        f"  sent {totals['sent'] / 1e6:.0f}M prompt tokens, {100 * totals['read'] / totals['sent']:.1f}% read from "
        f"cache, and received {totals['out'] / 1e6:.1f}M: ${spent:.0f} at list prices"
    )
    print("  where the dollars went, and the share of the prompt each part held")
    rows = sorted(
        ((key[1], value) for key, value in totals.items() if isinstance(key, tuple) and key[0] == "dollars"),
        key=lambda row: -row[1],
    )
    for label, dollars in rows:
        if dollars < spent / 500:
            continue
        tokens = totals[("tokens", label)]
        held = f"{100 * tokens / totals['prompt']:4.1f}% of the prompt" if tokens else ""
        print(f"    {100 * dollars / spent:5.1f}%  ${dollars:7.0f}  {label:40} {held}")
    if totals["advisor calls"]:
        print(
            f"  the advisor: {totals['advisor calls']} calls read {totals['advisor tokens'] / 1e6:.1f}M tokens, "
            f"{100 * totals['advisor cached'] / totals['advisor tokens']:.0f}% from cache; the model's second "
            f"pass over the prompt after each cost ${totals['second pass dollars']:.0f}, counted in the rows above"
        )
    print("  the hooks")
    print(
        f"    Bash and Read results: {totals['results']} results cost ${totals['result dollars']:.0f}, "
        f"{100 * totals['result dollars'] / spent:.1f}% of the spend"
    )
    fetched = totals["extra dollars"] + totals["again dollars"]
    print(
        f"    kept out: {totals['saved bytes'] / 1e6:.2f} MB over {totals['shortened']} results, "
        f"worth ${totals['saved dollars']:.0f}; {totals['extra calls']:.0f} calls fetched lines again for "
        f"${fetched:.0f} (${totals['extra dollars']:.0f} to resend the prompt, ${totals['again dollars']:.0f} "
        f"for what they printed): net ${totals['saved dollars'] - fetched:.0f}, "
        f"{100 * (totals['saved dollars'] - fetched) / spent:.2f}% of the spend"
    )
    if totals["shortened"]:
        # A fetch is charged to a result only when the call names its run or
        # reads its file, so these rows hold fewer fetches than the line above.
        groups = [("Read outlines of at most 600 lines", lambda item: item["how"] == "outline" and item["lines"] <= 600)]
        groups.append(("Read outlines of more than 600 lines", lambda item: item["how"] == "outline" and item["lines"] > 600))
        floor = 0
        for ceiling, label in BUCKETS:
            groups.append(
                (
                    f"command output, {label} kept out",
                    lambda item, low=floor, high=ceiling: item["how"] == "clipped"
                    and item["saved"] >= low
                    and (high is None or item["saved"] < high),
                )
            )
            floor = ceiling or 0
        print("    by kind of result, with the fetches that name its run or read its file")
        for label, wanted in groups:
            rows = [item for item in totals["shortened items"] if wanted(item)]
            if rows:
                worth = sum(item["worth"] for item in rows)
                back = sum(item.get("fetched", 0.0) for item in rows)
                again = sum(1 for item in rows if item.get("fetches"))
                print(
                    f"      {label:44} {len(rows):4} results  {sum(item['saved'] for item in rows) / 1e6:5.2f} MB  "
                    f"worth ${worth:6.2f}  {again:3} fetched from again for ${back:6.2f}  net ${worth - back:7.2f}"
                )
    if totals["named"]:
        print(
            f"    not counted: {totals['named']} results of commands that run `justless` themselves, "
            f"{totals['named bytes'] / 1e6:.2f} MB by the same rule"
        )
    print(
        f"    left whole: {totals['large']} results over {CLIP} bytes hold {totals['over bytes'] / 1e6:.1f} MB "
        f"past it, worth ${totals['over dollars']:.0f}, {100 * totals['over dollars'] / spent:.1f}% of the "
        "spend, if clipping changed nothing else"
    )
    if totals["break even"]:
        print(
            f"    one extra call costs as much as {statistics.median(totals['break even']) / 1000:.0f} KB of "
            f"output kept to the end of the session (median); {100 * totals['worth a call'] / totals['large']:.0f}% "
            "of those large results hold more than that past the clip size"
        )
    if clearing:
        report_clearing(totals, clearing)


def numbers(text):
    """Whole numbers separated by commas; none stands for the proxy's default."""
    try:
        values = [int(part) for part in text.split(",") if part.strip()]
    except ValueError:
        raise argparse.ArgumentTypeError(f"expected whole numbers separated by commas, not {text!r}") from None
    if any(value < 0 for value in values):
        raise argparse.ArgumentTypeError(f"expected numbers of 0 or more, not {text!r}")
    return values or [None]


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--root", default=os.getcwd(), help="the project whose transcripts to read")
    parser.add_argument("--days", type=int, default=30)
    parser.add_argument(
        "--session",
        action="append",
        default=[],
        metavar="ID",
        help="read only this session and its subagents; repeatable",
    )
    group = parser.add_argument_group(
        "clearing replay",
        "the settings of `justless wrap claude`; each takes a list, and every combination is replayed",
    )
    for key, value in CLEARING.items():
        group.add_argument(
            f"--{key}",
            type=numbers,
            default=value,
            metavar="N[,N...]",
            help=f"default {value or 'the cache lifetime plus 15 seconds'}",
        )
    group.add_argument(
        "--idle-from",
        default="start",
        metavar="start[,end]",
        help="where the idle clock starts: the previous request's start, as the proxy measures it (default), "
        "or the end of its response",
    )
    options = parser.parse_args()
    lists = [getattr(options, key.replace("-", "_")) for key in CLEARING]
    if any(None in values for key, values in zip(CLEARING, lists) if key != "cold-after"):
        parser.error("--keep, --floor, --clear-at-least and --payback each need a number")
    lists.append([part.strip() for part in options.idle_from.split(",") if part.strip()])
    if not lists[-1] or any(part not in IDLE_FROM for part in lists[-1]):
        parser.error("--idle-from takes start, end or both")
    policies = [dict(zip([*CLEARING, "idle-from"], values)) for values in itertools.product(*lists)]

    slug = re.sub(r"[^A-Za-z0-9]", "-", os.path.abspath(options.root))
    base = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.expanduser("~/.claude")
    project = os.path.join(base, "projects", slug)
    if not os.path.isdir(project):
        parser.error(f"no transcripts for {slug}")
    since = time.time() - options.days * 86400
    seen, days, sessions = set(), set(), {"main": [], "agents": []}
    for path in sorted(glob.glob(os.path.join(project, "**", "*.jsonl"), recursive=True)):
        wanted = not options.session or any(
            os.path.basename(path) == f"{session}.jsonl" or f"/{session}/" in path for session in options.session
        )
        if wanted and os.path.getmtime(path) >= since and "/memory/" not in path:
            requests = [request for request in load(path, seen, days) if "prompt" in request]
            if requests:
                sessions["agents" if "/subagents/" in path else "main"].append(requests)
    days.discard("")
    if not days:
        chosen = f" in session {', '.join(options.session)}" if options.session else ""
        parser.error(f"no requests in the last {options.days} days for {slug}{chosen}")
    per_byte, steps = fit(sessions["main"] + sessions["agents"])
    if not steps:
        parser.error("no request added one large Bash or Read result, so tokens per byte cannot be measured")
    density, largest = settle(sessions["main"] + sessions["agents"])
    print(f"{slug}: requests on {len(days)} day(s) from {min(days)} to {max(days)} (UTC)")
    print(
        f"A byte of tool result adds {per_byte:.3f} tokens to every later prompt "
        f"({1 / per_byte:.2f} bytes per token, the median of {steps} steps that added one large result)."
    )
    print(
        f"The largest whole result is {largest['Bash'] / 1000:.1f} KB for Bash and {largest['Read'] / 1000:.1f} KB "
        f"for Read, and a whole Read holds {density:.0f} bytes a line: a shortened result counts for no more."
    )
    everything = Counter()
    for key in LISTS:
        everything[key] = []
    combined = [Counter() for _ in policies]
    for group, name in [("main", "Main sessions"), ("agents", "Subagents")]:
        totals = Counter()
        for key in LISTS:
            totals[key] = []
        for requests in sessions[group]:
            account(requests, per_byte, totals)
        if not totals["requests"]:
            continue
        replays = [Counter() for _ in policies]
        for requests in sessions[group]:
            for policy, tally in zip(policies, replays):
                replay(requests, per_byte, policy, tally)
        report(name, len(sessions[group]), totals, list(zip(policies, replays)))
        for whole, part in zip(combined, replays):
            whole.update(part)
        for key, value in totals.items():
            if isinstance(value, list):
                everything[key].extend(value)
            else:
                everything[key] += value
    report("All sessions", len(sessions["main"]) + len(sessions["agents"]), everything, list(zip(policies, combined)))
    print()
    print(
        "Dollars are API list prices and compare parts of the spend; a subscription is billed "
        "differently. What a result costs is its tokens written to the cache once and read on "
        "every later request until the session ends or is summarized. The figures for the "
        "hooks assume the agent would have done the same with the longer output, and count "
        "as fetching again only `justless` lookups and Reads of a file within 20 results of "
        "its outline. The rows by kind charge a fetch to a result only when the call names "
        "its run or reads its file, so they hold fewer fetches than the line above them."
    )
    print()
    print(
        "The clearing replay follows `plan::decide` request by request: the boundary only moves "
        "forward, starts again after a summary, and moves when the cache has expired or the "
        "cleared tokens repay rewriting the rest of the messages within --payback requests. The "
        "proxy's byte estimates come from the reported prompt tokens at the bytes per token "
        "above. Saved is what the cleared results would have cost to read, or to write where "
        "the request rewrote its prompt anyway, from the clear to the session's end or summary; "
        "rewrites is the rest of the messages written instead of read on a warm move. A clear "
        "the proxy takes for one on an expired cache is still warm when the request's own usage "
        "shows it read most of its prompt from the cache, and then pays the rewrite too. It "
        "counts no recall of a cleared result and keeps Claude Code's summaries where they were, "
        "though a smaller prompt would have moved them later. It cannot see whether Claude Code "
        "cleared tool results itself, which makes the proxy leave a conversation alone, nor the "
        "requests a transcript does not record, which also restart the proxy's idle clock, and "
        "it leaves the advisor's reads of the conversation as they were."
    )


if __name__ == "__main__":
    main()
