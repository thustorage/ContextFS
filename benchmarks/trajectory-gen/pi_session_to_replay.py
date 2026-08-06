#!/usr/bin/env python3
"""Convert a pi session JSONL into a replay trajectory (spec JSONL, stdlib only).

Input : a pi session file (~/.pi/agent/sessions/--<cwd>--/<ts>_<uuid>.jsonl),
        format per thirdparty/pi/packages/coding-agent/docs/session-format.md.
Output: JSONL replay trajectory on stdout (or --out):
          one line per replay step, no meta line (the driver prepends meta).

Step kinds emitted:
  think — {"kind":"think","seconds":G}   LLM latency accumulated before the step
  exec  — {"kind":"exec","command":C,"orig_duration_s":D}   from the bash tool
  write — {"kind":"write","path":P,"content":C}             from the write tool
  edit  — {"kind":"edit","path":P,"edits":[{"oldText":O,"newText":N},...]}

Read-only tool calls (read/grep/find/ls) produce no filesystem effects and are
dropped by default; their latency still accumulates into the next think step.
--include-readonly emits them as {"kind":"tool","tool":name,"args":{...}} for
a replay driver that implements the pi tool semantics.

Think-gap semantics: pi records TWO timestamps per entry. The assistant
message's Unix-ms `timestamp` is the stream START (when the request fires,
~1 ms after the previous tool result); the entry's ISO `timestamp` is the
persist time, which is the stream END (assistant messages are appended after
streaming completes). So LLM think time for a step is
(assistant entry ts) - (assistant msg ts), and original tool duration is
(toolResult ts) - (assistant entry ts). Think time of dropped read-only
steps accumulates into the next emitted think step.
"""
import argparse
import json
import sys
from datetime import datetime

MUTATING_TOOLS = {"bash", "write", "edit"}
READONLY_TOOLS = {"read", "grep", "find", "ls"}


def iso_to_ms(s):
    try:
        return int(datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp() * 1000)
    except Exception:
        return None


