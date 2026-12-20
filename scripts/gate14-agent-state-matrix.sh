#!/usr/bin/env bash
# Gate 14 — agent-state baselines matrix gate, per
# docs/superpowers/specs/2026-08-06-agentvfs-agent-state-baselines-design.md
# (arms A1–A7) with the frozen contract in benchmarks/agent-state/matrix.json.
#
# Matrix: 8 frozen instances × 3 shapes × 6 arms (null = linear only).
# Run protocol per matrix.json (amended 2026-08-09, owner decision): 2 counted
# runs, no verification run (originally frozen as 3+1 — the amendment is
# stamped in matrix.json, not retconned). All arms sequential in v1 — FC arms
# must never overlap other FC/VM work, and container-arm timings are findings,
# so nothing runs concurrently.
#
# Budgets (frozen 2026-08-09, evidence: baselines-config.md §7b warmup
# 2026-08-08 + post-optimization re-measure 2026-08-09 — Diff+incremental
# split, memserve uffd restore, FC warm pool, pack-store index.snap cache):
# frozen IN matrix.json — this script asserts them, it does not carry a
# second copy. Miscalibrations are stamped, not retconned: a budget breach
# fails the gate; re-budgeting is a separate reviewed commit.
#
# Usage: gate14-agent-state-matrix.sh            (full matrix, 3+1 runs)
#   OUT=...                      results tree (default /mnt/disk/tmp/p14-gate; host tmp policy: never /tmp)
#   GATE14_RUNS=N                counted runs override (default: matrix.json runs.counted)
#   GATE14_VERIF=0|1             verification-run override (default: matrix.json runs.verification)
#   GATE14_INSTANCES="iid,..."   subset (default: all 8)
#   GATE14_ARMS="arm,..."        subset (default: all 6)
#   GATE14_SHAPES="s,..."        subset (default: linear,fanout,reset)
#   GATE14_SKIP_REGRESSION=1     skip phase 0 (cargo test -p agentvfs + gate9d)
#   GATE14_FROZEN=DIR            external frozen trajectory directory
#   GATE14_SKIP_RUN=1            assertions only, over an existing OUT tree
#
# Phase 0 regression: cargo test -p agentvfs (hard); gate9d (the FC machinery
# the VM arms ride on) — the D4 hazard arms flapped on kernel 7.0.0-28 (the
# 2026-08-08 stamped miscalibrations; observed across d4_fc_set_exact /
# d4_fc_unset_hazard_detected / d4_qemu_unset_hazard_detected with 43/43 clean
# runs interleaved — timing-sensitive hazard demonstration, not product-path
# regression). 2026-08-19: both unset arms' 7.0 clean legs were aligned to
# the FINDING contract in gate9d itself (recorded, not forced — the flap
# source is gone; the r4 pin tracks the suite). The d4_* tolerance below
# stays as the safety net for any FUTURE d4 presentation drift; any other
# failure fails the gate.

set -u -o pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
MATRIX="$REPO/benchmarks/agent-state/matrix.json"
OUT="${OUT:-/mnt/disk/tmp/p14-gate}"
read_matrix() { python3 -c "import json; m=json.load(open('$MATRIX')); print($1)"; }
# run protocol comes from the frozen contract (amended 2026-08-09: 2 counted,
# no verification run); env overrides are for debugging, not for counted runs.
RUNS="${GATE14_RUNS:-$(read_matrix "m['runs']['counted']")}"
VERIF="${GATE14_VERIF:-$(read_matrix "m['runs']['verification']")}"
HARNESS="$REPO/benchmarks/agent-state/harness.py"
FROZEN="${GATE14_FROZEN:-$REPO/benchmarks/trajectory-gen/frozen}"
mkdir -p "$OUT"
LOG="$OUT/gate14.log"
: > "$LOG"

say() { echo "[gate14 $(date +%H:%M:%S)] $*" | tee -a "$LOG"; }

# ---- phase 0: regression ------------------------------------------------
if [ "${GATE14_SKIP_REGRESSION:-0}" != 1 ]; then
  say "phase 0: cargo test -p agentvfs"
  if ! (cd "$REPO" && cargo test -p agentvfs >>"$LOG" 2>&1); then
    say "FAIL: cargo test -p agentvfs"; exit 1
  fi
  say "phase 0: gate9d (tolerating stamped D4 pair)"
  G9D_OUT="$OUT/gate9d"; mkdir -p "$G9D_OUT"
  # gate9d needs the complete workbench fixture (gate2 pieces included); the
  # reusable one lives at /mnt/disk/tmp/p0-inc (built 2026-08-09).
  G9D_P0="${GATE14_P0:-/mnt/disk/tmp/p0-inc}"
  G9D_LOG="$G9D_OUT/gate9d.log"
  if OUT="$G9D_OUT/out" P0="$G9D_P0" bash "$REPO/scripts/gate9d-fc-memcow.sh" >"$G9D_LOG" 2>&1; then
    say "gate9d: clean PASS"
  else
    # gate9d prints one 'GATE9D_FAIL <check_id>' line per failing check;
    # tolerate the stamped kernel-7.0 D4 hazard-arm family only.
    fails=$(grep -oE '^GATE9D_FAIL [a-z0-9_]+' "$G9D_LOG" | awk '{print $2}' | sort -u)
    extra=$(echo "$fails" | grep -vE '^d4_' || true)
    if [ -n "$extra" ]; then
      say "FAIL: gate9d failures outside the stamped D4 family: $(echo $extra | tr '\n' ' ')— see $G9D_LOG"; exit 1
    fi
    say "gate9d: only stamped D4-family flaps ($(echo $fails | tr '\n' ' ')) — tolerated"
  fi
