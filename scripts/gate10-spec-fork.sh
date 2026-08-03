#!/usr/bin/env bash
# Gate 10: speculative-chess on real Firecracker microVM fork — the
# deterministic fork-mechanism comparison (spec:
# docs/superpowers/specs/2026-08-02-agentvfs-phase10-speculative-fork-design.md,
# Gate 10 sketch; implementation notes in benchmarks/speculative-chess/
# src/runner_det.py's module docstring).
#
# One scripted deterministic game played across THREE modes that differ ONLY
# in candidate isolation (same shared engine host and guest, so every mode
# must commit the byte-identical trajectory — the cross-mode correctness
# oracle):
#
#   regular-det  no-speculation baseline: sequential deterministic actor on
#                the AgentVFS daemon + per-ply checkpoints. Chosen over
#                regular-native-det deliberately: it holds the daemon +
#                checkpoint machinery constant with spec-det, so the
#                speculation delta is isolated from fs-machinery noise.
#                (spec-vmfork's commit channel is nydusd + apisock
#                checkpoints — inherently different machinery; recorded, not
#                hidden.)
#   spec-det     today's mechanism: candidates are host subprocesses, each in
#                a per-candidate cgroup routed onto an AgentVFS fs-branch
#                (session register), cold-cache deterministic reply engine.
#   spec-vmfork  the phase-10 mechanism: per ply the candidates are forked
#                child microVMs (actor move chosen in VM0 with a ponder,
#                snapshot(), fork() the k_launch predicted branches, each
#                child reply_for + apply_move, winner extracted over vsock +
#                M3 file-apply into VM0 + apisock checkpoint, losers
#                discard()ed).
#
# Arms:
#   RUNS     3 consecutive counted runs x the 3 modes. Per mode: exit 0,
#            lossless.json ok (committed moves replay byte-equal), zero
#            process/cgroup/mount leaks scoped to the run dir. Per run:
#            committed.json byte-identical across the 3 modes; spec hit/miss
#            sanity (0 < prelaunched_hits < prediction_windows for BOTH spec
#            modes — else the comparison proves nothing); per-candidate
#            spin-up + per-ply snapshot + divergence budgets (below).
#   KILL     mid-run kill -9 arms for spec-vmfork and spec-det: the leak
#            oracle must FIND the orphans (reported), the sweep must leave
#            zero firecracker/nydusd/memsnap/cgroup leftovers.
#   VERIFY   independent verification: a fresh process re-derives every
#            claim from the results artifacts alone (replay, cross-mode
#            trajectory equality, hit-rate recomputation from perstep.csv,
#            budget re-check from candidates.csv) for all 3 runs.
#   REGRESS  scripts/spike/spike-vmchild-merge.sh + the benchmark pytest
#            suite (GATE10_REGRESS=0 skips; warmup/tuning only).
#
# Methodology (house convention): budgets frozen in this header BEFORE the
# counted runs from the harness's own warmup evidence; misses and
# miscalibrations stamped with component evidence, not retconned.
#
# Workload calibration (recorded; config.det.yml carries the values):
#   cache_cost_s=0.5  artificial per-position search cost. e2e used 0.2; 0.5
#     keeps the per-hit compute delta (0 s inherited vs 0.5 s repaid) clearly
#     measurable while 3 counted runs + arms fit the time envelope.
#   spec_shift=254    shallow-predictor quantization. Frozen from the offline
#     trajectory simulation (2026-08-03, .venv python, src/det_engine):
#     16-ply game -> 10 prediction windows, 6 prelaunched hits (60%, hit_idx
#     spread 0..2). shift=0 would be a perfect predictor (100% — proves
#     nothing); 255 gives 25%.
#   guest_mem_mib=256 spec-vmfork guest RAM. 512 MiB default => snapshot
#     ~1.37 s/ply dominates; shrink attempted at 128 MiB was REJECTED on
#     evidence ("Initramfs unpacking failed: write error" — the 69 MiB
#     initramfs does not unpack beside the kernel; /usr tail dropped,
#     python3 gone; guest-parent.log 2026-08-03). 256 MiB boots with agent
#     headroom; warmup snapshot ~853 ms.
#   Mechanism notes (measured, not hidden): a cgroup candidate launches
#   WHILE the actor thinks; a microVM child forks from a snapshot, which
#   requires the guest quiescent, so the vmfork window serializes after the
#   actor's choose (needs_actor_before_launch). The vmfork latency_saved_s
#   convention: a cache-HIT child reports the entry's AVOIDED build cost
#   (cost_s), a miss child its paid build_s; raw values are in
#   candidates.csv.
#
# Environment provisioning (this host): the benchmark user has no systemd
#   cgroup delegation, so the gate provisions one via the docker daemon
#   (root) exactly once per boot: mkdir + chown of
#   /sys/fs/cgroup/chess-det to the caller, then enrolls THIS gate shell in
#   it (leaf-cgroup moves need a common-ancestor cgroup.procs the caller
#   owns; the runner processes then create/enroll candidate leaves
#   themselves). This is the same class of host fabric ownership as gate
#   9e's docker network. The delegated root is reused if already present and
#   writable.
#
# Frozen budgets (recorded BEFORE the counted runs from warmup evidence
# 2026-08-03 — one full 3-mode warmup pass under /tmp/det-{reg,spec,vmfork},
# regular-det wall 9.0 s, spec-det 9.6 s, spec-vmfork 40.5 s, all lossless,
# trajectory byte-identical across modes):
#   CG_SPINUP_BUDGET_MS=150     warmup mean 17.1 max 34.5 (branch create +
#                               cgroup + session register + spawn; ~4x headroom)
#   FORK_SPINUP_BUDGET_MS=900   warmup mean 444.6 max 511.0 (per child:
#                               daemons ~304 ms + FC-start->vsock-ping ~130 ms)
#   FORK_MS_BUDGET_MS=400       warmup max 158 (FC-start->ping alone)
#   SNAPSHOT_BUDGET_MS=1500     warmup mean 852.9 max 891.2 at 256 MiB
#                               (quiesce+pause+create+split+resume+verify)
#   DIVERGENCE_BYTES_BUDGET=65536   warmup max 1519 B per child store
#   MEM_SERVED_BYTES_BUDGET=33554432  warmup max 10,412,032 B (~9.9 MB) per
#                               child (memsnap serve SERVED line; 32 MiB cap)
#
# Idempotent: everything lives under $OUT (/tmp/p10-gate), recreated per run;
# stale processes carrying $OUT are swept at entry and on exit (the pattern
# matches only daemon/VMM cmdlines carrying $OUT — never this launcher and
# never other tenants of this box; the leak oracle is likewise $OUT-scoped).
# The guest rootfs under $P10 is rebuilt once per gate run with the gate's
# SPECCHESS_CACHE_COST. /tmp/p0 fixtures are read-only. Prints GATE10_PASS /
# GATE10_FAIL per check plus a comparison table; exit 0 only when every check
# passes.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
BENCH=$ROOT/benchmarks/speculative-chess
OUT=${OUT:-/tmp/p10-gate}
P0=${P0:-/tmp/p0}
P10=${P10:-/tmp/p10}
REGRESS=${GATE10_REGRESS:-1}
PY=$BENCH/.venv/bin/python
CONFIG=$BENCH/config.det.yml

