#!/usr/bin/env python3
"""session_trace_to_replay: merge a pi session with the in-container fs/exec
trace into one replay trajectory (<iid>.steps.jsonl), the full-I/O counterpart
of pi_session_to_replay.py.

Inputs:
  session                 pi session JSONL (see pi_session_to_replay.py)
  --trace TRACE_DIR       tracer harvest: events.jsonl + shadow/<key>/<seq>
                          (osworld-gen/guest/osw_trace.py running in the
                          instance container during the pi run)

Output steps (superset of pi_session_to_replay.py):
  marker — {"kind":"marker","phase":"setup"|"agent"}   phase boundaries
  think/exec/write/edit/read — the session steps (read-only calls kept)
  read   — {"kind":"read","path":P,"count":N,"source":"trace"}
  write/edit — shadow-content steps, same schema as osw_trace_to_replay.py,
          plus "source":"trace"

Merge policy:
- Session tool steps carry host-epoch windows (_ts/_end) from the session
  timestamps; trace events carry the same clock (containers share the host
  clock), so attribution is direct and approximate to within ~1 s.
- Trace effects are bucketed to the session step whose window closes after
  them; they are emitted AFTER that step, so at replay the recorded content
  lands on top of whatever the replayed command produced (deterministic end
  state; for network-off replay of e.g. pip installs the recorded writes are
  the ONLY source of the installed bytes).
- A trace write/edit is DEDUPED when the same bucket already holds a session
  write/edit step for the same path (the pi write/edit tools are the
  authoritative record of their own effects).
- Traced exec events are not emitted as steps (the parent bash command
  replays its own subprocesses); they are counted in stats.
- Traced reads are emitted with "source":"trace": the replay driver skips
  them by default (the replayed command re-reads on its own) but they are
  part of the frozen I/O record and feed the fidelity gate.
- modify events (touch noise) are counted in stats only.

Memory: shadow contents are materialized LAZILY at output time (the 2026-09-17
fix — production-planning's 4.2 GB shadow store OOM-killed the eager path at
32 GiB free). Intermediate step records carry shadow refs ("_shadow*") only.

Known gaps (recorded, not fixed here): file deletions and renames are not
captured by the tracer (fanotify EVENT_MASK is ACCESS|MODIFY|CLOSE_WRITE) —
they replay through the causing bash command itself.

Usage: session_trace_to_replay.py SESSION --trace TRACE_DIR [--out STEPS]
"""
import argparse
import base64
import difflib
import hashlib
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

from pi_session_to_replay import convert, load_branch  # noqa: E402

INLINE_CAP = 256 * 1024  # inline text content up to this many bytes


def _load_jsonl(path):
    if not path.exists():
        return []
    with open(path) as f:
        return [json.loads(line) for line in f if line.strip()]


def _sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _effect_steps_lazy(events, stats):
    """Trace events -> ordered lightweight step records (shadow refs, no
    content reads). Mirrors osw_trace_to_replay._effect_steps' version-chain
    logic: first version of a path -> write, later versions -> edit."""
    steps = []
    versions = {}  # path -> [(seq, shadow_ref, sha256, size)]
    for ev in sorted(events, key=lambda e: e.get("ts", 0)):
        kind = ev.get("kind")
        if kind == "exec":
            stats["n_exec"] += 1
        elif kind == "read":
            steps.append({"kind": "read", "path": ev["path"],
                          "count": ev.get("count", 1), "_ts": ev.get("ts", 0)})
            stats["n_read"] += 1
        elif kind == "modify":
            stats["n_modify"] += 1
        elif kind == "write":
            ref = ev.get("shadow")
            if ref:
                versions.setdefault(ev["path"], []).append(
                    (int(ref.rsplit("/", 1)[1]), ref, ev.get("sha256"), ev))
            else:
                steps.append({"kind": "write", "path": ev["path"],
                              "size": ev.get("size"), "sha256": ev.get("sha256"),
                              "content_ref": None, "_ts": ev.get("ts", 0)})
                stats["n_write"] += 1
    # versions -> write (first) + edit (subsequent); identical-content
    # consecutive versions are touch-noise, skipped (sha compare only)
    for path, vers in versions.items():
        vers.sort(key=lambda v: v[0])  # seq only — full-tuple compare crashes on dicts
        prev_ref = None
        prev_sha = None
        for _seq, ref, sha, ev in vers:
            if sha is not None and sha == prev_sha:
                continue
            if prev_ref is None:
                st = {"kind": "write", "path": path, "_shadow": ref}
                stats["n_write"] += 1
            else:
                st = {"kind": "edit", "path": path,
                      "_shadow_old": prev_ref, "_shadow_new": ref}
                if sha is not None:
                    st["new_sha256"] = sha
                if prev_sha is not None:
                    st["old_sha256"] = prev_sha
                stats["n_edit"] += 1
            st["_ts"] = ev.get("ts", 0)
            steps.append(st)
            prev_ref = ref
            prev_sha = sha
    steps.sort(key=lambda s: s.get("_ts", 0))
    return steps


def _decode_text(data: bytes):
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        return None