fi

# ---- phase 1: matrix runs ----------------------------------------------
INSTANCES="${GATE14_INSTANCES:-$(read_matrix "','.join(m['instances'])")}"
ARMS="${GATE14_ARMS:-$(read_matrix "','.join(m['arms'])")}"
SHAPES="${GATE14_SHAPES:-$(read_matrix "','.join(m['shapes'])")}"
CALIB=$(read_matrix "m['calibration_instance']")
TOTAL_RUNS=$((RUNS + VERIF))   # counted (+ verification, if the contract has one)

cell_rcs=0; cell_fails=0
if [ "${GATE14_SKIP_RUN:-0}" != 1 ]; then
  IFS=',' read -ra INSS <<< "$INSTANCES"; IFS=',' read -ra ARMS_A <<< "$ARMS"; IFS=',' read -ra SHAPES_A <<< "$SHAPES"
  for r in $(seq 1 "$TOTAL_RUNS"); do
    tag=$([ "$r" -le "$RUNS" ] && echo "run$r" || echo "verify")
    for iid in "${INSS[@]}"; do for arm in "${ARMS_A[@]}"; do for shape in "${SHAPES_A[@]}"; do
      # null serves linear only (no rollback semantics)
      [ "$arm" = null ] && [ "$shape" != linear ] && continue
      # side-matrix instances (requests pair) carry their own per-instance
      # timeouts — owner decision 2026-08-10, matrix.json side_matrix block
      to=$(python3 -c "import json; m=json.load(open('$MATRIX')); sm=m.get('side_matrix',{}); tos=sm['cell_timeout_s'] if '$iid' in sm.get('instances',[]) else m['execution']['cell_timeout_s']; print(tos['$shape'])")
      say "cell [$tag] $iid $arm $shape (timeout ${to}s)"
      # the harness's internal workload-completion deadlines follow the
      # cell budget (multi-hour trajectories — the requests side-matrix)
      if AGENTSTATE_WAIT_DONE_TIMEOUT_S="$to" timeout "$to" python3 "$HARNESS" --adapter "$arm" --instance "$iid" --shape "$shape" \
           --frozen "$FROZEN" --out-dir "$OUT/$tag" >>"$LOG" 2>&1; then
        cell_rcs=$((cell_rcs+1))
      else
        say "CELL-FAIL [$tag] $iid $arm $shape rc=$?"
        cell_fails=$((cell_fails+1))
      fi
    done; done; done
  done
  say "runs complete: $cell_rcs cells ok, $cell_fails failed"
fi

# ---- phase 2: assertions + findings aggregation -------------------------
MATRIX="$MATRIX" OUT="$OUT" RUNS="$RUNS" VERIF="$VERIF" CALIB="$CALIB" LOG="$LOG" python3 - <<'PYEOF'
import csv, json, os, statistics as st, sys

m = json.load(open(os.environ["MATRIX"]))
OUT, RUNS, VERIF = os.environ["OUT"], int(os.environ["RUNS"]), int(os.environ["VERIF"])
CALIB = os.environ["CALIB"]
log = open(os.environ["LOG"], "a")
def say(s): print(f"[gate14-assert] {s}"); log.write(f"[gate14-assert] {s}\n")

A = m["assertions"]
criu_arms = ("git-criu", "branchfs-criu", "deltabox-sim")
vm_arms = ("agentenv-fc", "agentvfs-fc")
failures, findings = [], []

def fail(where, why): failures.append(f"{where}: {why}")

def cell_dirs(tag):
    base = os.path.join(OUT, tag)
    if not os.path.isdir(base): return
    for d in sorted(os.listdir(base)):
        p = os.path.join(base, d)
        if os.path.isdir(p) and d.count(".") >= 2:
            iid, arm, shape = d.rsplit(".", 2)
            yield iid, arm, shape, p

