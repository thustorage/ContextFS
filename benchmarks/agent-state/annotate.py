#!/usr/bin/env python3
"""Annotate a frozen trajectory with state verbs per replay shape.

Shapes (parent spec, Design 1):
  linear — checkpoints at even intervals (debug-test loop with per-turn C/R)
  fanout — at two decision points: checkpoint + fork N; each child replays a
           suffix slice; winner's state is merged (or discarded) by the
           baseline (MCTS-style branch-and-backtrack)
  reset  — checkpoints at quarter marks; after each following quarter,
           rollback to that quarter's checkpoint and replay it again
           (RL-rollout-style repeated restore of a warm starting state)

Verb steps (injected into the annotated JSONL):
  {"kind":"verb","verb":"checkpoint","label":"c1"}
  {"kind":"verb","verb":"fork","n":4,"label":"f1","child_steps":"<file>"}
  {"kind":"verb","verb":"rollback","label":"c1","resume_step":17}
  {"kind":"probe","name":"atomicity-write","file":"...","bytes":N}
  {"kind":"probe","name":"atomicity-verify","file":"...","expect_file":"..."}

Usage: annotate.py <frozen.steps.jsonl> --shape linear|fanout|reset --out-dir D
Writes D/annotated.jsonl (+ D/fork-<label>-suffix.jsonl for fanout forks).
"""
import argparse
import json
from pathlib import Path

PROBE_FILE = "/testbed/agentstate-probe.bin"
PROBE_BYTES = 4096


def load_steps(path):
    return [json.loads(l) for l in Path(path).read_text().splitlines() if l.strip()]


def verb_checkpoint(label):
    return {"kind": "verb", "verb": "checkpoint", "label": label}


def verb_rollback(label, resume_step):
    return {
        "kind": "verb",
        "verb": "rollback",
        "label": label,
        "resume_step": resume_step,
    }


def probe_write(tag):
    """A1 write arm: deterministic bytes derived from the checkpoint tag —
    a memory/fs skew after restore shows up as a tag mismatch."""
    return {"kind": "probe", "name": "atomicity-write",
            "file": PROBE_FILE, "bytes": PROBE_BYTES, "tag": tag}


def probe_verify(tag):
    return {"kind": "probe", "name": "atomicity-verify",
            "file": PROBE_FILE, "tag": tag}


def with_atomicity(steps, at_idx, label):
    """checkpoint wrapped in the A1 probe: write immediately before, verify
    after the next verb."""
    return [probe_write(label), verb_checkpoint(label), probe_verify(label)]


def annotate_linear(steps, n_checkpoints=5):
    """Checkpoint at even step intervals (skip the first and last 10%)."""
    n = len(steps)
    lo, hi = max(1, n // 10), max(2, n - n // 10)
    points = set(round(lo + i * (hi - lo) / n_checkpoints) for i in range(1, n_checkpoints + 1))
    out = []
    for i, s in enumerate(steps):
        if i in points:
            out.extend(with_atomicity(steps, i, f"c{len(points & {j for j in points if j <= i})}"))
        out.append(s)
    return out


def annotate_fanout(steps, out_dir, n_children=4, child_len=12):
    """Two decision points (33%, 66%): checkpoint, fork N over a suffix slice."""
    out = []
    suffixes = {}
    points = [len(steps) // 3, (2 * len(steps)) // 3]
    k = 0
    for i, s in enumerate(steps):
        if i in points:
            k += 1
            label = f"f{k}"
            suffix = steps[i : i + child_len]
            fname = f"fork-{label}-suffix.jsonl"
            suffixes[fname] = suffix
            out.extend(with_atomicity(steps, i, f"c{k}"))
            out.append(
                {"kind": "verb", "verb": "fork", "n": n_children,
                 "label": label, "child_steps": fname}
            )
        out.append(s)
    return out, suffixes


def annotate_reset(steps, n_checkpoints=3):
    """Checkpoints at quarter marks; after each following quarter, rollback
    and replay the quarter once."""
    n = len(steps)
    q = n // (n_checkpoints + 1)
    out = []
    for i, s in enumerate(steps):
        if i > 0 and i % q == 0 and i // q <= n_checkpoints:
            label = f"c{i // q}"
            out.extend(with_atomicity(steps, i, label))
        out.append(s)
        if i > 0 and i % q == q - 1 and (i + 1) // q - 1 >= 1:
            k = (i + 1) // q - 1
            # rollback to checkpoint c_k and replay quarter k+1 once
            # rollback verb lands at len(out); replay resumes at len(out)+1
            out.append(verb_rollback(f"c{k}", resume_step=len(out) + 1))
            out.extend(steps[(k) * q : (k + 1) * q])
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("steps")
    ap.add_argument("--shape", choices=["linear", "fanout", "reset"], required=True)
    ap.add_argument("--out-dir", required=True)
    args = ap.parse_args()

    steps = load_steps(args.steps)
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    suffixes = {}
    if args.shape == "linear":
        annotated = annotate_linear(steps)
    elif args.shape == "reset":
        annotated = annotate_reset(steps)
    else:
        annotated, suffixes = annotate_fanout(steps, out_dir)

    (out_dir / "annotated.jsonl").write_text(
        "\n".join(json.dumps(s, ensure_ascii=False) for s in annotated) + "\n"
    )
    for fname, suffix in suffixes.items():
        (out_dir / fname).write_text(
            "\n".join(json.dumps(s, ensure_ascii=False) for s in suffix) + "\n"
        )
    n_verbs = sum(1 for s in annotated if s["kind"] == "verb")
    print(f"{args.shape}: {len(steps)} steps -> {len(annotated)} "
          f"({n_verbs} verbs, {len(suffixes)} fork suffixes)")


if __name__ == "__main__":
    main()