def load_branch(path):
    """Return (header, ordered entries of the active branch)."""
    entries = []
    header = None
    with open(path, encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            obj = json.loads(line)
            if obj.get("type") == "session":
                header = obj
            else:
                entries.append(obj)
    if not entries:
        raise SystemExit(f"no session entries in {path}")
    by_id = {e["id"]: e for e in entries}
    # Active branch: walk from the last appended entry to the root.
    branch = []
    node = entries[-1]
    while node is not None:
        branch.append(node)
        pid = node.get("parentId")
        node = by_id.get(pid) if pid else None
    branch.reverse()
    return header, branch


def norm_edits(args):
    """Normalize a pi edit call to a list of {oldText,newText} replacements."""
    if "edits" in args and isinstance(args["edits"], list):
        return [
            {"oldText": e["oldText"], "newText": e["newText"]}
            for e in args["edits"]
            if isinstance(e, dict) and "oldText" in e and "newText" in e
        ]
    if "oldText" in args and "newText" in args:
        return [{"oldText": args["oldText"], "newText": args["newText"]}]
    return []


def to_step(name, args):
    """Map a pi tool call to a replay step; None if the call is malformed.

    Models occasionally emit calls missing required arguments; pi rejects
    them with an error tool result, so they had no fs effect in the real
    run and are dropped (counted in stats).
    """
    if name == "bash" and "command" in args:
        return {"kind": "exec", "command": args["command"]}
    if name == "write" and "path" in args and "content" in args:
        return {"kind": "write", "path": args["path"], "content": args["content"]}
    if name == "edit" and "path" in args:
        edits = norm_edits(args)
        if edits:
            return {"kind": "edit", "path": args["path"], "edits": edits}
    return None


def convert(branch, include_readonly=False):
    """Yield replay step dicts, plus a stats dict."""
    steps = []
    dropped_readonly = 0
    dropped_malformed = 0
    pending_gap_ms = 0

    def emit_think():
        nonlocal pending_gap_ms
        if pending_gap_ms > 0:
            steps.append({"kind": "think", "seconds": round(pending_gap_ms / 1000, 3)})
        pending_gap_ms = 0

    for entry in branch:
        if entry.get("type") != "message":
            continue
        msg = entry["message"]
        role = msg.get("role")
        ts = msg.get("timestamp")  # stream start (Unix ms) for assistant msgs
        if ts is None:
            continue
        if role != "assistant":
            continue
        # LLM think time = stream duration (persist time - stream start).
        entry_ms = iso_to_ms(entry.get("timestamp", ""))
        if entry_ms is not None:
            pending_gap_ms += max(0, entry_ms - ts)
        calls = [
            b for b in msg.get("content", [])
            if isinstance(b, dict) and b.get("type") == "toolCall"
        ]
        mutating = [c for c in calls if c.get("name") in MUTATING_TOOLS]
        readonly = [c for c in calls if c.get("name") in READONLY_TOOLS]
        for call in mutating:
            args = call.get("arguments", {})
            step = to_step(call["name"], args)
            if step is None:
                dropped_malformed += 1
                continue
            emit_think()
            step["call_id"] = call.get("id")
            steps.append(step)
        if include_readonly:
            for call in readonly:
                emit_think()
                steps.append(
                    {
                        "kind": "tool",
                        "tool": call["name"],
                        "args": call.get("arguments", {}),
                        "call_id": call.get("id"),
                    }
                )
        else:
            dropped_readonly += len(readonly)

    # Fill original tool durations on emitted steps. Duration of a call is
    # (its toolResult ts) - (baseline); the baseline is the assistant entry's
    # persist ts (stream end ~ tool start) for the first call in a message
    # and the previous call's result ts for later calls in the same message
    # (results arrive in call order).
    result_ts = {}
    for entry in branch:
        if entry.get("type") != "message":
            continue
        msg = entry["message"]
        if msg.get("role") == "toolResult":
            cid = msg.get("toolCallId")
            if cid is not None and cid not in result_ts:
                result_ts[cid] = msg.get("timestamp")
    dur_by_call = {}
    for entry in branch:
        if entry.get("type") != "message":
            continue
        msg = entry["message"]
        if msg.get("role") != "assistant":
            continue
        baseline = iso_to_ms(entry.get("timestamp", ""))
        if baseline is None:
            baseline = msg.get("timestamp")
        for b in msg.get("content", []):
            if not (isinstance(b, dict) and b.get("type") == "toolCall"):
                continue
            t1 = result_ts.get(b.get("id"))
            if baseline is not None and t1 is not None and t1 >= baseline:
                dur_by_call[b.get("id")] = round((t1 - baseline) / 1000, 3)
                baseline = t1
    for step in steps:
        cid = step.pop("call_id", None)
        if cid is not None and cid in dur_by_call:
            step["orig_duration_s"] = dur_by_call[cid]

    stats = {
        "n_steps": len(steps),
        "n_exec": sum(1 for s in steps if s["kind"] == "exec"),
        "n_write": sum(1 for s in steps if s["kind"] == "write"),
        "n_edit": sum(1 for s in steps if s["kind"] == "edit"),
        "n_think": sum(1 for s in steps if s["kind"] == "think"),
        "n_readonly_dropped": dropped_readonly,
        "n_malformed_dropped": dropped_malformed,
        "think_seconds_total": round(
            sum(s["seconds"] for s in steps if s["kind"] == "think"), 3
        ),
    }
    return steps, stats


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("session", help="pi session JSONL file")
    ap.add_argument("--out", help="output file (default stdout)")
    ap.add_argument(
        "--include-readonly",
        action="store_true",
        help="emit read/grep/find/ls calls as tool steps instead of dropping",
    )
    args = ap.parse_args()

    header, branch = load_branch(args.session)
    steps, stats = convert(branch, include_readonly=args.include_readonly)

    out_lines = [json.dumps(s, ensure_ascii=False) for s in steps]
    text = "\n".join(out_lines) + ("\n" if out_lines else "")
    if args.out:
        with open(args.out, "w", encoding="utf-8") as f:
            f.write(text)
    else:
        sys.stdout.write(text)
    stats["session_id"] = header.get("id") if header else None
    json.dump(stats, sys.stderr, indent=2)
    sys.stderr.write("\n")


if __name__ == "__main__":
    main()