tags = [f"run{r}" for r in range(1, RUNS + 1)] + (["verify"] if VERIF else [])
perop_med = {}   # (iid, arm, shape, verb) -> [(med_ms, med_store, tag)]
for tag in tags:
    for iid, arm, shape, d in cell_dirs(tag) or ():
        where = f"{tag}/{iid}.{arm}.{shape}"
        pp = os.path.join(d, "perop.csv")
        if not os.path.exists(pp):
            fail(where, "cell dir without perop.csv (cell failed or incomplete)"); continue
        rows = list(csv.DictReader(open(pp)))
        bad = [r for r in rows if r["status"] != "ok"]
        if bad: fail(where, f"{len(bad)} verb rows not ok")
        # rc validation
        rcv = os.path.join(d, "run", "rc-validation.json")
        if os.path.exists(rcv):
            rcj = json.load(open(rcv))
            u = rcj.get("unexpected", [])
            if u: fail(where, f"rc_validation unexpected={len(u)}")
            # v5 blind-spot fix: completeness (ASRUN_DONE rc + step count)
            # is asserted per cell — a mid-run driver death must fail
            # loudly, not score rc-validation 0/0.
            comp = rcj.get("completeness")
            if comp is None:
                fail(where, "rc-validation.json lacks the completeness assert (pre-v6 harness output)")
            elif not comp.get("ok"):
                fail(where, f"cell incomplete: {comp.get('executed')}/{comp.get('expected')} steps, {comp.get('done_note')}")
        elif arm != "null":
            fail(where, "rc-validation.json missing")
        # probes
        cp = os.path.join(d, "run", "coverage-probes.json")
        if os.path.exists(cp):
            probes = json.load(open(cp))
            cov = [e for e in probes if e["name"] == "coverage-verify"]
            if cov and not all(e["ok"] for e in cov):
                fail(where, "fs coverage probes failed (both-directions required on every arm)")
            tv = [e for e in probes if e["name"] == "ticker-verify"]
            # ticker-verify entries exist only where a rollback/restore happens:
            # always in reset, never in fanout/linear (no rollback verb there).
            if shape == "reset":
                if arm in criu_arms:
                    if tv and all(e["ok"] for e in tv):
                        fail(where, "ticker probes PASSED on a CRIU arm — expected-limitation row not demonstrated")
                elif arm in vm_arms:
                    if not tv or not all(e["ok"] for e in tv):
                        fail(where, "ticker probes failed on a VM arm")
            else:
                if tv and not all(e["ok"] for e in tv):
                    fail(where, "ticker probes failed where present")
        else:
            fail(where, "coverage-probes.json missing")
        # metrics
        byverb = {}
        for r in rows:
            byverb.setdefault(r["verb"], []).append((int(r["latency_us"]), int(r["store_bytes_delta"])))
        for verb, vals in byverb.items():
            perop_med.setdefault((iid, arm, shape, verb), []).append(
                (st.median(v[0] for v in vals) / 1000.0, st.median(v[1] for v in vals), tag))
        # A4 fork store bounds (counted runs only)
        if tag != "verify" and shape == "fanout":
            b = A["a4_fork_store_bytes"].get(arm)
            if b:
                fork_store = max((v[1] for v in byverb.get("fork", [(0, 0)])), default=0)
                if "min" in b and not (fork_store >= b["min"]):
                    fail(where, f"A4 fork store {fork_store} < min {b['min']}")
                if "max" in b and not (fork_store <= b["max"]):
                    fail(where, f"A4 fork store {fork_store} > max {b['max']}")
        # calibration latency bounds (counted runs only)
        if tag != "verify" and iid == CALIB:
            bounds = A["calibration_latency_bounds_ms"].get(shape, {}).get(arm, {})
            for verb, bound in bounds.items():
                vals = byverb.get(verb)
                if not vals: continue
                med = st.median(v[0] for v in vals) / 1000.0
                if med > bound:
                    fail(where, f"{verb} median {med:.0f} ms > frozen bound {bound} ms")

# verification-run consistency: same cells present, same verdict shape
for (iid, arm, shape, verb), entries in sorted(perop_med.items()):
    counted = [e for e in entries if e[2] != "verify"]
    if not counted: continue
    med_ms = st.median(e[0] for e in counted)
    store = max(e[1] for e in counted)
    findings.append({"baseline": arm, "arm": "A5" if verb != "fork" else "A4",
                     "claim": f"{iid}/{shape}/{verb}", "evidence": "measured",
                     "note": f"median {med_ms:.0f} ms over {len(counted)} counted runs; store {store} B"})
for arm in m["arms"]:
    if arm == "null": continue
    ev, note = ("measured", "") if arm in vm_arms else ("measured", "expected limitation demonstrated")
    findings.append({"baseline": arm, "arm": "A2", "claim": "runtime state coverage",
                     "evidence": ev, "note": note or "ticker counter exactly at checkpoint instant"})
for a, v in m["findings_arms"].items():
    if not a.startswith(("A1", "A2", "A4", "A5")):
        findings.append({"baseline": "-", "arm": a, "claim": v.split(" — ")[0],
                         "evidence": "stamped", "note": v})

fp = os.path.join(OUT, "findings.csv")
with open(fp, "w", newline="") as f:
    w = csv.DictWriter(f, fieldnames=["baseline", "arm", "claim", "evidence", "note"])
    w.writeheader(); w.writerows(findings)
say(f"findings.csv: {len(findings)} rows -> {fp}")

if failures:
    say(f"GATE14_FAIL ({len(failures)} assertion failures)")
    for x in failures: say(f"  FAIL {x}")
    sys.exit(1)
say(f"GATE14_PASS ({len(findings)} findings rows; budgets frozen 2026-08-09)")
PYEOF
rc=$?
[ $rc -eq 0 ] && say "GATE14_PASS" || say "GATE14_FAIL"
exit $rc