# --- frozen budgets (header block — do not retcon; stamp misses) ---------------
CG_SPINUP_BUDGET_MS=150
FORK_SPINUP_BUDGET_MS=900
FORK_MS_BUDGET_MS=400
SNAPSHOT_BUDGET_MS=1500
DIVERGENCE_BYTES_BUDGET=65536
MEM_SERVED_BYTES_BUDGET=33554432

CGROOT=/sys/fs/cgroup/chess-det
MODES=(regular-det spec-det spec-vmfork)

log() { printf '\n=== %s\n' "$*" >&2; }
PASS=0
FAIL=0
check() { # check <name> <rc: 0 pass>
  local name=$1 rc=$2
  if [[ $rc = 0 ]]; then echo "GATE10_PASS $name"; PASS=$((PASS+1));
  else echo "GATE10_FAIL $name"; FAIL=$((FAIL+1)); fi
}
cond_check() { # cond_check <name> <command...>: pass iff command succeeds
  local name=$1; shift
  if "$@"; then check "$name" 0; else check "$name" 1; fi
}
budget_check() { # budget_check <name> <actual> <budget>: pass iff actual <= budget
  local name=$1 actual=$2 budget=$3
  if le "$actual" "$budget"; then
    check "$name (max $actual <= $budget)" 0
  else
    check "$name (max $actual > $budget)" 1
  fi
}