def materialize(st, shadow_dir):
    """Turn shadow refs into content (read at most two <=16 MB files)."""
    if "_shadow" in st:
        data = (shadow_dir / st.pop("_shadow")).read_bytes()
        text = _decode_text(data) if len(data) <= INLINE_CAP else None
        if text is not None:
            st["content"] = text
        else:
            st["content_b64"] = base64.b64encode(data).decode()
        return st
    old_ref = st.pop("_shadow_old", None)
    new_ref = st.pop("_shadow_new", None)
    if old_ref is None:
        return st
    old = (shadow_dir / old_ref).read_bytes()
    new = (shadow_dir / new_ref).read_bytes()
    old_t = _decode_text(old)
    new_t = _decode_text(new)
    if old_t is not None and new_t is not None and len(new) <= INLINE_CAP:
        st["unified_diff"] = "".join(difflib.unified_diff(
            old_t.splitlines(keepends=True), new_t.splitlines(keepends=True),
            fromfile=st["path"], tofile=st["path"]))
    else:
        st["kind"] = "write"
        st.pop("old_sha256", None)
        st["content_b64"] = base64.b64encode(new).decode()
    return st


def merge(session_path, trace_dir, include_readonly=True,
          materialize_content=False):
    _, branch = load_branch(str(session_path))
    session_steps, stats = convert(
        branch, include_readonly=include_readonly, with_ts=True
    )

    trace_dir = Path(trace_dir)
    events = _load_jsonl(trace_dir / "events.jsonl")
    trace_stats = {
        "n_exec": 0, "n_read": 0, "n_modify": 0, "n_write": 0, "n_edit": 0,
    }
    plain = [e for e in events if e.get("kind") != "mark"]
    effects = _effect_steps_lazy(plain, trace_stats)

    # Cut the trace at the agent's session end (+2 s for in-flight writes):
    # anything later is verifier-phase or teardown noise, not agent work.
    session_end = max(
        (s["_end"] for s in session_steps if "_end" in s), default=None
    )
    if session_end is not None:
        cut = session_end + 2.0
        n_dropped_tail = sum(1 for s in effects if s.get("_ts", 0) > cut)
        effects = [s for s in effects if s.get("_ts", 0) <= cut]
    else:
        n_dropped_tail = 0

    out = []
    n_dedup = 0
    n_trace_read = 0
    n_trace_write = 0

    def drain(hi, dedup_paths):
        """Pop effect steps with _ts <= hi, deduped against dedup_paths."""
        nonlocal n_dedup, n_trace_read, n_trace_write
        bucket = []
        while effects and effects[0].get("_ts", 0) <= hi:
            bucket.append(effects.pop(0))
        reads = []
        writes = []
        for st in bucket:
            st.pop("_ts", None)
            st["source"] = "trace"
            if st["kind"] == "read":
                reads.append(st)
            elif st["kind"] in ("write", "edit"):
                if st["path"] in dedup_paths:
                    n_dedup += 1
                    continue
                writes.append(st)
        # writes before reads: recorded content lands before read pressure
        for st in writes:
            out.append(st)
            n_trace_write += 1
        for st in reads:
            out.append(st)
            n_trace_read += 1

    # preamble effects (container bring-up, before the first tool call)
    first_ts = next(
        (s["_ts"] for s in session_steps if "_ts" in s), None
    )
    preamble_hi = first_ts if first_ts is not None else float("inf")
    drain(preamble_hi, set())
    if out:
        out.insert(0, {"kind": "marker", "phase": "setup"})

    out.append({"kind": "marker", "phase": "agent"})
    for step in session_steps:
        end = step.pop("_end", None)
        step.pop("_ts", None)
        # only the step's OWN write/edit dedups its bucket: the pi tools are
        # the authoritative record of their own effects, but a traced write
        # to a path the session touched steps earlier is a NEW modification
        dedup_paths = (
            {step["path"]} if step["kind"] in ("write", "edit") else set()
        )
        out.append(step)
        if end is not None:
            drain(end, dedup_paths)
    drain(float("inf"), set())

    stats.update(
        {
            "n_marker": sum(1 for s in out if s["kind"] == "marker"),
            "n_trace_read": n_trace_read,
            "n_trace_write_edit": n_trace_write,
            "n_trace_dedup": n_dedup,
            "n_trace_exec_skipped": trace_stats["n_exec"],
            "n_trace_modify": trace_stats["n_modify"],
            "n_trace_tail_dropped": n_dropped_tail,
        }
    )
    stats["n_steps"] = len(out)
    if materialize_content:
        shadow_dir = trace_dir / "shadow"
        for st in out:
            materialize(st, shadow_dir)
    for st in out:
        for k in [k for k in st if k.startswith("_")]:
            del st[k]
    return out, stats


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("session", help="pi session JSONL file")
    ap.add_argument("--trace", required=True, help="tracer harvest dir")
    ap.add_argument("--out", help="output file (default stdout)")
    ap.add_argument(
        "--drop-readonly",
        action="store_true",
        help="drop read/grep/find/ls session calls (pre-2026-09 behavior)",
    )
    args = ap.parse_args()

    steps, stats = merge(args.session, args.trace,
                         include_readonly=not args.drop_readonly)
    shadow_dir = Path(args.trace) / "shadow"

    def emit(write):
        for step in steps:
            materialize(step, shadow_dir)
            for k in [k for k in step if k.startswith("_")]:
                del step[k]
            write(json.dumps(step, ensure_ascii=False) + "\n")

    if args.out:
        with open(args.out, "w", encoding="utf-8") as f:
            emit(f.write)
    else:
        emit(sys.stdout.write)
    json.dump(stats, sys.stderr, indent=2)
    sys.stderr.write("\n")


if __name__ == "__main__":
    main()
