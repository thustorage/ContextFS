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
  {"kind":"probe","name":"coverage-write","tag":"c1-pre"}
  {"kind":"probe","name":"coverage-verify","tag":"c1-pre","expect":"present|absent"}
  {"kind":"probe","name":"ticker-start","tag":"c1-pre"}
  {"kind":"probe","name":"ticker-verify","tag":"c1-pre","expect":"alive|dead",
   "expect_inplace":"survived|orphaned"}

Coverage probes measure the acceptance criterion in both directions:
pre-checkpoint files/processes must SURVIVE a rollback to their
checkpoint; post-checkpoint ones must be GONE. "<label>-pre" material is
written before the checkpoint, "<label>-post" right after it; the
post-rollback verifies (reset shape) assert present/alive for pre and
absent/dead for post. The ticker expectations name the VM-RESTORE
envelope; expect_inplace is the mode-conditional variant the guest driver
resolves when the rollback was IN-PLACE (lin:inplaceN on the GO — the
block arm's default since Phase 37): fs rewound, processes ride through
(see annotate.rollback_verifies).

Usage: annotate.py <frozen.steps.jsonl> --shape linear|fanout|reset --out-dir D
Writes D/annotated.jsonl (+ D/fork-<label>-suffix.jsonl for fanout forks).
"""
import argparse
import json
from pathlib import Path

PROBE_FILE = "/testbed/agentstate-probe.bin"
PROBE_BYTES = 4096


def load_steps(path):
    steps = [json.loads(l) for l in Path(path).read_text().splitlines()
             if l.strip()]
    # orig = the step's index in the frozen trajectory. Replayed quarters
    # and fork suffixes carry it through, so the harness's rc comparator
    # can pair a re-executed step with the SAME original step's first pass
    # instead of naive annotated-index pairing.
    return [dict(s, orig=i) for i, s in enumerate(steps)]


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


def coverage_write(tag):
    return {"kind": "probe", "name": "coverage-write", "tag": tag}


def coverage_verify(tag, expect):
    return {"kind": "probe", "name": "coverage-verify",
            "tag": tag, "expect": expect}


def ticker_start(tag):
    return {"kind": "probe", "name": "ticker-start", "tag": tag}


def ticker_verify(tag, expect, expect_inplace=None):
    s = {"kind": "probe", "name": "ticker-verify",
         "tag": tag, "expect": expect}
    if expect_inplace:
        s["expect_inplace"] = expect_inplace
    return s


def with_atomicity(steps, at_idx, label):
    """checkpoint wrapped in the A1 + coverage probes: writes immediately
    before (survival material), verifies + post-checkpoint material after
    (absence material, asserted by the post-rollback verifies)."""
    return [probe_write(label),
            coverage_write(f"{label}-pre"),
            ticker_start(f"{label}-pre"),
            verb_checkpoint(label),
            probe_verify(label),
            coverage_verify(f"{label}-pre", "present"),
            coverage_write(f"{label}-post"),
            ticker_start(f"{label}-post")]


def rollback_verifies(label):
    """Post-rollback assertions, both directions: pre-checkpoint state
    survives (files present+intact, ticker alive+consistent);
    post-checkpoint state is gone (files absent, ticker dead). The ticker
    expectations are mode-conditional (Phase 37): alive/dead name the
    VM-RESTORE envelope (RAM rewinds with the fs); under an IN-PLACE
    rollback the guest driver resolves expect_inplace — survived: the
    pre-checkpoint ticker LIVES, its log rewound to the checkpoint prefix
    (first line "0" or empty) and growing again, its counter's skip past
    the prefix recorded in vals as the continuity signature; orphaned: the
    post-checkpoint ticker LIVES (continuity is the in-place promise) but
    its log was deleted (absent, or reborn on the next tick with a first
    line past 0). The coverage expectations are mode-independent: the fs
    IS rewound on both arms."""
    return [coverage_verify(f"{label}-pre", "present"),
            coverage_verify(f"{label}-post", "absent"),
            ticker_verify(f"{label}-pre", "alive", expect_inplace="survived"),
            ticker_verify(f"{label}-post", "dead", expect_inplace="orphaned")]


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
            # Phase 25 (the p25 reset-smoke find): with short trajectories
            # (q = n//(n_checkpoints+1) = 1) k can exceed the emitted
            # checkpoint labels — a rollback to a never-checkpointed c_k
            # KeyErrors the adapter at the cell's end. Guard: only emit
            # rollbacks to checkpoints this annotation actually placed.
            if k > n_checkpoints:
                continue
            # rollback to checkpoint c_k and replay quarter k+1 once;
            # resume_step lands on the post-rollback verifies (they run in
            # the restored lineage), then the quarter replays
            out.append(verb_rollback(f"c{k}", resume_step=len(out) + 1))
            out.extend(rollback_verifies(f"c{k}"))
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