# --- csv/totals extractors (python; CSV has empty fields) -----------------------
total_key() { # total_key <totals.csv> <key>
  $PY - "$1" "$2" <<'PY'
import csv, sys
with open(sys.argv[1]) as fh:
    for row in csv.reader(fh):
        if len(row) == 2 and row[0] == sys.argv[2]:
            print(row[1]); break
PY
}

cand_max() { # cand_max <candidates.csv> <column>  (max over numeric fields; 0 if none)
  $PY - "$1" "$2" <<'PY'
import csv, sys
vals = []
with open(sys.argv[1]) as fh:
    for row in csv.DictReader(fh):
        v = row.get(sys.argv[2], "")
        if v not in ("", None):
            vals.append(float(v))
print(max(vals) if vals else 0)
PY
}

# numeric compare: le $1 $2 -> rc 0 iff $1 <= $2; gt likewise
le() { $PY -c "import sys; sys.exit(0 if float(sys.argv[1]) <= float(sys.argv[2]) else 1)" "$1" "$2"; }
gt() { $PY -c "import sys; sys.exit(0 if float(sys.argv[1]) > float(sys.argv[2]) else 1)" "$1" "$2"; }

# --- leak oracle ($OUT-scoped only: this box runs other tenants) ----------------
strays_in() { # strays_in <dir-substring>: print matching daemon/VMM/worker procs
  ps -eo pid=,args= | grep -E '(firecracker|nydusd|memsnap|agentvfs|det_worker)' \
    | grep -F "$1" | grep -v grep || true
}
cgroup_leftovers() { # candidate cgroup dirs left under the delegated root
  ls "$CGROOT" 2>/dev/null | grep -E '^chess-(cand|preflight)' || true
}
sweep_cgroups() { # kill + rmdir any leftover candidate cgroups
  for d in "$CGROOT"/chess-cand-* "$CGROOT"/chess-preflight-*; do
    [[ -d $d ]] || continue
    echo 1 > "$d/cgroup.kill" 2>/dev/null || true
    rmdir "$d" 2>/dev/null || true
  done
}
sweep_out() { # sweep_out <dir>: kill any process carrying it (TERM then KILL)
  pkill -f "$1" 2>/dev/null || true
  sleep 0.5
  pkill -9 -f "$1" 2>/dev/null || true
}
sweep() { # the gate's own footprint: $OUT processes + candidate cgroups
  sweep_out "$OUT"
  sweep_cgroups
  for m in $(mount | grep -o "$OUT/[^ ]*/mount" 2>/dev/null || true); do
    fusermount3 -u "$m" >/dev/null 2>&1 || fusermount3 -uz "$m" >/dev/null 2>&1 || true
  done
}

# --- binaries --------------------------------------------------------------------
log "binaries (build only if missing)"
[[ -x $ROOT/target/debug/memsnap && -x $ROOT/target/debug/store_dump ]] \
  || cargo build -p agentvfs --bin memsnap --bin store_dump --manifest-path "$ROOT/Cargo.toml" >&2
[[ -x $ROOT/target/debug/nydusd ]] \
  || cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml" >&2
[[ -x $ROOT/build/agentvfs && -x $ROOT/build/agentvfs-ctl ]] \
  || { echo "missing $ROOT/build/agentvfs{,-ctl} (the C++ daemon build)" >&2; exit 1; }
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
if [[ ! -x $FC ]]; then
  FC_DIR=$ROOT/thirdparty/firecracker
  if [[ ! -e $FC_DIR/build/seccomp-shim/libseccomp.so ]]; then
    mkdir -p "$FC_DIR/build/seccomp-shim"
    ln -s /lib/x86_64-linux-gnu/libseccomp.so.2 "$FC_DIR/build/seccomp-shim/libseccomp.so"
  fi
  log "building firecracker"
  ( cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" \
      cargo build >&2 )
fi
[[ -x $PY ]] || { echo "missing benchmark venv: $PY" >&2; exit 1; }

# --- device access ------------------------------------------------------------------
[[ -r /dev/kvm && -w /dev/kvm ]] || { echo "/dev/kvm not accessible to this user" >&2; exit 1; }
[[ -r /dev/userfaultfd && -w /dev/userfaultfd ]] \
  || { echo "/dev/userfaultfd not accessible; run: sudo chmod 0666 /dev/userfaultfd" >&2; exit 1; }

# --- cgroup delegation provisioning (header: environment provisioning) ---------------
CACHE_COST=$($PY -c "import yaml; print(yaml.safe_load(open('$CONFIG'))['det']['cache_cost_s'])")
log "cgroup delegation at $CGROOT (provision via docker if missing)"
if ! (mkdir "$CGROOT/.gate10-probe" 2>/dev/null && rmdir "$CGROOT/.gate10-probe" 2>/dev/null); then
  docker run --rm --privileged -v /sys/fs/cgroup:/cg busybox \
    sh -c "mkdir -p /cg/chess-det && chown -R $(id -u):$(id -g) /cg/chess-det" >&2
  mkdir "$CGROOT/.gate10-probe" && rmdir "$CGROOT/.gate10-probe"
fi
# Enroll THIS gate shell: candidate-leaf moves need the common ancestor's
# cgroup.procs owned by this user ($$ expands here, before docker runs).
docker run --rm --privileged --pid=host -v /sys/fs/cgroup:/cg busybox \
  sh -c "echo $$ > /cg/chess-det/cgroup.procs" >&2
export CHESS_CGROUP_ROOT=$CGROOT

# --- guest rootfs (rebuilt per gate run with the gate's knobs) ------------------------
log "building the guest rootfs (SPECCHESS_CACHE_COST=$CACHE_COST)"
SPECCHESS_CACHE_COST=$CACHE_COST bash "$BENCH/guest/build-rootfs.sh" >&2

# --- sweep leftovers; fresh $OUT; cleanup on exit --------------------------------------
trap sweep EXIT
sweep
rm -rf "$OUT"
mkdir -p "$OUT/results"

# === ARM RUNS: 3 counted runs x 3 modes ===============================================
run_mode() { # run_mode <run N> <mode>
  local n=$1 mode=$2
  local run_dir=$OUT/run$n/$mode results=$OUT/results/run$n/$mode
  mkdir -p "$run_dir" "$results"
  "$PY" "$BENCH/main.py" --mode "$mode" --config "$CONFIG" \
    --run-dir "$run_dir" --results-dir "$results" \
    > "$OUT/run$n-$mode.log" 2>&1
}

for n in 1 2 3; do
  log "counted run $n of 3"
  committed_ref=""
  for mode in "${MODES[@]}"; do
    run_dir=$OUT/run$n/$mode results=$OUT/results/run$n/$mode
    t0=$(date +%s)
    if run_mode "$n" "$mode"; then
      check "run$n/$mode exit 0" 0
    else
      check "run$n/$mode exit 0" 1
      echo "  (log: $OUT/run$n-$mode.log)" >&2
      continue
    fi
    # lossless postcondition (committed moves replay byte-equal)
    ll=$($PY -c "import json; print(json.load(open('$results/lossless.json'))['ok'])")
    cond_check "run$n/$mode lossless postcondition" test "$ll" = True
    # leak oracle after every mode (the mode must clean up after itself)
    strays=$(strays_in "$run_dir")
    cgl=$(cgroup_leftovers)
    mounted=$(mount | grep -F "$run_dir/mount" || true)
    cond_check "run$n/$mode zero leaks (process/cgroup/mount)" \
      test -z "$strays$cgl$mounted"
    if [[ -n $strays$cgl$mounted ]]; then
      echo "  strays: $strays $cgl $mounted" >&2
    fi
    # cross-mode trajectory oracle
    if [[ -z $committed_ref ]]; then
      committed_ref=$results/committed.json
    else
      cond_check "run$n/$mode trajectory == ${MODES[0]} trajectory" \
        cmp -s "$committed_ref" "$results/committed.json"
    fi
    # spec-mode hit/miss sanity + budgets
    if [[ $mode != regular-det ]]; then
      hits=$(total_key "$results/totals.csv" prelaunched_hits)
      windows=$(total_key "$results/totals.csv" prediction_windows)
      if gt "$hits" 0 && gt "$windows" "$hits"; then
        check "run$n/$mode hit/miss sanity (0 < $hits < $windows)" 0
      else
        check "run$n/$mode hit/miss sanity (hits $hits of $windows)" 1
      fi
      spinup_max=$(cand_max "$results/candidates.csv" spinup_ms)
      div_max=$(cand_max "$results/candidates.csv" divergence_bytes)
      if [[ $mode = spec-det ]]; then
        budget_check "run$n/$mode cgroup spinup" "$spinup_max" $CG_SPINUP_BUDGET_MS
      else
        budget_check "run$n/$mode child spinup" "$spinup_max" $FORK_SPINUP_BUDGET_MS
        fork_max=$(cand_max "$results/candidates.csv" fork_ms)
        budget_check "run$n/$mode fork_ms" "$fork_max" $FORK_MS_BUDGET_MS
        snap_max=$(cand_max "$results/candidates.csv" snapshot_ms)
        budget_check "run$n/$mode snapshot per ply" "$snap_max" $SNAPSHOT_BUDGET_MS
        served_max=$(cand_max "$results/candidates.csv" mem_served_bytes)
        budget_check "run$n/$mode mem served bytes" "$served_max" $MEM_SERVED_BYTES_BUDGET
      fi
      budget_check "run$n/$mode divergence bytes" "$div_max" $DIVERGENCE_BYTES_BUDGET
    fi
    t1=$(date +%s)
    echo "run$n/$mode wall $((t1-t0))s (harness wall_s $(total_key "$results/totals.csv" wall_s))"
  done
done

# === ARM KILL: mid-run kill -9 leak oracle =============================================
log "kill arm: spec-vmfork killed mid-run"
KILLD=$OUT/kill-vmfork
mkdir -p "$KILLD/results"
"$PY" "$BENCH/main.py" --mode spec-vmfork --config "$CONFIG" \
  --run-dir "$KILLD/run" --results-dir "$KILLD/results" \
  > "$OUT/kill-vmfork.log" 2>&1 &
KPID=$!
for _ in $(seq 300); do
  if grep -q "\[fc_backend\] fork p" "$OUT/kill-vmfork.log" 2>/dev/null; then break; fi
  if ! kill -0 $KPID 2>/dev/null; then break; fi
  sleep 0.5
done
kill -9 $KPID 2>/dev/null || true
wait $KPID 2>/dev/null || true
sleep 1
strays=$(strays_in "$KILLD/run")
cond_check "kill-arm spec-vmfork orphans detected (oracle works)" test -n "$strays"
echo "$strays" | head -5 >&2
sweep_out "$KILLD/run"
sleep 1
cond_check "kill-arm spec-vmfork zero leftovers after sweep" \
  test -z "$(strays_in "$KILLD/run")"

log "kill arm: spec-det killed mid-run"
KILLD=$OUT/kill-specdet
mkdir -p "$KILLD/results"
"$PY" "$BENCH/main.py" --mode spec-det --config "$CONFIG" \
  --run-dir "$KILLD/run" --results-dir "$KILLD/results" \
  > "$OUT/kill-specdet.log" 2>&1 &
KPID=$!
for _ in $(seq 240); do
  if ls "$CGROOT" 2>/dev/null | grep -q '^chess-cand-'; then break; fi
  if ! kill -0 $KPID 2>/dev/null; then break; fi
  sleep 0.5
done
sleep 1
kill -9 $KPID 2>/dev/null || true
wait $KPID 2>/dev/null || true
sleep 1
strays=$(strays_in "$KILLD/run")
cgl=$(cgroup_leftovers)
cond_check "kill-arm spec-det orphans detected (oracle works)" \
  test -n "$strays$cgl"
{ echo "$strays"; echo "$cgl"; } | grep -v '^$' | head -6 >&2 || true
sweep_out "$KILLD/run"
sleep 1
sweep_cgroups
if mountpoint -q "$KILLD/run/mount" 2>/dev/null; then
  fusermount3 -u "$KILLD/run/mount" 2>/dev/null || true
fi
strays=$(strays_in "$KILLD/run")
cgl=$(cgroup_leftovers)
mounted=$(mount | grep -F "$KILLD/run/mount" || true)
cond_check "kill-arm spec-det zero leftovers after sweep" \
  test -z "$strays$cgl$mounted"

# === ARM VERIFY: independent verification from artifacts ===============================
log "independent verification arm (fresh process, artifacts only)"
if BENCH=$BENCH $PY - "$OUT" "${MODES[@]}" <<'PY'
import csv, json, os, sys
from pathlib import Path

sys.path.insert(0, os.environ["BENCH"])
from src.game import replay  # independent replay of the committed trajectory

out = Path(sys.argv[1])
modes = sys.argv[2:]
failures = []

def check(name, ok):
    print(("GATE10_PASS " if ok else "GATE10_FAIL ") + name)
    if not ok:
        failures.append(name)

CG_SPINUP_BUDGET_MS = 150
FORK_SPINUP_BUDGET_MS = 900
FORK_MS_BUDGET_MS = 400
SNAPSHOT_BUDGET_MS = 1500
DIVERGENCE_BYTES_BUDGET = 65536
MEM_SERVED_BYTES_BUDGET = 33554432

def totals(path):
    with open(path) as fh:
        return {r[0]: r[1] for r in csv.reader(fh) if len(r) == 2}

def rows(path):
    with open(path) as fh:
        return list(csv.DictReader(fh))

for n in (1, 2, 3):
    committed = {}
    for mode in modes:
        rdir = out / "results" / f"run{n}" / mode
        c = json.loads((rdir / "committed.json").read_text())
        # independent lossless replay: the committed moves must reproduce a
        # valid final state equal to the runner's lossless claim
        state = replay(c["initial_fen"], c["moves"])
        ll = json.loads((rdir / "lossless.json").read_text())
        check(f"verify run{n}/{mode} independent replay matches lossless fen",
              state.fen == ll["final_fen"] and ll["ok"] is True)
        committed[mode] = (c["initial_fen"], tuple(c["moves"]))
        t = totals(rdir / "totals.csv")
        cand_csv = rdir / "candidates.csv"
        crows = rows(cand_csv) if cand_csv.exists() else []
        if mode != "regular-det":
            hits, windows = int(t["prelaunched_hits"]), int(t["prediction_windows"])
            # recompute hits from perstep.csv rather than trusting totals
            with open(rdir / "perstep.csv") as fh:
                steps = list(csv.DictReader(fh))
            re_hits = sum(1 for s in steps if s["prelaunched_hit"] == "True")
            re_windows = sum(1 for s in steps if s["source"] != "prepared")
            check(f"verify run{n}/{mode} hit/miss recomputed (0 < {re_hits} < {re_windows})",
                  hits == re_hits and windows == re_windows and 0 < re_hits < re_windows)
            spinups = [float(r["spinup_ms"]) for r in crows if r["spinup_ms"]]
            budget = CG_SPINUP_BUDGET_MS if mode == "spec-det" else FORK_SPINUP_BUDGET_MS
            check(f"verify run{n}/{mode} spinup max {max(spinups):.0f} <= {budget}",
                  max(spinups) <= budget)
            divs = [float(r["divergence_bytes"]) for r in crows if r["divergence_bytes"]]
            check(f"verify run{n}/{mode} divergence max {max(divs):.0f} <= {DIVERGENCE_BYTES_BUDGET}",
                  max(divs) <= DIVERGENCE_BYTES_BUDGET)
            if mode == "spec-vmfork":
                snaps = [float(r["snapshot_ms"]) for r in crows if r["snapshot_ms"]]
                forks = [float(r["fork_ms"]) for r in crows if r["fork_ms"]]
                served = [float(r["mem_served_bytes"]) for r in crows if r["mem_served_bytes"]]
                check(f"verify run{n}/{mode} snapshot max {max(snaps):.0f} <= {SNAPSHOT_BUDGET_MS}",
                      max(snaps) <= SNAPSHOT_BUDGET_MS)
                check(f"verify run{n}/{mode} fork_ms max {max(forks):.0f} <= {FORK_MS_BUDGET_MS}",
                      max(forks) <= FORK_MS_BUDGET_MS)
                check(f"verify run{n}/{mode} mem served max {max(served):.0f} <= {MEM_SERVED_BYTES_BUDGET}",
                      max(served) <= MEM_SERVED_BYTES_BUDGET)
                # the fork-inheritance proof: every merged winner had a cache hit
                winners = [r for r in crows if r["outcome"] == "merged-winner"]
                check(f"verify run{n}/{mode} every winner inherited the cache "
                      f"({sum(1 for r in winners if r['cache_hit'] == 'True')}/{len(winners)})",
                      bool(winners) and all(r["cache_hit"] == "True" for r in winners))
    check(f"verify run{n} trajectory byte-identical across modes",
          len(set(committed.values())) == 1)

sys.exit(1 if failures else 0)
PY
then
  check "independent verification arm" 0
else
  check "independent verification arm" 1
fi

# === ARM REGRESS: spike + pytest ========================================================
if [[ $REGRESS = 1 ]]; then
  log "regression arm: spike-vmchild-merge.sh"
  if bash "$ROOT/scripts/spike/spike-vmchild-merge.sh" > "$OUT/regress-spike.log" 2>&1; then
    check "regression spike-vmchild-merge" 0
  else
    check "regression spike-vmchild-merge" 1
    tail -20 "$OUT/regress-spike.log" >&2
  fi
  log "regression arm: benchmark pytest suite"
  if ( cd "$BENCH" && .venv/bin/python -m pytest -q > "$OUT/regress-pytest.log" 2>&1 ); then
    check "regression pytest suite" 0
  else
    check "regression pytest suite" 1
  fi
  tail -1 "$OUT/regress-pytest.log" >&2
fi

# === comparison table ===================================================================
log "comparison (means over counted runs; full artifacts under $OUT/results)"
$PY - "$OUT" "${MODES[@]}" <<'PY'
import csv, sys
from pathlib import Path

out = Path(sys.argv[1])
modes = sys.argv[2:]

def totals(path):
    with open(path) as fh:
        return {r[0]: r[1] for r in csv.reader(fh) if len(r) == 2}

def col(rdir, name):
    p = rdir / "candidates.csv"
    if not p.exists():
        return []
    with open(p) as fh:
        return [float(r[name]) for r in csv.DictReader(fh) if r.get(name)]

print(f"{'mode':<12} {'wall_s':>7} {'saved_s':>7} {'hits/win':>9} "
      f"{'spinup_ms':>10} {'fork_ms':>8} {'snap_ms':>8} {'div_B':>7} {'memserv_MB':>10}")
for mode in modes:
    walls, saved, hits, wins = [], [], 0, 0
    spinups, forks, snaps, divs, served = [], [], [], [], []
    for n in (1, 2, 3):
        rdir = out / "results" / f"run{n}" / mode
        if not (rdir / "totals.csv").exists():
            continue
        t = totals(rdir / "totals.csv")
        walls.append(float(t["wall_s"]))
        saved.append(float(t["latency_saved_s"]))
        hits += int(t["prelaunched_hits"])
        wins += int(t["prediction_windows"])
        spinups += col(rdir, "spinup_ms")
        forks += col(rdir, "fork_ms")
        snaps += col(rdir, "snapshot_ms")
        divs += col(rdir, "divergence_bytes")
        served += col(rdir, "mem_served_bytes")
    mean = lambda xs: sum(xs) / len(xs) if xs else 0.0
    print(f"{mode:<12} {mean(walls):7.1f} {mean(saved):7.2f} {hits:>4}/{wins:<4} "
          f"{mean(spinups):10.1f} {mean(forks):8.1f} {mean(snaps):8.1f} "
          f"{max(divs) if divs else 0:7.0f} "
          f"{(max(served)/1048576) if served else 0:10.1f}")
PY

echo
if [[ $FAIL = 0 ]]; then
  echo "GATE10_PASS ($PASS checks, artifacts: $OUT)"
  exit 0
else
  echo "GATE10_FAIL ($FAIL failed of $((PASS+FAIL)) checks, artifacts: $OUT)" >&2
  exit 1
fi
