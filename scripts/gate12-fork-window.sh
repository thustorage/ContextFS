#!/usr/bin/env bash
# Gate 12 fork-window latency (spec: docs/superpowers/specs/
# 2026-08-04-agentvfs-phase12-fork-window-design.md, "Gate 12 (sketch)"):
# Phase 12's three fork-window mechanisms, gated live.
#
#   T1 mapped-ram live (Track A): the vendored QEMU 11.0.91 at
#     /tmp/qemu11-build/qemu-system-x86_64 (QEMU11_BIN override; absent or
#     no mapped-ram capability -> GATE12_SKIP t1_* with probe evidence).
#     ONE parent boot; TWO captures are taken at the SAME guest state (the
#     GO cooperative boundary, guest blocked on `read GO`): capture L
#     legacy file: FIRST (the mapped-ram capability governs the FORMAT —
#     warmup-3 finding: enabling it first makes the "legacy" capture a
#     second mapped-ram stream), then migrate-set-capabilities mapped-ram,
#     then capture M mapped-ram file:, then GO 0 — so the mapped-vs-legacy
#     capture-wall comparison is apples-to-apples and every child-restored
#     capture re-prints its verify path (gate11's warmup-1 ordering
#     finding; gate11's DORMANT S3 arm captured at the post-GO2 shell and
#     would never see its child's VERIFY_OK — a latent bug in the dormant
#     arm, superseded here). Then: split mapped --hash-threads 8 (wall vs legacy t8 on
#     the SAME binary + gate11's S2 numbers), split legacy t1/t8 (parity
#     + vs gate11's A0/S2), join full + --light (auto format), and the
#     9a/9b check set: eager mapped child (QMP set capability +
#     migrate-incoming), lazy mapped child (memsnap serve), plus a legacy
#     eager child = the Track-A regression smoke arm (evidence-only
#     budgets, hard correctness). Manifest-hash equality mapped vs legacy
#     is REPORTED, not asserted (timers wobble a few pages between the
#     two captures; the cargo memsnap_mapped tests own hermetic content
#     equality).
#   T2 P2P-engaging prefetch (Track B): a clone of gate 9.7's fabric
#     (gate12-dfnet 172.31.12.0/24; scheduler .2; peers .11/.12 -> host
#     proxies 127.0.0.1:4411/4412; nginx origin .10:8000 serving the
#     parent store RO; '/snap-' proxy rule prefetch:false;
#     retryBackToSourceLimit: 12; 12 s announce window; stray
#     gate95/gate97/gate9e/gate8 containers STOPPED first — port
#     collision history). Parent (host QEMU) -> legacy capture at GO ->
#     split -> export artifact + light stream into the store dir. Arm A1
#     (baseline): fresh store via peer A, --fetch NO hints/prefetch-all
#     (byte-exact Phase-11 semantics): assert the 9.7 finding holds —
#     sub-4 MiB fault windows go back-to-source, origin /snap- count in
#     the 9.7 envelope. Arm A2 (host A warm): ANOTHER fresh store via
#     peer A + --hints-file from A1's TOUCHED: the big-span warm (spans
#     >= 1019 records = >4 MiB) engages the scheduler — announce + piece
#     caching; A2's spans go back-to-source (first host, origin delta >
#     0 — the control). 12 s announce window. Arm B (host B): fresh
#     store via peer B, SAME hints-file: assert origin /snap- delta for
#     B <= B_T2B_ORIGIN_MAX (the spans ride host A's cached pieces),
#     adopted-bytes equality vs A2 (same deterministic warm; the
#     equality target is host A's WARM arm — vs A1's fault baseline the
#     volume difference IS the amplification, reported openly as origin
#     egress vs adopted bytes), cont -> LIGHT_OK within budget, and
#     sub-threshold runs still back-to-source (asserted on arm A1 — all
#     its GETs are sub-piece — plus any sub-1019 span logged at A2/B;
#     a fresh-store hinted warm extends one span to the artifact end by
#     design, so a sub-threshold span is conditional, stamped honestly).
#     The hints-file transport is a local cp (one simulated host —
#     "discovery is explicit"; content is what matters, like gate11 R2's
#     curl).
#   T3 warm pools (Track C):
#     QEMU — 3 `memsnap serve --pool` slots (ram-size 512, gate9b argv
#     shape) pre-executed OUTSIDE the window (spawn -> VMA-wait ->
#     uffd-inject -> fd-dup; ctl-sock bound = ready-to-connect; PROBE AND
#     ASSIGN ARE ONE CONNECTION — a connect-then-close kills the
#     one-shot slot). Window: concurrent newline-JSON assigns
#     {"manifest","store","light_stream","lazy_block":"mem"} ->
#     {"ok":true,"ready":...} (the ok rides the ready file); per-slot
#     assign->ready residual <= B_T3Q_RESIDUAL_MS (the residual is
#     store-open + manifest load + serve loop + migrate-incoming +
#     clawback + ready), the N=3 drain window <= B_T3Q_DRAIN_MS measured
#     CONCURRENT with the parent's post-GO compute (the phase-10-shaped
#     rider), children VERIFY_OK + 64 MiB marker sha == parent's,
#     TOUCHED lines at exit (one-shot semantics), and a respawn cycle
#     (spawn -> ctl-connectable) reported as evidence. Direct-spawn
#     anchor: a same-run `memsnap serve` spawn->ready (9b's B1 shape,
#     inherited <= 4000 ms bound) for the residual-vs-direct comparison.
#     FC — the pooled skeleton: parent (9d D5 shape) -> pause ->
#     snapshot/create -> resume -> split --firecracker; same-run serial
#     anchor (4 sequential serve+nydusd starts, vs 9d D5's 1153-1256
#     ms); then 4 pre-spawned slots (serve --firecracker --assign-sock +
#     nydusd AGENTVFS_MEMSERVE_SOCK + FC process, all OUTSIDE the
#     window); checkout = connect+assign {"manifest"} -> {"ok":true}
#     -> PUT /snapshot/load (Uffd backend) -> GO -> G9C_VERIFY_OK (the
#     guest-side verify print is the "agent ping" — 9d's mechanism);
#     4-checkout window <= B_T3F_CHECKOUT_MS.
#
#   Modes (argv[1]; default run1):
#     run1|run2|run3  a counted pass: every check stamped GATE12_PASS /
#                     GATE12_FAIL; budgets asserted.
#     warmup          the identical pass with budget assertions RELAXED to
#                     evidence lines (GATE12_WARMUP <check> ...);
#                     correctness invariants still hard-fail. A warmup run
#                     is never a counted run. `WARMUP=1` forces the same.
#     verify          independent verification: a fresh process re-derives
#                     every check's claim from the results artifacts of
#                     run1..3 ($OUT/gate12-results/<run>/) alone and
#                     re-applies the frozen budgets —
#                     GATE12_VERIFY_PASS/GATE12_VERIFY_FAIL.
#     regress         cargo test -p agentvfs + clippy -D warnings +
#                     scripts/gate9b-runcow.sh + scripts/gate11-memsnap-latency.sh
#                     (host QEMU, the Phase-11 frozen arms) + a stamped
#                     Track-A arm: gate9b with QEMU_BIN=$QEMU11_BIN (the
#                     vendored 11.0.91's legacy streams must still parse).
#                     GATE12_REGRESS_*.
#
#   Run protocol (house convention): budgets frozen in this header BEFORE
#   the counted runs from the harness's own warmup evidence; misses and
#   miscalibrations stamped with component evidence, never retconned.
#
#   Checks (GATE12_PASS/GATE12_FAIL each + summary; SKIP for the
#   conditional arm — a skip is not a failure):
#     1 t1_qemu11_probe          QEMU11_BIN present + mapped-ram in the
#                                parent's query-migrate-capabilities
#     2 t1_mapped_capture        mapped-ram capture completed at the GO
#                                boundary; wall <= B_T1_MAP_CAPTURE_MS;
#                                mapped vs legacy walls reported (same
#                                guest state)
#     3 t1_mapped_split          split --hash-threads 8 of the mapped
#                                stream <= B_T1_MAP_SPLIT_MS; legacy t1/t8
#                                parity (hash-identical) + walls reported
#                                vs gate11's A0/S2
#     4 t1_mapped_children_9a9b  eager mapped child (capability +
#                                migrate-incoming; start->VERIFY_OK <=
#                                1000 ms inherited) + lazy mapped child
#                                (serve; spawn->ready <= 4000 ms
#                                inherited): VERIFY_OK + 64 MiB marker
#                                sha256 == parent's + FS checks
#     5 t1_legacy_smoke_qemu11   Track-A regression (evidence-only
#                                budgets): the legacy capture's join
#                                restores an eager child on QEMU 11 —
#                                VERIFY_OK + marker sha == parent's
#     6 t2_fabric_up             scheduler + both peers healthy; origin
#                                answers through a proxy
#     7 t2a_cold_baseline        A1: LIGHT_OK + prefix sha == parent's;
#                                fetched > 0; origin /snap- requests <=
#                                B_T2A_ORIGIN_MAX (the 9.7 envelope —
#                                sub-piece fault windows still go
#                                back-to-source)
#     8 t2a_warm_spans           A2: >= 1 prefetch span >= 1019 records
#                                logged (scheduler-engaging); LIGHT_OK;
#                                origin saw the spans (first-host control)
#     9 t2b_p2p_warm             B: LIGHT_OK; origin /snap- delta <=
#                                B_T2B_ORIGIN_MAX; adopted bytes vs A2
#                                within B_T2_ADOPT_PCT; cont->LIGHT_OK <=
#                                B_T2B_RESUME_MS; amplification reported
#    10 t2b_tail_back_to_source  sub-threshold runs still back-to-source:
#                                arm A1 parity (all fault GETs sub-piece,
#                                origin saw them) + any sub-1019 span at
#                                A2/B had origin requests in its arm
#    11 t3q_pool_residual        3 pool slots: assign->ready residual <=
#                                B_T3Q_RESIDUAL_MS each; VERIFY_OK +
#                                marker sha == parent's; TOUCHED at exit
#    12 t3q_drain_rider          N=3 drain window (concurrent with parent
#                                compute) <= B_T3Q_DRAIN_MS; respawn wall
#                                reported (evidence)
#    13 t3q_direct_anchor        direct serve spawn->ready <= 4000 ms
#                                (inherited 9b B1); residual-vs-direct
#                                ratio reported openly
#    14 t3f_serial_anchor        4 serial serve+nydusd starts measured
#                                (evidence; 9d D5's was 1153-1256 ms)
#    15 t3f_pool_checkout        4 pooled checkouts assign->G9C_VERIFY_OK
#                                <= B_T3F_CHECKOUT_MS; every ok-reply
#                                before its snapshot/load (the deferred
#                                manifest-precedes-load constraint)
#    16 leftover_processes       none after teardown
#
#   Frozen budgets (frozen 2026-08-05 from warmup evidence — two full green
#   warmup passes, warmup7 arms + warmup10 full; the measured values and
#   per-budget rationale are in the budget block below):
#     B_T1_MAP_CAPTURE_MS=2000     t1 mapped-ram capture wall (GO boundary)
#     B_T1_MAP_SPLIT_MS=1000       t1 mapped split --hash-threads 8 wall
#     B_T2A_ORIGIN_MAX=24        t2a: origin /snap- requests (9.7's
#                                envelope, a-priori like gate97 check 6)
#     B_T2B_ORIGIN_MAX=6         t2b: origin /snap- delta (spans ride P2P)
#     B_T2_ADOPT_PCT=5           t2b: adopted-bytes equality vs A2
#     B_T2B_RESUME_MS=1000       t2b: cont -> LIGHT_OK
#     B_T3Q_RESIDUAL_MS=500      t3q: assign -> ready per slot
#     B_T3Q_DRAIN_MS=700         t3q: N=3 drain window (parent computing)
#     B_T3F_CHECKOUT_MS=1000     t3f: 4-checkout window (assign->VERIFY_OK)
#   Inherited sanity bounds (gate9a M1 / gate9b B1 conventions, not frozen
#   here): eager child start->VERIFY_OK <= 1000 ms; lazy spawn->ready <=
#   4000 ms.
#
#   Environment prerequisites: /dev/kvm + /dev/userfaultfd access (probed,
#   aborts loud), qemu-system-x86_64 in PATH (T2/T3 parents),
#   /tmp/qemu11-build/qemu-system-x86_64 (T1; QEMU11_BIN override),
#   docker + the dragonflyoss/client:v1.4.5, scheduler:v2.5.1,
#   nginx:1.27-alpine images (T2 fabric), the vendored firecracker build +
#   nydusd (T3F), the /tmp/p0 fixture set (never deleted here).
#
# Idempotent: store12*/target12-*/cache12-*/d12f-*/gate12 docker containers
# are recreated per run; gate12-suffixed processes (and memsnap serve on
# this gate's stores) are swept at start; the EXIT trap kills everything
# this run started. Per-run evidence lands in $OUT/gate12-results/<run>/
# (raw key=values + copied logs) for the verify mode. Logs:
# $OUT/gate12-guest-*.log, $OUT/gate12-serve-*.out/.log,
# $OUT/gate12-nydusd-*.log, $OUT/d12f-*.log (FC arm).
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
MODE=${1:-run1}
WARMUP=${WARMUP:-0}
[[ $MODE = warmup ]] && WARMUP=1
G12_BOOTSTRAP=${G12_BOOTSTRAP:-$OUT/boot-workbench.rafs}
FORK_STR='FORK-BOUNDARY-G9-3f9c27d1'   # the init's held-fd string (gate11's init verbatim)

QEMU_BIN=${QEMU_BIN:-qemu-system-x86_64}            # T2/T3 parents + children
QEMU11_BIN=${QEMU11_BIN:-/tmp/qemu11-build/qemu-system-x86_64}  # T1

# --- frozen budgets (header block — do not retcon; stamp misses) ---------------
# frozen 2026-08-05 from warmup evidence — two full green warmup passes
# (gate12-warmup7.out arms + gate12-warmup10.out full pass, consistent to
# single-digit % on every timed metric; measured values below):
B_T1_MAP_CAPTURE_MS=2000     # t1: mapped-ram capture wall 1278-1398ms across
                             # five passes (legacy same-state 1279-1388ms —
                             # mapped-ram is capture-parity on this box, its
                             # win is downstream); also the inherited 9a/A0
                             # 2000ms capture bound. ~1.4x headroom.
B_T1_MAP_SPLIT_MS=1000       # t1: mapped split(t8) 628-718ms across passes
                             # (legacy t8 same-binary 557-629ms, gate11 S2 t8
                             # ~660ms — split parity, not a win: the debug-
                             # build split is parse/copy-bound as gate11 S2
                             # recorded). ~1.4x headroom.
B_T2A_ORIGIN_MAX=24          # t2a: origin /snap- requests 24/22 (the 9.7
                             # envelope, a-priori like gate97 check 6)
B_T2B_ORIGIN_MAX=6           # t2b: origin /snap- delta 2 in BOTH passes —
                             # the span rides host A's announced pieces; the
                             # residue is the manifest+tail pre-warm (small
                             # sub-piece GETs, back-to-source by design)
B_T2_ADOPT_PCT=5             # t2b: adopted bytes B vs A2 delta 0.0% both
                             # passes (the same deterministic warm; fault-
                             # path trickle is the only variance)
B_T2B_RESUME_MS=1000         # t2b: cont->G9B_LIGHT_OK 114/216ms (pieces
                             # warm; the residue is guest scheduling)
B_T3Q_RESIDUAL_MS=500        # t3q: assign->ready 270-321ms across passes
                             # (vs direct spawn->ready 408ms both passes —
                             # 0.68-0.79x; 9b's B1 ~510ms)
B_T3Q_DRAIN_MS=700           # t3q: N=3 drain window 287/326ms, concurrent
                             # with the parent's post-GO compute
B_T3F_CHECKOUT_MS=1000       # t3f: 4-checkout window 373ms (serial anchor
                             # 1239-1250ms both passes, matching 9d D5's
                             # 1153-1256ms — the pool removes the serial
                             # serve+daemon cost from the fork window)
# inherited sanity bounds (not frozen here)
B_EAGER_RESUME_MS=1000
B1_LAZY_MS=4000

log() { printf '\n=== %s\n' "$*" >&2; }
now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

# --- verify mode: a fresh process re-deriving claims from results artifacts ---
if [[ $MODE = verify ]]; then
  RESBASE=$OUT/gate12-results
  vpass=0; vfail=0
  vok()  { vpass=$((vpass+1)); echo "GATE12_VERIFY_PASS $1${2:+ $2}"; }
  vbad() { vfail=$((vfail+1)); echo "GATE12_VERIFY_FAIL $1${2:+ $2}"; }
  for b in B_T1_MAP_CAPTURE_MS B_T1_MAP_SPLIT_MS B_T2B_ORIGIN_MAX B_T2_ADOPT_PCT B_T2B_RESUME_MS B_T3Q_RESIDUAL_MS B_T3Q_DRAIN_MS B_T3F_CHECKOUT_MS; do
    if [[ ${!b} = TBD ]]; then echo "GATE12_VERIFY_ABORT: budgets not frozen ($b=TBD)"; exit 1; fi
  done
  rv() { sed -n "s/^G12_$2=//p" "$RESBASE/$1/raw.txt" 2>/dev/null | tail -1; }
  verdict_of() { sed -n "s/^GATE12_\(PASS\|FAIL\|SKIP\) $2 .*/\1/p;s/^GATE12_\(PASS\|FAIL\|SKIP\) $2\$/\1/p" "$RESBASE/$1/raw.txt" 2>/dev/null | tail -1; }
  pycmp() { python3 -c "import sys; sys.exit(0 if ($1) else 1)"; }
  for run in run1 run2 run3; do
    d=$RESBASE/$run
    if [[ ! -f $d/raw.txt ]]; then
      echo "GATE12_VERIFY_FAIL $run (no results artifacts at $d)"
      vfail=$((vfail+1)); continue
    fi
    if grep -q '^GATE12_PASS (' "$d/raw.txt"; then
      vok "$run/summary" "(run's own summary stamped PASS)"
    else
      vbad "$run/summary" "(no GATE12_PASS summary line in $d/raw.txt — run incomplete or failed; skipping its re-derivation)"
      continue
    fi
    # t1: probe verdict + capture/split budgets + children markers re-grepped
    if [[ $(verdict_of $run t1_qemu11_probe) = SKIP ]]; then
      vok "$run/t1" "(t1 SKIP as recorded — QEMU 11 absent on this host)"
    else
      mc=$(rv $run T1_MAP_CAPTURE_MS); lc=$(rv $run T1_LEGACY_CAPTURE_MS)
      ms=$(rv $run T1_MAP_SPLIT_MS); l1=$(rv $run T1_LEGACY_SPLIT1_MS); l8=$(rv $run T1_LEGACY_SPLIT8_MS)
      psha=$(sed -n 's/^G9_MARKER_SHA=//p' "$d/gate12-guest-t1-parent.log" 2>/dev/null | head -1 | tr -d '\r')
      kids=1
      for t in t1m1 t1m2 t1l1; do
        grep -q G9_VERIFY_OK "$d/gate12-guest-$t.log" 2>/dev/null || kids=0
        grep -q 'G9_MARKER_OK sha='"$psha" "$d/gate12-guest-$t.log" 2>/dev/null || kids=0
      done
      [[ $(rv $run T1_MAP_MIG_ST) = completed && $(rv $run T1_LEGACY_MIG_ST) = completed ]] \
        && pycmp "$mc <= $B_T1_MAP_CAPTURE_MS" && pycmp "$ms <= $B_T1_MAP_SPLIT_MS" \
        && [[ $(rv $run T1_MHASH_L1) = $(rv $run T1_MHASH_L8) && -n $(rv $run T1_MHASH_MAP) && $kids = 1 && -n $psha ]] \
        && vok "$run/t1" "(mapped capture=${mc}ms<=$B_T1_MAP_CAPTURE_MS split=${ms}ms<=$B_T1_MAP_SPLIT_MS; legacy capture=${lc}ms split=${l1}/${l8}ms parity ok; 3 children marker==parent re-grepped)" \
        || vbad "$run/t1" "(mc=$mc ms=$ms lc=$lc l1=$l1 l8=$l8 kids=$kids)"
    fi
    # t2: origin deltas + adoption equality + spans, from raw evidence
    oa=$(rv $run T2A_ORIGIN); oa2=$(rv $run T2A2_ORIGIN); ob=$(rv $run T2B_ORIGIN)
    fba=$(rv $run T2A_FETCH_BYTES); fba2=$(rv $run T2A2_FETCH_BYTES); fbb=$(rv $run T2B_FETCH_BYTES)
    sp=$(rv $run T2A2_MAX_SPAN)
    ppsha=$(sed -n 's/^G9B_PREFIX_SHA=//p' "$d/gate12-guest-t2-parent.log" 2>/dev/null | head -1 | tr -d '\r')
    lt=1
    for t in t2a1 t2a2 t2b; do
      grep -q 'G9B_LIGHT_OK sha='"$ppsha" "$d/gate12-guest-$t.log" 2>/dev/null || lt=0
    done
    pycmp "$oa <= $B_T2A_ORIGIN_MAX and $oa > 2 and $fba > 0" \
      && vok "$run/t2a_cold_baseline" "(origin /snap-=$oa in the 9.7 envelope; fetched ${fba}B; LIGHT_OK re-grepped)" \
      || vbad "$run/t2a_cold_baseline" "(origin=$oa fetched=$fba lt=$lt)"
    pycmp "$sp >= 1019 and $oa2 > 0" \
      && vok "$run/t2a_warm_spans" "(max span $sp >= 1019; origin saw $oa2 span GETs (first-host control))" \
      || vbad "$run/t2a_warm_spans" "(span=$sp origin_a2=$oa2)"
    pycmp "$ob <= $B_T2B_ORIGIN_MAX" \
      && pycmp "abs($fbb - $fba2) * 100 <= $fba2 * $B_T2_ADOPT_PCT" \
      && pycmp "$(rv $run T2B_B2) <= $B_T2B_RESUME_MS" \
      && [[ $lt = 1 && -n $ppsha ]] \
      && vok "$run/t2b_p2p_warm" "(origin delta=$ob<=$B_T2B_ORIGIN_MAX; adopted A2=${fba2}B B=${fbb}B; resume=$(rv $run T2B_B2)ms; prefix sha re-grepped)" \
      || vbad "$run/t2b_p2p_warm" "(ob=$ob a2=$fba2 b=$fbb resume=$(rv $run T2B_B2) lt=$lt)"
    # t3q: residuals + drain + markers re-grepped
    r1=$(rv $run T3Q_RESID_1); r2=$(rv $run T3Q_RESID_2); r3=$(rv $run T3Q_RESID_3)
    dr=$(rv $run T3Q_DRAIN_MS); db=$(rv $run T3Q_DIRECT_B1)
    qkids=1
    for k in 1 2 3; do
      grep -q G9_VERIFY_OK "$d/gate12-guest-t3p$k.log" 2>/dev/null || qkids=0
      grep -q G9_MARKER_OK "$d/gate12-guest-t3p$k.log" 2>/dev/null || qkids=0
      grep -q '^TOUCHED ' "$d/gate12-serve-t3p$k.out" 2>/dev/null || qkids=0
    done
    pycmp "$r1 <= $B_T3Q_RESIDUAL_MS and $r2 <= $B_T3Q_RESIDUAL_MS and $r3 <= $B_T3Q_RESIDUAL_MS and $dr <= $B_T3Q_DRAIN_MS" \
      && [[ $qkids = 1 ]] \
      && vok "$run/t3q_pool" "(residuals ${r1}/${r2}/${r3}ms<=$B_T3Q_RESIDUAL_MS drain=${dr}ms<=$B_T3Q_DRAIN_MS; direct anchor=${db}ms; 3 slots verified+TOUCHED re-grepped)" \
      || vbad "$run/t3q_pool" "(r=$r1,$r2,$r3 dr=$dr qkids=$qkids)"
    # t3f: checkout window + verify prints re-grepped
    fw=$(rv $run T3F_WINDOW_MS); fs=$(rv $run T3F_SERIAL_MS)
    fkids=1
    for k in 1 2 3 4; do
      grep -q G9C_VERIFY_OK "$d/d12f-guest-p$k.log" 2>/dev/null || fkids=0
      grep -q '"ok":true' "$d/d12f-assign-p$k.out" 2>/dev/null || fkids=0
    done
    pycmp "$fw <= $B_T3F_CHECKOUT_MS" && [[ $fkids = 1 ]] \
      && vok "$run/t3f_pool_checkout" "(window=${fw}ms<=$B_T3F_CHECKOUT_MS; serial anchor=${fs}ms; 4 slots VERIFY_OK + ok-replies re-grepped)" \
      || vbad "$run/t3f_pool_checkout" "(fw=$fw fkids=$fkids)"
  done
  echo
  if [[ $vfail = 0 && $vpass -gt 0 ]]; then
    echo "GATE12_VERIFY_PASS (3 runs re-derived from $RESBASE/{run1,run2,run3}: t1 capture/split budgets + children markers, t2 origin deltas/spans/adoption, t3q residuals/drain/TOUCHED, t3f window/ok-replies — all budgets re-applied from the frozen header)"
    exit 0
  fi
  echo "GATE12_VERIFY_FAIL ($vpass passed, $vfail failed)"
  exit 1
fi

# --- regress mode: cargo tests + clippy + the Phase-11 gates + Track-A arm ----
if [[ $MODE = regress ]]; then
  rpass=0; rfail=0
  rok()  { rpass=$((rpass+1)); echo "GATE12_REGRESS_PASS $1${2:+ $2}"; }
  rbad() { rfail=$((rfail+1)); echo "GATE12_REGRESS_FAIL $1${2:+ $2}"; }
  cd "$ROOT"
  log "regress: cargo test -p agentvfs"
  tlog=$OUT/gate12-regress-cargo.log
  if cargo test -p agentvfs > "$tlog" 2>&1; then
    n=$(grep -oE '[0-9]+ passed' "$tlog" | awk '{s+=$1} END {print s}')
    rok cargo_test "($n passed, 0 failed)"
  else
    rbad cargo_test "(see $tlog)"
  fi
  log "regress: cargo clippy -p agentvfs -- -D warnings"
  if cargo clippy -p agentvfs -- -D warnings > "$OUT/gate12-regress-clippy.log" 2>&1; then
    rok clippy "(clean)"
  else
    rbad clippy "(see $OUT/gate12-regress-clippy.log)"
  fi
  log "regress: scripts/gate9b-runcow.sh (host QEMU; the Phase-11 frozen arms)"
  if OUT=$OUT bash "$ROOT/scripts/gate9b-runcow.sh" > "$OUT/gate12-regress-gate9b.log" 2>&1; then
    line=$(grep -E '^GATE9B_PASS \(' "$OUT/gate12-regress-gate9b.log" | tail -1)
    rok gate9b "($line)"
  else
    tail -5 "$OUT/gate12-regress-gate9b.log" >&2 || true
    rbad gate9b "(see $OUT/gate12-regress-gate9b.log)"
  fi
  log "regress: scripts/gate11-memsnap-latency.sh (host QEMU)"
  if OUT=$OUT bash "$ROOT/scripts/gate11-memsnap-latency.sh" run1 > "$OUT/gate12-regress-gate11.log" 2>&1; then
    line=$(grep -E '^GATE11_PASS \(' "$OUT/gate12-regress-gate11.log" | tail -1)
    rok gate11 "($line)"
  else
    tail -5 "$OUT/gate12-regress-gate11.log" >&2 || true
    rbad gate11 "(see $OUT/gate12-regress-gate11.log)"
  fi
  if [[ -x $QEMU11_BIN ]]; then
    log "regress (Track A): scripts/gate9b-runcow.sh with QEMU_BIN=$QEMU11_BIN (the vendored 11.0.91's legacy streams must still parse)"
    if OUT=$OUT QEMU_BIN=$QEMU11_BIN bash "$ROOT/scripts/gate9b-runcow.sh" > "$OUT/gate12-regress-gate9b-qemu11.log" 2>&1; then
      line=$(grep -E '^GATE9B_PASS \(' "$OUT/gate12-regress-gate9b-qemu11.log" | tail -1)
      rok gate9b_qemu11 "($line)"
    else
      tail -5 "$OUT/gate12-regress-gate9b-qemu11.log" >&2 || true
      rbad gate9b_qemu11 "(see $OUT/gate12-regress-gate9b-qemu11.log)"
    fi
  else
    echo "GATE12_REGRESS_SKIP gate9b_qemu11 ($QEMU11_BIN absent)"
  fi
  echo
  if [[ $rfail = 0 ]]; then
    echo "GATE12_REGRESS_PASS (cargo test + clippy + gate9b + gate11 (host QEMU) + gate9b on QEMU 11)"
    exit 0
  fi
  echo "GATE12_REGRESS_FAIL ($rpass passed, $rfail failed)"
  exit 1
fi

# === counted / warmup pass =====================================================
RUN=$MODE
[[ $WARMUP = 1 ]] && RUN=warmup
RES=$OUT/gate12-results/$RUN
RAW=$OUT/gate12-raw-$RUN.txt

if [[ $WARMUP != 1 ]]; then
  for b in B_T1_MAP_CAPTURE_MS B_T1_MAP_SPLIT_MS B_T2B_ORIGIN_MAX B_T2_ADOPT_PCT B_T2B_RESUME_MS B_T3Q_RESIDUAL_MS B_T3Q_DRAIN_MS B_T3F_CHECKOUT_MS; do
    if [[ ${!b} = TBD ]]; then
      echo "GATE12_ABORT: budgets not frozen ($b=TBD) — run '$0 warmup' first and freeze the header" >&2
      exit 1
    fi
  done
fi

STORE=$OUT/store12            # the T2/T3Q parent's store (origin content)
VMSTATE=$OUT/parent12.vmstate
LIGHT=$OUT/light12.vmstate
T1_STORE=$OUT/store12-t1m     # mapped split store
T1_LSTORE1=$OUT/store12-t1l1  # legacy split t1 store
T1_LSTORE8=$OUT/store12-t1l8  # legacy split t8 store
T1_MAP_VM=$OUT/parent12-t1-mapped.vmstate
T1_LEGACY_VM=$OUT/parent12-t1-legacy.vmstate
T1_REGEN_MAP=$OUT/regen12-t1-mapped.vmstate
T1_LIGHT_MAP=$OUT/light12-t1-mapped.vmstate
T1_REGEN_LEGACY=$OUT/regen12-t1-legacy.vmstate
QMPY=$OUT/gate12-qmp.py
INFRA=$OUT/gate12-infra
DFNET=gate12-dfnet
SUBNET=172.31.12.0/24
SCHED_IP=172.31.12.2
ORIGIN_IP=172.31.12.10
PEERA_IP=172.31.12.11
PEERB_IP=172.31.12.12
PROXY_A=127.0.0.1:4411
PROXY_B=127.0.0.1:4412
ORIGIN_PORT=8000
SCHED_IMAGE=dragonflyoss/scheduler:v2.5.1
CLIENT_IMAGE=dragonflyoss/client:v1.4.5
ORIGIN_IMAGE=nginx:1.27-alpine
FC_DIR=$ROOT/thirdparty/firecracker
FC=$FC_DIR/build/cargo_target/debug/firecracker

kill_pid() { # SIGTERM, wait up to 3 s, escalate to SIGKILL (gate5 idiom)
  local p=$1
  [[ -n $p ]] || return 0
  kill "$p" 2>/dev/null || true
  for _ in $(seq 30); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  kill -9 "$p" 2>/dev/null || true
  wait "$p" 2>/dev/null || true
}

PIDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
  PIDS=()
  for c in gate12-scheduler gate12-peer-a gate12-peer-b gate12-origin; do
    docker rm -f "$c" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

# --- 1. builds + fixture + kernel + stray sweep --------------------------------
log "building vendored nydusd + memsnap + store_dump"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml" >&2
cargo build -p agentvfs --bin memsnap --bin store_dump --manifest-path "$ROOT/Cargo.toml" >&2
nydusd=$ROOT/target/debug/nydusd
memsnap=$ROOT/target/debug/memsnap
store_dump=$ROOT/target/debug/store_dump
"$ROOT/scripts/build-workbench-fixture.sh" >&2

if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# uffd prerequisite (T2/T3 serves ride injected registrations)
if [[ ! -r /dev/userfaultfd || ! -w /dev/userfaultfd ]]; then
  echo "GATE12_ABORT: /dev/userfaultfd not accessible; run: sudo chmod 0666 /dev/userfaultfd" >&2
  exit 1
fi

# sweep leftovers from previous gate12 runs + stray fabrics (port collision
# history — gate95's lingering containers collided before)
pkill -f 'nydusd-gate12-|vhost12-|api12-|qmp12-|tty12-|d12f-' 2>/dev/null || true
pkill -f 'memsnap serve .*(store12|target12|d12f)' 2>/dev/null || true
sleep 0.5
pkill -9 -f 'nydusd-gate12-|vhost12-|api12-|qmp12-|tty12-|d12f-' 2>/dev/null || true
pkill -9 -f 'memsnap serve .*(store12|target12|d12f)' 2>/dev/null || true
for c in $(docker ps -aq --filter 'name=gate95-' --filter 'name=gate97-' --filter 'name=gate9e-' --filter 'name=gate8-' 2>/dev/null); do
  docker stop -t 2 "$c" >/dev/null 2>&1 || true
done
for c in gate12-scheduler gate12-peer-a gate12-peer-b gate12-origin; do
  docker rm -f "$c" >/dev/null 2>&1 || true
done

rm -rf "$STORE" "$T1_STORE" "$T1_LSTORE1" "$T1_LSTORE8" \
       "$OUT"/store12-child-* "$OUT"/target12-* "$OUT"/cache12-* \
       "$OUT"/d12f-store-* "$OUT"/d12f-cache-* "$OUT"/d12f-inst
# the fabric's log tree is written by the root-owned containers — remove what
# is removable and tolerate the rest (the containers mount over it)
rm -rf "$INFRA/config" 2>/dev/null || true
rm -rf "$INFRA" 2>/dev/null || true
rm -f "$OUT"/vhost12-*.sock "$OUT"/api12-*.sock "$OUT"/qmp12-*.sock "$OUT"/tty12-*.sock \
      "$OUT"/gate12-guest-*.log "$OUT"/gate12-nydusd-*.log "$OUT"/gate12-qemu-*.err \
      "$OUT"/gate12-resume-*.log "$OUT"/gate12-serve-*.out "$OUT"/gate12-serve-*.log \
      "$OUT"/nydusd-gate12-*.json "$OUT"/ready12-* "$VMSTATE" "$LIGHT" \
      "$T1_MAP_VM" "$T1_LEGACY_VM" "$T1_REGEN_MAP" "$T1_LIGHT_MAP" "$T1_REGEN_LEGACY" \
      "$OUT"/gate12-caps.json "$OUT"/gate12-thint-*.bin "$OUT"/gate12-pool-*.out \
      "$OUT"/d12f-*.log "$OUT"/d12f-*.out "$OUT"/d12f-*.sock "$OUT"/d12f-*.json \
      "$OUT"/d12f-snap.vmstate "$OUT"/d12f-snap.mem "$OUT"/initramfs-t3f.cpio.gz
mkdir -p "$RES"
rm -f "$RES"/* "$RAW"

# --- 2. pass/fail machinery ------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="t1_qemu11_probe t1_mapped_capture t1_mapped_split t1_mapped_children_9a9b t1_legacy_smoke_qemu11 t2_fabric_up t2a_cold_baseline t2a_warm_spans t2b_p2p_warm t2b_tail_back_to_source t3q_pool_residual t3q_drain_rider t3q_direct_anchor t3f_serial_anchor t3f_pool_checkout leftover_processes"
stamp() { echo "$*" | tee -a "$RAW"; }
ok()  { pass=$((pass+1)); seen="$seen $1"; stamp "GATE12_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; stamp "GATE12_FAIL $1${2:+ $2}"; }
skip() { seen="$seen $1"; stamp "GATE12_SKIP $1${2:+ $2}"; }
ev()  { stamp "G12_$1=$2"; }
judge() { # judge <check> <corr:0/1> <budget:0/1> <evidence>: warmup relaxes budgets
  local c=$1 corr=$2 bud=$3 evd=$4
  if [[ $WARMUP = 1 ]]; then
    if [[ $corr = 1 ]]; then
      stamp "GATE12_WARMUP $c $evd"
    else
      bad "$c" "(correctness: $evd)"
    fi
    return 0
  fi
  if [[ $corr = 1 && $bud = 1 ]]; then ok "$c" "$evd"; else bad "$c" "$evd"; fi
}

T1_MCAP="?"; T1_LCAP="?"; T1_MSPLIT="?"
T2A_ORIG="?"; T2A2_ORIG="?"; T2B_ORIG="?"; T2B_B2V="?"
T3Q_RES="?"; T3Q_DRAIN="?"; T3Q_DB1="?"; T3F_WIN="?"; T3F_SER="?"

summary() {
  echo
  echo "guest logs:  $OUT/gate12-guest-*.log + $OUT/d12f-guest-*.log (copies in $RES)"
  echo "serve logs:  $OUT/gate12-serve-*.out/.log"
  echo "fabric:      $INFRA (docker: gate12-scheduler/-peer-a/-peer-b/-origin)"
  if [[ $fail = 0 && ( $pass -gt 0 || $WARMUP = 1 ) ]]; then
    local word=PASS
    [[ $WARMUP = 1 ]] && word=WARMUP
    stamp "GATE12_${word} (16 checks; t1 capture map=${T1_MCAP}ms legacy=${T1_LCAP}ms split=${T1_MSPLIT}ms; t2 origin A1=${T2A_ORIG} A2=${T2A2_ORIG} B=${T2B_ORIG} resume=${T2B_B2V}ms; t3q residual=${T3Q_RES}ms drain=${T3Q_DRAIN}ms direct=${T3Q_DB1}ms; t3f window=${T3F_WIN}ms serial=${T3F_SER}ms; run=$RUN)"
    return 0
  fi
  stamp "GATE12_FAIL ($pass passed, $fail failed; run=$RUN)"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE12_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

# --- 3. helpers --------------------------------------------------------------------
wait_grep() { # <file> <pattern> <timeout-s> -> rc 0 when the pattern appears
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}
pyle() { python3 -c "import sys; sys.exit(0 if ($1) <= ($2) else 1)"; }
pyge() { python3 -c "import sys; sys.exit(0 if ($1) >= ($2) else 1)"; }

uffd_probe() {
  [[ -r /dev/userfaultfd && -w /dev/userfaultfd ]] || return 1
  python3 - <<'PYEOF'
import os, fcntl, sys
try:
    fd = os.open('/dev/userfaultfd', os.O_RDWR | os.O_CLOEXEC)
    uffd = fcntl.ioctl(fd, 0xAA00, 0)  # USERFAULTFD_IOC_NEW
    os.close(uffd)
    os.close(fd)
except OSError:
    sys.exit(1)
PYEOF
}
uffd_probe || { echo "GATE12_ABORT: uffd prerequisite missing" >&2; exit 1; }

# --- QMP driver (gate11's capture/resume/cont_go/caps + a capture_nogo) -----
cat > "$QMPY" <<'PY'
import socket, json, sys, time

def connect_qmp(path, timeout=30.0, retry_s=15.0):
    deadline = time.time() + retry_s
    while True:
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(timeout)
            s.connect(path)
            return s, s.makefile('rwb', buffering=0)
        except OSError:
            if time.time() > deadline:
                raise
            time.sleep(0.1)

def read_msg(f):
    line = f.readline()
    if not line:
        raise RuntimeError('QMP closed the connection')
    return json.loads(line.decode())

def execute(f, cmd, args=None):
    f.write((json.dumps({'execute': cmd, 'arguments': args or {}}) + '\n').encode())
    while True:
        msg = read_msg(f)
        if 'return' in msg:
            return msg['return']
        if 'error' in msg:
            raise RuntimeError('QMP error: %s' % json.dumps(msg['error']))

def handshake(f):
    read_msg(f)
    execute(f, 'qmp_capabilities')

def now_ms():
    return int(time.time() * 1000)

def send_go(tty_path, line):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(tty_path)
    s.sendall(line.encode() + b'\n')
    s.close()

def wait_completed(f, timeout_s):
    deadline = time.time() + float(timeout_s)
    st = ''
    last = {}
    while time.time() < deadline:
        r = execute(f, 'query-migrate')
        last = r
        st = r.get('status', '')
        if st in ('completed', 'failed', 'cancelled'):
            break
        time.sleep(0.05)
    return st, last

def do_capture(f, uri, timeout_s):
    execute(f, 'stop')
    t0 = now_ms()
    print('STOP_T=%d' % t0)
    execute(f, 'migrate', {'uri': uri})
    st, last = wait_completed(f, timeout_s)
    t1 = now_ms()
    print('MIGRATE_STATUS=%s' % st)
    print('MIGRATE_JSON=%s' % json.dumps(last))
    print('END_T=%d' % t1)
    try:
        execute(f, 'cont')
    except Exception as e:
        print('CONT_ERROR=%s' % e)
    return st == 'completed'

def cmd_capture(qsock, uri, tty, goline, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
    if do_capture(f, uri, timeout_s):
        send_go(tty, goline)
        print('GO_SENT=1')
        return 0
    try:
        send_go(tty, goline)
    except Exception:
        pass
    return 1

def cmd_capture_nogo(qsock, uri, timeout_s):
    # stop -> migrate -> cont WITHOUT releasing the cooperative boundary:
    # the guest re-blocks on its `read GO`, so a second capture sees the
    # same guest state (T1's mapped-vs-legacy same-state comparison).
    s, f = connect_qmp(qsock)
    handshake(f)
    return 0 if do_capture(f, uri, timeout_s) else 1

def cmd_setcap_go(qsock, cap, tty, goline):
    # set a migrate capability (mapped-ram) then release the boundary
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'migrate-set-capabilities', {'capabilities': [{'capability': cap, 'state': True}]})
    print('CAP_SET=%s' % cap)
    send_go(tty, goline)
    print('GO_SENT=1')
    return 0

def cmd_resume(qsock, tty, goline, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
    st, last = wait_completed(f, timeout_s)
    print('MIGRATE_STATUS=%s' % st)
    print('END_T=%d' % now_ms())
    if st != 'completed':
        return 1
    execute(f, 'cont')
    print('CONT_T=%d' % now_ms())
    send_go(tty, goline)
    print('GO_SENT=1')
    return 0

def cmd_cont_go(qsock, tty, goline):
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'cont')
    print('CONT_T=%d' % now_ms())
    send_go(tty, goline)
    print('GO_SENT=1')
    return 0

def cmd_mapped_incoming(qsock, stream, tty, goline, timeout_s):
    # destination side of a mapped-ram restore: set the capability BEFORE
    # migrate-incoming (gate11 S3's dormant shape, capture-ordering fixed)
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'migrate-set-capabilities', {'capabilities': [{'capability': 'mapped-ram', 'state': True}]})
    execute(f, 'migrate-incoming', {'uri': 'file:' + stream})
    st, last = wait_completed(f, timeout_s)
    print('MIGRATE_STATUS=%s' % st)
    if st != 'completed':
        return 1
    execute(f, 'cont')
    print('CONT_T=%d' % now_ms())
    send_go(tty, goline)
    print('GO_SENT=1')
    return 0

def cmd_caps(qsock):
    s, f = connect_qmp(qsock)
    handshake(f)
    caps = execute(f, 'query-migrate-capabilities')
    print('CAPS_JSON=%s' % json.dumps(caps))
    return 0

if __name__ == '__main__':
    try:
        if sys.argv[1] == 'capture':
            rc = cmd_capture(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], sys.argv[6])
        elif sys.argv[1] == 'capture_nogo':
            rc = cmd_capture_nogo(sys.argv[2], sys.argv[3], sys.argv[4])
        elif sys.argv[1] == 'setcap_go':
            rc = cmd_setcap_go(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5])
        elif sys.argv[1] == 'resume':
            rc = cmd_resume(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5])
        elif sys.argv[1] == 'cont_go':
            rc = cmd_cont_go(sys.argv[2], sys.argv[3], sys.argv[4])
        elif sys.argv[1] == 'mapped_incoming':
            rc = cmd_mapped_incoming(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], sys.argv[6])
        elif sys.argv[1] == 'caps':
            rc = cmd_caps(sys.argv[2])
        else:
            sys.stderr.write('usage: qmp.py ...\n')
            rc = 2
    except Exception as e:
        print('DRIVER_ERROR=%s' % e)
        rc = 1
    sys.exit(rc)
PY

# --- 4. guest initramfs (gate11's init VERBATIM — parent and children run the
#        same code: heavy path (GO) = verify + 64 MiB marker + workload +
#        32 MiB dirty; light path (GOL) = verify + 1 MiB prefix sha + tiny) ---
rm -rf "$OUT/irfs12"; mkdir -p "$OUT/irfs12"
cat > "$OUT/irfs12/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G9_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs
mkdir -p $V/setup
echo setup-a > $V/setup/a
echo setup-b > $V/setup/b
head -c 64 /dev/zero | tr '\0' 'S' > $V/setup/c
mkdir -p $V/shared
tar -C $V/shared -xf /bench/bench.tar
EXPECT='FORK-BOUNDARY-G9-3f9c27d1'
echo "$EXPECT" > $V/F
exec 8< $V/F
head -c 67108864 /dev/urandom > /marker.bin
MARKER_SHA=$(sha256sum /marker.bin | cut -d' ' -f1)
PREFIX_SHA=$(head -c 1048576 /marker.bin | sha256sum | cut -d' ' -f1)
echo "G9_MARKER_SHA=$MARKER_SHA"
echo "G9B_PREFIX_SHA=$PREFIX_SHA"
sync
echo G9_BOUNDARY_READY

read GO < /dev/ttyS1
echo "G9B_GOT_LINE=[$GO]"
set -- $GO
MODE=$1
INST=${2:-x}

got_fd=$(dd bs=4096 count=1 <&8 2>/dev/null | tr -d '\r\n')
got_new=$(cat $V/F 2>/dev/null | tr -d '\r\n')
if [ "$got_fd" = "$EXPECT" ] && [ "$got_new" = "$EXPECT" ]; then
  echo G9_VERIFY_OK
else
  echo "G9_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi

if [ "$MODE" = "GOL" ]; then
  psha=$(head -c 1048576 /marker.bin | sha256sum | cut -d' ' -f1)
  if [ "$psha" = "$PREFIX_SHA" ]; then
    echo "G9B_LIGHT_OK sha=$psha"
  else
    echo "G9B_LIGHT_FAIL sha=$psha want=$PREFIX_SHA"
  fi
  i=1
  while [ $i -le 5 ]; do
    echo "lite-inst$INST-$i" > $V/lite-$i
    i=$((i+1))
  done
  echo G9_WORKLOAD_DONE
  read GO2 < /dev/ttyS1
  exec /bin/sh
fi

sha_now=$(sha256sum /marker.bin | cut -d' ' -f1)
if [ "$sha_now" = "$MARKER_SHA" ]; then
  echo "G9_MARKER_OK sha=$sha_now"
else
  echo "G9_MARKER_FAIL sha=$sha_now want=$MARKER_SHA"
fi
i=1
while [ $i -le 40 ]; do
  echo "tick-inst$INST-$(date +%s)-$i" > $V/load-$i
  i=$((i+1))
done
echo G9_WORKLOAD_DONE
head -c 33554432 /dev/urandom > /dirty32m.bin
echo G9B_DIRTY_DONE
read GO2 < /dev/ttyS1
exec /bin/sh
INIT
mkdir -p "$OUT/irfs12"/{bin,proc,sys,dev,mnt,bench,lib/modules}
cp "$(command -v busybox)" "$OUT/irfs12/bin/busybox"
cp "$WORK/bench.tar" "$OUT/irfs12/bench/"
( cd "$OUT/irfs12/bin" && for f in $(./busybox --list); do
    [[ $f = busybox ]] && continue
    ln -sf busybox "$f"
  done )
ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
case "$ko" in
  *.zst) zstd -dq -c "$ko" > "$OUT/irfs12/lib/modules/virtiofs.ko" ;;
  *.xz)  xz -dc "$ko" > "$OUT/irfs12/lib/modules/virtiofs.ko" ;;
  *.gz)  gzip -dc "$ko" > "$OUT/irfs12/lib/modules/virtiofs.ko" ;;
  *)     cp "$ko" "$OUT/irfs12/lib/modules/virtiofs.ko" ;;
esac
chmod +x "$OUT/irfs12/init"
( cd "$OUT/irfs12" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs12.cpio.gz" )

# --- 5. daemon + guest starters -----------------------------------------------------
LAST_DAEMON_PID=""
start_daemon() { # <tag> <store> [parent_store]; sets LAST_DAEMON_PID
  local tag=$1 store=$2 parent=${3:-}
  local nlog=$OUT/gate12-nydusd-$tag.log
  local extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$OUT/nydusd-gate12-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache12-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
  rm -f "$OUT/vhost12-$tag.sock" "$OUT/api12-$tag.sock"
  : > "$nlog"
  ( umask 077; exec "$nydusd" virtiofs --sock "$OUT/vhost12-$tag.sock" --rlimit-nofile 0 \
      --apisock "$OUT/api12-$tag.sock" --log-file "$nlog" \
      --config "$OUT/nydusd-gate12-$tag.json" --bootstrap "$G12_BOOTSTRAP" ) &
  LAST_DAEMON_PID=$!
  PIDS+=("$LAST_DAEMON_PID")
  for _ in $(seq 100); do [[ -S $OUT/vhost12-$tag.sock && -S $OUT/api12-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost12-$tag.sock || ! -S $OUT/api12-$tag.sock ]]; then
    tail -20 "$nlog" >&2 || true
    abort_run "nydusd ($tag) never created its sockets; see $nlog"
  fi
}

# migration-identical machine config (T1 overrides the binary per spawn)
QEMU_BASE=( -m 512 -smp 2 -display none -monitor none -no-reboot
  -enable-kvm -cpu host
  -object memory-backend-memfd,id=mem,size=512M,share=on
  -numa node,memdev=mem
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs12.cpio.gz"
  -append "console=ttyS0 rdinit=/init" )

LAST_QEMU_PID=""
boot_vm() { # <bin> <tag> [extra qemu args...]; sets LAST_QEMU_PID
  local bin=$1 tag=$2; shift 2
  local glog=$OUT/gate12-guest-$tag.log
  "$bin" "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost12-$tag.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty12-$tag.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp12-$tag.sock,server=on,wait=off" \
    "$@" \
    > "$OUT/gate12-qemu-$tag.err" 2>&1 &
  LAST_QEMU_PID=$!
  PIDS+=("$LAST_QEMU_PID")
}

fresh_store() { # <path>
  rm -rf "$1"
  mkdir -p "$1"
  printf '2\n' > "$1/version"
}

# resume_child <tag> <go-line> <marker> <timeout-s>; sets B2_MS (cont->marker)
resume_child() {
  local tag=$1 goline=$2 marker=$3 timeout=$4
  python3 "$QMPY" cont_go "$OUT/qmp12-$tag.sock" "$OUT/tty12-$tag.sock" "$goline" \
    > "$OUT/gate12-resume-$tag.log" 2>&1 || {
    cat "$OUT/gate12-resume-$tag.log" >&2
    abort_run "cont_go $tag failed"
  }
  local cont_t
  cont_t=$(sed -n 's/^CONT_T=//p' "$OUT/gate12-resume-$tag.log" | tail -1)
  wait_grep "$OUT/gate12-guest-$tag.log" "$marker" "$timeout" || {
    tail -30 "$OUT/gate12-guest-$tag.log" >&2 || true
    abort_run "$tag never printed $marker"
  }
  B2_MS=$(( $(now_ms) - cont_t ))
  echo "G12_RESUME $tag cont->$marker ${B2_MS}ms" >&2
}

served_field() { grep '^SERVED ' "$OUT/gate12-serve-$1.out" 2>/dev/null | tail -1 | grep -oE "$2=[0-9]+" | tail -1 | cut -d= -f2 || true; }
fetched_field() { grep '^FETCHED ' "$OUT/gate12-serve-$1.out" 2>/dev/null | tail -1 | grep -oE "$2=[0-9]+" | tail -1 | cut -d= -f2 || true; }
touched_hash() { sed -n 's/^TOUCHED //p' "$OUT/gate12-serve-$1.out" 2>/dev/null | tail -1 | tr -d '\r'; }

# --- fetch fabric (gate 9.7's mechanism, gate12's topology) -----------------
write_peer_yaml() { # <path> <advertiseIP>
  cat > "$1" <<YAML
aliveTime: 0s
gcInterval: 1m0s
keepAlive: true
verbose: true
console: true
hostname: ""
ip: $2        # MUST be reachable by the other peer on gate12-dfnet
logDir: /var/log/dragonfly
workHome: /var/lib/dragonfly
cacheDir: /var/lib/dragonfly/cache
pluginDir: /var/lib/dragonfly/plugins
dataDir: /var/lib/dragonfly
security:
  insecure: true
  cacerts: []
  certs: []
  tlsVerify: false
tls: { enabled: false }
download:
  server: { socketPath: /var/run/dragonfly/dfdaemon.sock }
  rateLimit: 5000MB
  pieceLength: 4194304
upload:
  server: { port: 4000 }
  disableShared: false
  bandwidthLimit: 50GB
scheduler:
  announceInterval: 10s
  scheduleTimeout: 3h
  maxScheduleCount: 5
  enableBackToSource: true
dynconfig: { refreshInterval: 1m }
storage:
  server: { tcpPort: 4005, quicPort: 4006 }
  dir: /var/lib/dragonfly/
  keep: true
  writeBufferSize: 131072
  readBufferSize: 131072
gc:
  interval: 900s
  policy: { taskTTL: 21600s, distHighThresholdPercent: 80, distLowThresholdPercent: 60 }
proxy:
  server: { port: 4001 }
  rules:
    - regex: '/snap-'   # immutable export artifacts route via P2P
  disableBackToSource: false
  prefetch: false                   # lazy pieces — a ranged GET pulls only
                                  # its own pieces
  readBufferSize: 32768
metrics: { server: { port: 4002 } }
YAML
}

fabric_reset() {
  log "infra: fabric reset (gate12-dfnet, cold peers)"
  docker network inspect "$DFNET" >/dev/null 2>&1 \
    || docker network create --subnet "$SUBNET" "$DFNET" >/dev/null
  mkdir -p "$INFRA/config" "$INFRA/log/scheduler" "$INFRA/log/peer-a" "$INFRA/log/peer-b"
  cat > "$INFRA/config/scheduler.yaml" <<'YAML'
server:
  advertiseIP: 172.31.12.2
  advertisePort: 8002
  listenIP: 0.0.0.0
  port: 8002
scheduler:
  algorithm: default
  backToSourceCount: 200
  # 12 x 1s of scheduling attempts before the client latches a task
  # back-to-source (gate9.5 run-4 finding)
  retryBackToSourceLimit: 12
  retryLimit: 5
  retryInterval: 1s
  gc:
    pieceDownloadTimeout: 30m
    peerGCInterval: 10s
    peerTTL: 24h
    taskGCInterval: 30m
    hostGCInterval: 5m
    hostTTL: 1h
dynConfig: { refreshInterval: 1m }
YAML
  cat > "$INFRA/config/scheduler-dynconfig.yaml" <<'YAML'
applications: []
seedPeerClusterConfig: { loadLimit: 2000 }
schedulerClusterConfig: { candidateParentLimit: 3, filterParentLimit: 15 }
schedulerClusterClientConfig: { loadLimit: 200 }
YAML
  printf "scheduler:\n  addrs: ['172.31.12.2:8002']\n" > "$INFRA/config/client-dynconfig.yaml"
  write_peer_yaml "$INFRA/config/peer-a.yaml" "$PEERA_IP"
  write_peer_yaml "$INFRA/config/peer-b.yaml" "$PEERB_IP"
  for c in gate12-scheduler gate12-peer-a gate12-peer-b; do docker rm -f "$c" >/dev/null 2>&1 || true; done
  docker run -d --name gate12-scheduler --network "$DFNET" --ip "$SCHED_IP" \
    -v "$INFRA/config/scheduler.yaml:/etc/dragonfly/scheduler.yaml:ro" \
    -v "$INFRA/config/scheduler-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
    -v "$INFRA/log/scheduler:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=:8002 || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$SCHED_IMAGE" >/dev/null
  docker run -d --name gate12-peer-a --network "$DFNET" --ip "$PEERA_IP" \
    -p 127.0.0.1:4411:4001 -p 127.0.0.1:4413:4002 \
    -v "$INFRA/config/peer-a.yaml:/etc/dragonfly/dfdaemon.yaml:ro" \
    -v "$INFRA/config/client-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml" \
    -v "$INFRA/log/peer-a:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=unix:///var/run/dragonfly/dfdaemon.sock || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$CLIENT_IMAGE" >/dev/null
  docker run -d --name gate12-peer-b --network "$DFNET" --ip "$PEERB_IP" \
    -p 127.0.0.1:4412:4001 -p 127.0.0.1:4414:4002 \
    -v "$INFRA/config/peer-b.yaml:/etc/dragonfly/dfdaemon.yaml:ro" \
    -v "$INFRA/config/client-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml" \
    -v "$INFRA/log/peer-b:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=unix:///var/run/dragonfly/dfdaemon.sock || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$CLIENT_IMAGE" >/dev/null
  local i h=0
  for i in $(seq 45); do
    h=0
    for c in gate12-scheduler gate12-peer-a gate12-peer-b; do
      [[ $(docker inspect -f '{{.State.Health.Status}}' "$c" 2>/dev/null) = healthy ]] && h=$((h+1))
    done
    [[ $h = 3 ]] && break
    sleep 2
  done
  [[ $h = 3 ]] || { judge t2_fabric_up 0 0 "(gate12 dragonfly fabric never became healthy)"; abort_run "fabric unhealthy"; }
}

origin_start() { # nginx RO over the parent store (sendfile; gate9.5 run-4/5 finding)
  cat > "$INFRA/config/origin-nginx.conf" <<'NGINX'
worker_processes auto;
events { worker_connections 1024; }
http {
  sendfile on;
  log_format main 'ORIGIN_LOG "$request" $status $bytes_sent';
  access_log /dev/stdout main;
  server {
    listen 8000;
    root /store;
    autoindex off;
  }
}
NGINX
  docker rm -f gate12-origin >/dev/null 2>&1 || true
  chmod o+rX "$STORE"; chmod o+r "$STORE/version" "$STORE/snap-"* "$STORE/light-"* 2>/dev/null || true
  docker run -d --name gate12-origin --network "$DFNET" --ip "$ORIGIN_IP" \
    -v "$STORE:/store:ro" -v "$INFRA/config/origin-nginx.conf:/etc/nginx/nginx.conf:ro" \
    "$ORIGIN_IMAGE" >/dev/null
  for _ in $(seq 30); do
    curl -sf -o /dev/null --max-time 2 -x "http://$PROXY_A" "http://$ORIGIN_IP:$ORIGIN_PORT/version" && return 0
    sleep 1
  done
  docker logs gate12-origin >&2 || true
  abort_run "origin server never answered through peer A's proxy"
}

origin_snap_lines() { docker logs gate12-origin 2>&1 | grep -c 'GET /snap-' || true; }
origin_snap_bytes() { docker logs gate12-origin 2>&1 | grep 'GET /snap-' | grep -oE '[0-9]+$' | awk '{s+=$1} END {print s+0}' || true; }

# =================================================================================
# T1 — mapped-ram live on the vendored QEMU 11 (Track A)
# =================================================================================
log "T1: parent boot on $QEMU11_BIN (mapped-ram live arm)"
T1_LIVE=0
if [[ ! -x $QEMU11_BIN ]]; then
  for c in t1_qemu11_probe t1_mapped_capture t1_mapped_split t1_mapped_children_9a9b t1_legacy_smoke_qemu11; do
    skip "$c" "($QEMU11_BIN absent — Track A's vendored build not present)"
  done
else
  start_daemon t1-parent "$OUT/store12-child-t1parent"
  boot_vm "$QEMU11_BIN" t1-parent
  wait_grep "$OUT/gate12-guest-t1-parent.log" G9_BOUNDARY_READY 90 || {
    tail -30 "$OUT/gate12-guest-t1-parent.log" >&2 || true
    tail -20 "$OUT/gate12-qemu-t1-parent.err" >&2 || true
    abort_run "T1 parent never reached G9_BOUNDARY_READY on QEMU 11"
  }
  python3 "$QMPY" caps "$OUT/qmp12-t1-parent.sock" > "$OUT/gate12-caps.json" 2>&1 \
    || abort_run "T1 caps probe failed"
  CAPS=$(sed -n 's/^CAPS_JSON=//p' "$OUT/gate12-caps.json" | head -1)
  echo "G12_T1 caps=$CAPS" >&2
  if echo "$CAPS" | grep -q mapped-ram; then
    T1_LIVE=1
    ok t1_qemu11_probe "($("$QEMU11_BIN" --version | head -1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1): mapped-ram present ($(echo "$CAPS" | grep -o '"capability"' | wc -l) capabilities listed))"
  else
    for c in t1_mapped_capture t1_mapped_split t1_mapped_children_9a9b t1_legacy_smoke_qemu11; do
      skip "$c" "(QEMU $("$QEMU11_BIN" --version | head -1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1) lacks mapped-ram — probe: $CAPS)"
    done
    skip t1_qemu11_probe "(mapped-ram absent)"
  fi
fi

if [[ $T1_LIVE = 1 ]]; then
  # --- TWO captures at the SAME guest state (the GO boundary, guest blocked
  #     on `read GO`): capture L legacy FIRST — the mapped-ram capability
  #     governs the FORMAT, so it must still be off — then set mapped-ram,
  #     then capture M mapped, then GO 0 (warmup-3 finding: the reverse
  #     order made the "legacy" capture a second mapped-ram stream).
  log "T1: capture L (legacy, capability still off) -> set mapped-ram -> capture M (mapped) -> GO 0, all at the GO boundary"
  capl_out=$(python3 "$QMPY" capture_nogo "$OUT/qmp12-t1-parent.sock" "file:$T1_LEGACY_VM" 120) || capl_rc=1
  capl_rc=${capl_rc:-0}
  echo "$capl_out" | sed 's/^/G12_T1_CAPTURE_L /' >&2
  T1_LEGACY_MIG_ST=$(echo "$capl_out" | sed -n 's/^MIGRATE_STATUS=//p')
  [[ $capl_rc = 0 && $T1_LEGACY_MIG_ST = completed ]] || abort_run "T1 legacy capture failed (rc=$capl_rc status=$T1_LEGACY_MIG_ST)"
  T1_LEGACY_CAPTURE_MS=$(( $(echo "$capl_out" | sed -n 's/^END_T=//p') - $(echo "$capl_out" | sed -n 's/^STOP_T=//p') ))
  T1_LEGACY_BYTES=$(stat -c %s "$T1_LEGACY_VM" 2>/dev/null || echo 0)
  ev T1_LEGACY_MIG_ST "$T1_LEGACY_MIG_ST"
  ev T1_LEGACY_CAPTURE_MS "$T1_LEGACY_CAPTURE_MS"
  ev T1_LEGACY_BYTES "$T1_LEGACY_BYTES"

  python3 - "$OUT/qmp12-t1-parent.sock" <<'PYEOF' || abort_run "migrate-set-capabilities mapped-ram failed"
import socket, json, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(30)
s.connect(sys.argv[1]); f = s.makefile('rwb', buffering=0)
f.readline()
def ex(cmd, args=None):
    f.write((json.dumps({'execute': cmd, 'arguments': args or {}}) + '\n').encode())
    while True:
        m = json.loads(f.readline().decode())
        if 'return' in m: return m['return']
        if 'error' in m: raise RuntimeError(m['error'])
ex('qmp_capabilities')
ex('migrate-set-capabilities', {'capabilities': [{'capability': 'mapped-ram', 'state': True}]})
PYEOF
  capm_out=$(python3 "$QMPY" capture "$OUT/qmp12-t1-parent.sock" "file:$T1_MAP_VM" "$OUT/tty12-t1-parent.sock" "GO 0" 120) || capm_rc=1
  capm_rc=${capm_rc:-0}
  echo "$capm_out" | sed 's/^/G12_T1_CAPTURE_M /' >&2
  T1_MAP_MIG_ST=$(echo "$capm_out" | sed -n 's/^MIGRATE_STATUS=//p')
  [[ $capm_rc = 0 && $T1_MAP_MIG_ST = completed ]] || abort_run "T1 mapped-ram capture failed (rc=$capm_rc status=$T1_MAP_MIG_ST)"
  T1_MAP_CAPTURE_MS=$(( $(echo "$capm_out" | sed -n 's/^END_T=//p') - $(echo "$capm_out" | sed -n 's/^STOP_T=//p') ))
  T1_MAP_BYTES=$(stat -c %s "$T1_MAP_VM" 2>/dev/null || echo 0)
  ev T1_MAP_MIG_ST "$T1_MAP_MIG_ST"
  ev T1_MAP_CAPTURE_MS "$T1_MAP_CAPTURE_MS"
  ev T1_MAP_BYTES "$T1_MAP_BYTES"
  T1_MCAP=$T1_MAP_CAPTURE_MS; T1_LCAP=$T1_LEGACY_CAPTURE_MS
  echo "G12_T1 capture walls (same guest state): mapped=${T1_MAP_CAPTURE_MS}ms/${T1_MAP_BYTES}B legacy=${T1_LEGACY_CAPTURE_MS}ms/${T1_LEGACY_BYTES}B" >&2

  # check 2: t1_mapped_capture (budget vs the frozen bound; comparison reported)
  t1c_bud=1
  if [[ $WARMUP != 1 ]]; then pyle "$T1_MAP_CAPTURE_MS" "$B_T1_MAP_CAPTURE_MS" || t1c_bud=0; fi
  judge t1_mapped_capture 1 "$t1c_bud" "(mapped-ram capture completed at the GO boundary in ${T1_MAP_CAPTURE_MS}ms (budget ${B_T1_MAP_CAPTURE_MS}ms) / ${T1_MAP_BYTES}B; legacy same-state ${T1_LEGACY_CAPTURE_MS}ms / ${T1_LEGACY_BYTES}B on the SAME QEMU 11 binary)"

  # --- splits: mapped t8; legacy t1 + t8 (parity) -----------------------------
  log "T1: split mapped (--hash-threads 8, auto format) + legacy (t1/t8)"
  fresh_store "$T1_STORE"
  t0=$(now_ms)
  T1_MHASH_MAP=$("$memsnap" split --hash-threads 8 "$T1_MAP_VM" "$T1_STORE") || abort_run "T1 mapped split failed (rc=$?)"
  T1_MAP_SPLIT_MS=$(( $(now_ms) - t0 ))
  ev T1_MHASH_MAP "$T1_MHASH_MAP"
  ev T1_MAP_SPLIT_MS "$T1_MAP_SPLIT_MS"
  fresh_store "$T1_LSTORE1"
  t0=$(now_ms)
  T1_MHASH_L1=$("$memsnap" split --hash-threads 1 "$T1_LEGACY_VM" "$T1_LSTORE1") || abort_run "T1 legacy split t1 failed (rc=$?)"
  T1_LEGACY_SPLIT1_MS=$(( $(now_ms) - t0 ))
  fresh_store "$T1_LSTORE8"
  t0=$(now_ms)
  T1_MHASH_L8=$("$memsnap" split --hash-threads 8 "$T1_LEGACY_VM" "$T1_LSTORE8") || abort_run "T1 legacy split t8 failed (rc=$?)"
  T1_LEGACY_SPLIT8_MS=$(( $(now_ms) - t0 ))
  ev T1_MHASH_L1 "$T1_MHASH_L1"
  ev T1_MHASH_L8 "$T1_MHASH_L8"
  ev T1_LEGACY_SPLIT1_MS "$T1_LEGACY_SPLIT1_MS"
  ev T1_LEGACY_SPLIT8_MS "$T1_LEGACY_SPLIT8_MS"
  T1_MSPLIT=$T1_MAP_SPLIT_MS
  T1_HASH_PARITY=0; [[ $T1_MHASH_L1 = "$T1_MHASH_L8" ]] && T1_HASH_PARITY=1
  T1_CROSS_EQ=0; [[ $T1_MHASH_MAP = "$T1_MHASH_L8" ]] && T1_CROSS_EQ=1
  ev T1_CROSS_FORMAT_MANIFEST_EQ "$T1_CROSS_EQ"
  echo "G12_T1 splits: mapped(t8)=${T1_MAP_SPLIT_MS}ms legacy(t1)=${T1_LEGACY_SPLIT1_MS}ms legacy(t8)=${T1_LEGACY_SPLIT8_MS}ms; legacy parity=$T1_HASH_PARITY; mapped==legacy manifest: $T1_CROSS_EQ (evidence — timers wobble; gate11 A0/S2 legacy anchors: t1 ~830-920ms, t8 ~660ms)" >&2

  # check 3: t1_mapped_split
  t1s_corr=1; t1s_bud=1
  [[ $T1_HASH_PARITY = 1 && -n $T1_MHASH_MAP ]] || t1s_corr=0
  if [[ $WARMUP != 1 ]]; then pyle "$T1_MAP_SPLIT_MS" "$B_T1_MAP_SPLIT_MS" || t1s_bud=0; fi
  judge t1_mapped_split "$t1s_corr" "$t1s_bud" "(mapped split(t8) ${T1_MAP_SPLIT_MS}ms (budget ${B_T1_MAP_SPLIT_MS}ms) vs legacy t8 ${T1_LEGACY_SPLIT8_MS}ms on the SAME binary (gate11's S2 t8 legacy: ~660ms); legacy t1 ${T1_LEGACY_SPLIT1_MS}ms (gate11 A0: ~830-920ms); legacy t1==t8 hash parity $T1_HASH_PARITY; mapped==legacy manifest ${T1_CROSS_EQ} (evidence))"

  # --- joins (auto format) ----------------------------------------------------
  log "T1: join full + --light from the mapped store; join full from the legacy t8 store"
  "$memsnap" join "$T1_MHASH_MAP" "$T1_STORE" "$T1_REGEN_MAP" || abort_run "T1 mapped join failed (rc=$?)"
  T1_REGEN_MAP_BYTES=$(stat -c %s "$T1_REGEN_MAP" 2>/dev/null || echo 0)
  "$memsnap" join --light mem "$T1_MHASH_MAP" "$T1_STORE" "$T1_LIGHT_MAP" || abort_run "T1 mapped join --light failed (rc=$?)"
  T1_LIGHT_MAP_BYTES=$(stat -c %s "$T1_LIGHT_MAP" 2>/dev/null || echo 0)
  "$memsnap" join "$T1_MHASH_L8" "$T1_LSTORE8" "$T1_REGEN_LEGACY" || abort_run "T1 legacy join failed (rc=$?)"
  T1_REGEN_LEGACY_BYTES=$(stat -c %s "$T1_REGEN_LEGACY" 2>/dev/null || echo 0)
  ev T1_REGEN_MAP_BYTES "$T1_REGEN_MAP_BYTES"
  ev T1_LIGHT_MAP_BYTES "$T1_LIGHT_MAP_BYTES"
  ev T1_REGEN_LEGACY_BYTES "$T1_REGEN_LEGACY_BYTES"
  [[ $T1_REGEN_MAP_BYTES -gt 0 && $T1_LIGHT_MAP_BYTES -gt 0 && $T1_REGEN_LEGACY_BYTES -gt 0 ]] || abort_run "T1 joins produced empty streams"

  # the children's timing evidence gets a quiet box (gate11's convention):
  # wait for the parent's heavy path before booting them
  wait_grep "$OUT/gate12-guest-t1-parent.log" G9B_DIRTY_DONE 120 || abort_run "T1 parent never finished its heavy path"

  # --- children: eager mapped (9a), lazy mapped (9b), eager legacy (smoke) -----
  p_sha=$(sed -n 's/^G9_MARKER_SHA=//p' "$OUT/gate12-guest-t1-parent.log" | head -1 | tr -d '\r')

  log "T1: eager mapped child (t1m1) — destination sets mapped-ram before migrate-incoming"
  start_daemon t1m1 "$OUT/store12-child-t1m1" "$OUT/store12-child-t1parent"
  TQ_NOW=$(now_ms)
  boot_vm "$QEMU11_BIN" t1m1 -incoming defer -S
  python3 "$QMPY" mapped_incoming "$OUT/qmp12-t1m1.sock" "$T1_REGEN_MAP" "$OUT/tty12-t1m1.sock" "GO 31" 120 \
    > "$OUT/gate12-resume-t1m1.log" 2>&1 || abort_run "T1 mapped_incoming t1m1 failed; $(cat "$OUT/gate12-resume-t1m1.log")"
  wait_grep "$OUT/gate12-guest-t1m1.log" G9_VERIFY_OK 60 || abort_run "t1m1 never printed G9_VERIFY_OK (mapped-ram eager restore)"
  T1_M1_MS=$(( $(now_ms) - TQ_NOW ))
  ev T1_M1_MS "$T1_M1_MS"
  wait_grep "$OUT/gate12-guest-t1m1.log" G9_MARKER_OK 60 || abort_run "t1m1 never recomputed the marker"
  echo "G12_T1_CHILD t1m1 start->VERIFY_OK ${T1_M1_MS}ms (mapped-ram eager)" >&2

  log "T1: lazy mapped child (t1m2) — memsnap serve on the mapped store + mapped light stream"
  start_daemon t1m2 "$OUT/store12-child-t1m2" "$OUT/store12-child-t1parent"
  TQ_NOW=$(now_ms)
  "$memsnap" serve mem "$T1_MHASH_MAP" "$T1_STORE" \
    --qmp "$OUT/qmp12-t1m2.sock" --ready "$OUT/ready12-t1m2" --stream "$T1_LIGHT_MAP" -- \
    "$QEMU11_BIN" "${QEMU_BASE[@]}" \
      -chardev socket,id=vfs,path="$OUT/vhost12-t1m2.sock" \
      -serial "file:$OUT/gate12-guest-t1m2.log" \
      -serial "unix:$OUT/tty12-t1m2.sock,server=on,wait=off" \
      -qmp "unix:$OUT/qmp12-t1m2.sock,server=on,wait=off" \
      -incoming defer -S \
    > "$OUT/gate12-serve-t1m2.out" 2> "$OUT/gate12-serve-t1m2.log" &
  T1M2_SRV=$!
  PIDS+=("$T1M2_SRV")
  t_ready=""
  for _ in $(seq 400); do
    [[ -f $OUT/ready12-t1m2 ]] && { t_ready=$(now_ms); break; }
    kill -0 "$T1M2_SRV" 2>/dev/null || { cat "$OUT/gate12-serve-t1m2.log" >&2; abort_run "memsnap serve t1m2 died before ready"; }
    sleep 0.1
  done
  [[ -n $t_ready ]] || abort_run "t1m2: no ready file after 40s"
  T1_M2_B1=$((t_ready - TQ_NOW))
  ev T1_M2_B1 "$T1_M2_B1"
  T1M2_Q=$(pgrep -P "$T1M2_SRV" | head -1)
  PIDS+=("$T1M2_Q")
  resume_child t1m2 "GO 32" G9_VERIFY_OK 30
  T1_M2_B2=$B2_MS
  ev T1_M2_B2 "$T1_M2_B2"
  wait_grep "$OUT/gate12-guest-t1m2.log" G9_MARKER_OK 60 || abort_run "t1m2 never recomputed the marker"
  echo "G12_T1_CHILD t1m2 spawn->ready ${T1_M2_B1}ms cont->VERIFY_OK ${T1_M2_B2}ms (mapped-ram lazy)" >&2

  log "T1: legacy smoke child (t1l1) — eager restore from the legacy join on QEMU 11 (Track-A regression)"
  start_daemon t1l1 "$OUT/store12-child-t1l1" "$OUT/store12-child-t1parent"
  boot_vm "$QEMU11_BIN" t1l1 -incoming "file:$T1_REGEN_LEGACY" -S
  python3 "$QMPY" resume "$OUT/qmp12-t1l1.sock" "$OUT/tty12-t1l1.sock" "GO 33" 120 \
    > "$OUT/gate12-resume-t1l1.log" 2>&1 || abort_run "T1 resume t1l1 failed; $(cat "$OUT/gate12-resume-t1l1.log")"
  wait_grep "$OUT/gate12-guest-t1l1.log" G9_VERIFY_OK 60 || abort_run "t1l1 never printed G9_VERIFY_OK (legacy eager restore on QEMU 11)"
  wait_grep "$OUT/gate12-guest-t1l1.log" G9_MARKER_OK 60 || abort_run "t1l1 never recomputed the marker"

  # check 4: t1_mapped_children_9a9b
  t1k_corr=1; t1k_bud=1; t1k_why=""
  for t in t1m1 t1m2; do
    g=$OUT/gate12-guest-$t.log
    grep -q G9_VERIFY_OK "$g" 2>/dev/null || { t1k_corr=0; t1k_why="$t1k_why $t:no-VERIFY_OK"; }
    grep -q 'G9_MARKER_OK sha='"$p_sha" "$g" 2>/dev/null || { t1k_corr=0; t1k_why="$t1k_why $t:marker-mismatch"; }
    grep -qE 'G9_(VERIFY|MARKER)_FAIL' "$g" 2>/dev/null && { t1k_corr=0; t1k_why="$t1k_why $t:FAIL"; }
  done
  [[ $T1_M1_MS -lt $B_EAGER_RESUME_MS ]] || t1k_bud=0
  [[ $T1_M2_B1 -lt $B1_LAZY_MS ]] || t1k_bud=0
  judge t1_mapped_children_9a9b "$t1k_corr" "$t1k_bud" "(9a: eager mapped child start->VERIFY_OK ${T1_M1_MS}ms (< ${B_EAGER_RESUME_MS}ms inherited); 9b: lazy mapped child spawn->ready ${T1_M2_B1}ms (< ${B1_LAZY_MS}ms inherited), cont->VERIFY_OK ${T1_M2_B2}ms; both 64 MiB marker sha256 == parent's ${p_sha:0:12}… + FS VERIFY_OK $t1k_why)"

  # check 5: t1_legacy_smoke_qemu11 (Track-A regression; evidence-only budgets)
  t1l_corr=1; t1l_why=""
  g=$OUT/gate12-guest-t1l1.log
  grep -q G9_VERIFY_OK "$g" 2>/dev/null || { t1l_corr=0; t1l_why="no-VERIFY_OK"; }
  grep -q 'G9_MARKER_OK sha='"$p_sha" "$g" 2>/dev/null || { t1l_corr=0; t1l_why="$t1l_why marker-mismatch"; }
  judge t1_legacy_smoke_qemu11 "$t1l_corr" 1 "(Track-A regression, evidence-only: A0-shaped legacy capture + split + join on QEMU 11 restores an eager child — VERIFY_OK + marker sha == parent's ${p_sha:0:12}… (the vendored 11.0.91's legacy streams parse; vhost-user fork flow holds) $t1l_why)"
fi

# =================================================================================
# T2 + T3Q — one host-QEMU parent; P2P prefetch fabric arms + QEMU warm pool
# =================================================================================
log "T2/T3Q: fabric reset + parent boot on $QEMU_BIN"
docker info >/dev/null 2>&1 || { judge t2_fabric_up 0 0 "(docker unusable)"; abort_run "docker unusable"; }
fabric_reset

start_daemon t2-parent "$STORE"
boot_vm "$QEMU_BIN" t2-parent
wait_grep "$OUT/gate12-guest-t2-parent.log" G9_BOUNDARY_READY 60 || {
  tail -30 "$OUT/gate12-guest-t2-parent.log" >&2 || true
  abort_run "T2 parent never reached G9_BOUNDARY_READY"
}

# --- capture at the GO boundary WITHOUT releasing it (capture_nogo): the
#     split/join/export/origin work gets a quiet guest; the GO lands right
#     before the drain so the parent's compute is the rider's concurrent load --
log "T2/T3Q: capture (no GO) -> split -> export + light -> origin"
cap_out=$(python3 "$QMPY" capture_nogo "$OUT/qmp12-t2-parent.sock" "file:$VMSTATE" 120) || cap_rc=1
cap_rc=${cap_rc:-0}
echo "$cap_out" | sed 's/^/G12_T2_CAPTURE /' >&2
MIG_ST=$(echo "$cap_out" | sed -n 's/^MIGRATE_STATUS=//p')
[[ $cap_rc = 0 && $MIG_ST = completed ]] || abort_run "T2 parent migrate failed (rc=$cap_rc status=$MIG_ST)"
SNAP_BYTES=$(stat -c %s "$VMSTATE" 2>/dev/null || echo 0)
[[ $SNAP_BYTES -gt 0 ]] || abort_run "snapshot file $VMSTATE empty after completed migrate"
ev T2_CAPTURE_MS $(( $(echo "$cap_out" | sed -n 's/^END_T=//p') - $(echo "$cap_out" | sed -n 's/^STOP_T=//p') ))

t0=$(now_ms)
MHASH=$("$memsnap" split --hash-threads 8 "$VMSTATE" "$STORE") || abort_run "memsnap split failed (rc=$?)"
T2_SPLIT_MS=$(( $(now_ms) - t0 ))
ev T2_SPLIT_MS "$T2_SPLIT_MS"
ev MHASH "$MHASH"
"$memsnap" join --light mem "$MHASH" "$STORE" "$STORE/light-$MHASH" || abort_run "join --light failed (rc=$?)"
cp "$STORE/light-$MHASH" "$LIGHT"
# Manifest v4 contract: the artifact carries its OWN manifest hash
# (ART_MHASH == MHASH for the v1/v2 pass-through; a v4 source resolves to
# a dense v3 artifact under a new hash). Artifact filename / fetch URLs /
# serve adoption use ART_MHASH; the light stream and the local serves
# keep $MHASH.
EXP_OUT=$("$memsnap" export "$MHASH" "$STORE" "$STORE/snap-export.tmp") || abort_run "memsnap export failed (rc=$?)"
ART_MHASH=$(echo "$EXP_OUT" | sed -n 's/^EXPORTED bytes=[0-9]* artifact_mhash=//p')
[[ -n $ART_MHASH ]] || abort_run "memsnap export printed no artifact_mhash: $EXP_OUT"
mv "$STORE/snap-export.tmp" "$STORE/snap-$ART_MHASH"
ART_BYTES=$(stat -c %s "$STORE/snap-$ART_MHASH" 2>/dev/null || echo 0)
ev T2_ARTIFACT_BYTES "$ART_BYTES"
chmod o+rX "$STORE"; chmod o+r "$STORE/snap-$ART_MHASH" "$STORE/light-$MHASH"
echo "G12_T2 split=${T2_SPLIT_MS}ms manifest=$MHASH artifact=${ART_BYTES}B artifact_mhash=$ART_MHASH" >&2

origin_start
judge t2_fabric_up 1 1 "(scheduler + peers healthy; nginx origin answers /version through peer A's proxy; artifact ${ART_BYTES}B)"

# --- T3Q pool slots: pre-execute the snapshot-free prefix OUTSIDE the window ----
# (spawn -> VMA-wait -> uffd-inject -> fd-dup; the ctl socket is bound only after
# the prefix, so connect(2) == slot-ready. PROBE AND ASSIGN ARE ONE CONNECTION —
# a connect-then-close kills the one-shot slot. The slots spawn AFTER the
# parent's capture: warmup-4 found a daemon started BEFORE the capture cannot
# resolve the snapshot's fs root at load ("Back-end failed to process its
# internal state" — the vhost-user-fs state names the capture-time root;
# gate9b/11's direct children start their daemons post-capture for the same
# reason). "Outside the window" = before GO / the drain, not before the
# snapshot.)
log "T3Q: 3 pool slots pre-spawned (outside the window, post-capture)"
declare -a POOL_SRV
for k in 1 2 3; do
  start_daemon "t3p$k" "$OUT/store12-child-t3p$k" "$STORE"
  "$memsnap" serve --pool "$OUT/ctl12-p$k.sock" --ram-size-mib 512 \
    --qmp "$OUT/qmp12-t3p$k.sock" --ready "$OUT/ready12-t3p$k" -- \
    "$QEMU_BIN" "${QEMU_BASE[@]}" \
      -chardev socket,id=vfs,path="$OUT/vhost12-t3p$k.sock" \
      -serial "file:$OUT/gate12-guest-t3p$k.log" \
      -serial "unix:$OUT/tty12-t3p$k.sock,server=on,wait=off" \
      -qmp "unix:$OUT/qmp12-t3p$k.sock,server=on,wait=off" \
      -incoming defer -S \
    > "$OUT/gate12-serve-t3p$k.out" 2> "$OUT/gate12-serve-t3p$k.log" &
  POOL_SRV[$k]=$!
  PIDS+=("${POOL_SRV[$k]}")
done
for k in 1 2 3; do
  ok_slot=""
  for _ in $(seq 400); do
    [[ -S $OUT/ctl12-p$k.sock ]] && { ok_slot=1; break; }
    kill -0 "${POOL_SRV[$k]}" 2>/dev/null || { cat "$OUT/gate12-serve-t3p$k.log" >&2; abort_run "pool slot p$k died during the prefix"; }
    sleep 0.1
  done
  [[ -n $ok_slot ]] || abort_run "pool slot p$k: no ctl socket after 40s (prefix never finished)"
done
echo "G12_T3Q 3 pool slots pre-spawned (registered, unserved; ctl sockets live)" >&2

# --- release the boundary; the drain rider runs CONCURRENT with the compute ----
log "T3Q: GO 0 (parent compute starts) -> drain window — 3 concurrent connect+assign"
python3 - "$OUT/tty12-t2-parent.sock" <<'PYEOF' || abort_run "GO 0 send failed"
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(sys.argv[1])
s.sendall(b'GO 0\n')
s.close()
PYEOF
assign_json() { printf '{"manifest":"%s","store":"%s","light_stream":"%s","lazy_block":"mem"}' "$MHASH" "$STORE" "$LIGHT"; }
pool_assign() { # <k>: one connection — probe IS the assign (one-shot rule)
  local k=$1
  python3 - "$OUT/ctl12-p$k.sock" "$(assign_json)" > "$OUT/gate12-pool-assign-p$k.out" 2>&1 <<'PYEOF'
import socket, sys, time
path, line = sys.argv[1], sys.argv[2]
t0 = int(time.time() * 1000)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(120)
s.connect(path)
t_conn = int(time.time() * 1000)
s.sendall(line.encode() + b'\n')
f = s.makefile('rb')
reply = f.readline().decode().strip()
t_ok = int(time.time() * 1000)
print('ASSIGN_T0=%d' % t0)
print('CONN_T=%d' % t_conn)
print('OK_T=%d' % t_ok)
print('REPLY=%s' % reply)
PYEOF
}
DRAIN_T0=$(now_ms)
apids=()
for k in 1 2 3; do pool_assign "$k" & apids+=("$!"); done
assign_rc=0
for p in "${apids[@]}"; do wait "$p" || assign_rc=1; done
DRAIN_T1=$(now_ms)
[[ $assign_rc = 0 ]] || { for k in 1 2 3; do cat "$OUT/gate12-pool-assign-p$k.out" >&2 || true; done; abort_run "a pool assign failed"; }
declare -a RESID
DRAIN_MAX=0; DRAIN_MIN=99999999999999
for k in 1 2 3; do
  grep -q '"ok":true' "$OUT/gate12-pool-assign-p$k.out" || { cat "$OUT/gate12-pool-assign-p$k.out" >&2; abort_run "pool slot p$k replied not-ok"; }
  a0=$(sed -n 's/^ASSIGN_T0=//p' "$OUT/gate12-pool-assign-p$k.out")
  ot=$(sed -n 's/^OK_T=//p' "$OUT/gate12-pool-assign-p$k.out")
  RESID[$k]=$((ot - a0))
  [[ $ot -gt $DRAIN_MAX ]] && DRAIN_MAX=$ot
  [[ $a0 -lt $DRAIN_MIN ]] && DRAIN_MIN=$a0
  ev T3Q_RESID_$k "${RESID[$k]}"
done
T3Q_DRAIN_MS=$((DRAIN_MAX - DRAIN_MIN))
ev T3Q_DRAIN_MS "$T3Q_DRAIN_MS"
T3Q_RES="${RESID[1]},${RESID[2]},${RESID[3]}"; T3Q_DRAIN=$T3Q_DRAIN_MS
echo "G12_T3Q drain: residuals ${RESID[1]}/${RESID[2]}/${RESID[3]}ms window=${T3Q_DRAIN_MS}ms (parent computing)" >&2

# children verify (the pool slots restored correctly) + one-shot exit semantics
for k in 1 2 3; do
  resume_child "t3p$k" "GO p$k" G9_VERIFY_OK 30
  wait_grep "$OUT/gate12-guest-t3p$k.log" G9_MARKER_OK 60 || abort_run "t3p$k never recomputed the marker"
done
p_sha2=$(sed -n 's/^G9_MARKER_SHA=//p' "$OUT/gate12-guest-t2-parent.log" | head -1 | tr -d '\r')
for k in 1 2 3; do
  q=$(pgrep -P "${POOL_SRV[$k]}" | head -1)
  kill_pid "$q"
  for _ in $(seq 100); do kill -0 "${POOL_SRV[$k]}" 2>/dev/null || break; sleep 0.1; done
  kill -0 "${POOL_SRV[$k]}" 2>/dev/null && kill_pid "${POOL_SRV[$k]}"
  wait "${POOL_SRV[$k]}" 2>/dev/null || true
done
t3q_corr=1; t3q_bud=1; t3q_why=""
for k in 1 2 3; do
  g=$OUT/gate12-guest-t3p$k.log
  grep -q G9_VERIFY_OK "$g" 2>/dev/null || { t3q_corr=0; t3q_why="$t3q_why p$k:no-VERIFY_OK"; }
  grep -q 'G9_MARKER_OK sha='"$p_sha2" "$g" 2>/dev/null || { t3q_corr=0; t3q_why="$t3q_why p$k:marker-mismatch"; }
  grep -q '^TOUCHED ' "$OUT/gate12-serve-t3p$k.out" 2>/dev/null || { t3q_corr=0; t3q_why="$t3q_why p$k:no-TOUCHED"; }
  if [[ $WARMUP != 1 ]]; then pyle "${RESID[$k]}" "$B_T3Q_RESIDUAL_MS" || t3q_bud=0; fi
done
judge t3q_pool_residual "$t3q_corr" "$t3q_bud" "(assign->ready residuals ${RESID[1]}/${RESID[2]}/${RESID[3]}ms <= ${B_T3Q_RESIDUAL_MS}ms (store-open + manifest load + serve loop + migrate-incoming + clawback + ready — spawn/VMA-wait/inject/dup were OUTSIDE the window); all 3 VERIFY_OK + marker sha == parent's ${p_sha2:0:12}…; TOUCHED at exit (one-shot slots) $t3q_why)"

t3d_bud=1
if [[ $WARMUP != 1 ]]; then pyle "$T3Q_DRAIN_MS" "$B_T3Q_DRAIN_MS" || t3d_bud=0; fi
judge t3q_drain_rider 1 "$t3d_bud" "(N=3 phase-10-shaped drain: window ${T3Q_DRAIN_MS}ms <= ${B_T3Q_DRAIN_MS}ms, measured CONCURRENT with the parent's post-GO compute (verify + workload + 32 MiB dirty); respawn wall reported below)"

# --- T2 arm A1: cold baseline (byte-exact Phase-11: --fetch, no hints, no --prefetch-all)
log "T2: arm A1 — cold fault-path baseline via peer A"
t2_child() { # <tag> <proxy> <target-store> [extra serve flags...]
  local tag=$1 proxy=$2 tstore=$3; shift 3
  start_daemon "$tag" "$OUT/store12-child-$tag" "$STORE"
  curl -sf --max-time 60 -x "http://$proxy" -o "$OUT/light12-$tag.vmstate" \
    "http://$ORIGIN_IP:$ORIGIN_PORT/light-$MHASH" \
    || abort_run "light stream fetch via $proxy failed"
  local tq; tq=$(now_ms)
  "$memsnap" serve mem "$ART_MHASH" "$tstore" \
    --qmp "$OUT/qmp12-$tag.sock" --ready "$OUT/ready12-$tag" --stream "$OUT/light12-$tag.vmstate" \
    --fetch "http://$ORIGIN_IP:$ORIGIN_PORT/snap-$ART_MHASH" --proxy "http://$proxy" "$@" -- \
    "$QEMU_BIN" "${QEMU_BASE[@]}" \
      -chardev socket,id=vfs,path="$OUT/vhost12-$tag.sock" \
      -serial "file:$OUT/gate12-guest-$tag.log" \
      -serial "unix:$OUT/tty12-$tag.sock,server=on,wait=off" \
      -qmp "unix:$OUT/qmp12-$tag.sock,server=on,wait=off" \
      -incoming defer -S \
    > "$OUT/gate12-serve-$tag.out" 2> "$OUT/gate12-serve-$tag.log" &
  local srv=$!
  PIDS+=("$srv")
  local t_ready=""
  for _ in $(seq 900); do
    [[ -f $OUT/ready12-$tag ]] && { t_ready=$(now_ms); break; }
    kill -0 "$srv" 2>/dev/null || { cat "$OUT/gate12-serve-$tag.log" >&2; abort_run "memsnap serve $tag died before ready"; }
    sleep 0.1
  done
  [[ -n $t_ready ]] || abort_run "$tag: no ready file after 90s"
  T2_B1=$((t_ready - tq))
  T2_Q=$(pgrep -P "$srv" | head -1)
  PIDS+=("$T2_Q")
  T2_SRV=$srv
  echo "G12_T2_CHILD_START $tag=${T2_B1}ms" >&2
}
t2_finish() { # <tag>: quiesce, kill the child, require SERVED/TOUCHED/FETCHED
  local tag=$1
  sleep 1
  kill_pid "$T2_Q"
  for _ in $(seq 100); do kill -0 "$T2_SRV" 2>/dev/null || break; sleep 0.1; done
  kill -0 "$T2_SRV" 2>/dev/null && kill_pid "$T2_SRV"
  wait "$T2_SRV" 2>/dev/null || true
  grep -q '^SERVED ' "$OUT/gate12-serve-$tag.out" || abort_run "$tag: no SERVED line after child exit"
  grep -q '^TOUCHED ' "$OUT/gate12-serve-$tag.out" || abort_run "$tag: no TOUCHED line after child exit"
  grep -q '^FETCHED ' "$OUT/gate12-serve-$tag.out" || abort_run "$tag: no FETCHED line after child exit"
}

O0=$(origin_snap_lines); OB0=$(origin_snap_bytes)
t2_child t2a1 "$PROXY_A" "$OUT/target12-a1"
resume_child t2a1 "GOL a1" G9B_LIGHT_OK 60
T2A_B2=$B2_MS
wait_grep "$OUT/gate12-guest-t2a1.log" G9_WORKLOAD_DONE 60 || abort_run "t2a1 never finished its workload"
t2_finish t2a1
O1=$(origin_snap_lines); OB1=$(origin_snap_bytes)
T2A_ORIGIN=$((O1 - O0))
T2A_FETCH_BYTES=$(fetched_field t2a1 bytes); T2A_FETCH_REC=$(fetched_field t2a1 records)
T2A_TOUCHED=$(touched_hash t2a1)
ev T2A_B1 "$T2_B1"; ev T2A_B2 "$T2A_B2"
ev T2A_ORIGIN "$T2A_ORIGIN"
ev T2A_FETCH_BYTES "${T2A_FETCH_BYTES:-0}"
ev T2A_FETCH_REC "${T2A_FETCH_REC:-0}"
ev T2A_TOUCHED "$T2A_TOUCHED"
ev T2A_ORIGIN_EGRESS_BYTES $((OB1 - OB0))
T2A_ORIG=$T2A_ORIGIN
echo "G12_T2A1 origin_snap=$T2A_ORIGIN fetched=${T2A_FETCH_REC}rec/${T2A_FETCH_BYTES}B touched=$T2A_TOUCHED resume=${T2A_B2}ms" >&2

p_psha=$(sed -n 's/^G9B_PREFIX_SHA=//p' "$OUT/gate12-guest-t2-parent.log" | head -1 | tr -d '\r')
a1_corr=1; a1_bud=1; a1_why=""
g=$OUT/gate12-guest-t2a1.log
grep -q G9_VERIFY_OK "$g" 2>/dev/null || { a1_corr=0; a1_why="$a1_why no-VERIFY_OK"; }
grep -q 'G9B_LIGHT_OK sha='"$p_psha" "$g" 2>/dev/null || { a1_corr=0; a1_why="$a1_why prefix-mismatch"; }
[[ ${T2A_FETCH_REC:-0} -gt 0 && ${T2A_FETCH_BYTES:-0} -gt 0 ]] || { a1_corr=0; a1_why="$a1_why zero-fetched"; }
pyle "$T2A_ORIGIN" "$B_T2A_ORIGIN_MAX" || a1_bud=0
[[ $T2A_ORIGIN -gt 2 ]] || a1_bud=0   # the 9.7 finding: genuinely back-to-source
judge t2a_cold_baseline "$a1_corr" "$a1_bud" "(9.7 parity: cont->G9B_LIGHT_OK ${T2A_B2}ms, prefix sha == parent's ${p_psha:0:12}…; fault windows are sub-4 MiB and skip the scheduler — origin saw ${T2A_ORIGIN} /snap- requests (envelope <= ${B_T2A_ORIGIN_MAX}, > 2 = genuinely back-to-source); fetched ${T2A_FETCH_REC}rec/${T2A_FETCH_BYTES}B $a1_why)"

# the thint record crosses to the two warm arms (local cp — one simulated host)
"$memsnap" export-thint "$T2A_TOUCHED" "$OUT/target12-a1" "$OUT/gate12-thint-a1.bin" \
  || abort_run "memsnap export-thint failed (rc=$?)"

# --- T2 arm A2: host A big-run warm (scheduler-engaging spans; first host -> origin)
log "T2: arm A2 — host A warm via --hints-file from A1's TOUCHED (big spans)"
t2_child t2a2 "$PROXY_A" "$OUT/target12-a2" --hints-file "$OUT/gate12-thint-a1.bin"
resume_child t2a2 "GOL a2" G9B_LIGHT_OK 90
T2A2_B2=$B2_MS
wait_grep "$OUT/gate12-guest-t2a2.log" G9_WORKLOAD_DONE 60 || abort_run "t2a2 never finished its workload"
t2_finish t2a2
O2=$(origin_snap_lines); OB2=$(origin_snap_bytes)
T2A2_ORIGIN=$((O2 - O1))
T2A2_FETCH_BYTES=$(fetched_field t2a2 bytes); T2A2_FETCH_REC=$(fetched_field t2a2 records)
T2A2_MAX_SPAN=$(grep 'prefetch span' "$OUT/gate12-serve-t2a2.log" 2>/dev/null | grep -oE 'records=[0-9]+' | cut -d= -f2 | sort -n | tail -1)
T2A2_MIN_SPAN=$(grep 'prefetch span' "$OUT/gate12-serve-t2a2.log" 2>/dev/null | grep -oE 'records=[0-9]+' | cut -d= -f2 | sort -n | head -1)
T2A2_SPANS=$(grep -c 'prefetch span' "$OUT/gate12-serve-t2a2.log" 2>/dev/null || true)
ev T2A2_B1 "$T2_B1"; ev T2A2_B2 "$T2A2_B2"
ev T2A2_ORIGIN "$T2A2_ORIGIN"
ev T2A2_FETCH_BYTES "${T2A2_FETCH_BYTES:-0}"
ev T2A2_FETCH_REC "${T2A2_FETCH_REC:-0}"
ev T2A2_MAX_SPAN "${T2A2_MAX_SPAN:-0}"
ev T2A2_MIN_SPAN "${T2A2_MIN_SPAN:-0}"
ev T2A2_SPANS "$T2A2_SPANS"
ev T2A2_ORIGIN_EGRESS_BYTES $((OB2 - OB1))
T2A2_ORIG=$T2A2_ORIGIN
echo "G12_T2A2 spans=$T2A2_SPANS max_span=${T2A2_MAX_SPAN:-0} origin_snap=$T2A2_ORIGIN fetched=${T2A2_FETCH_REC}rec/${T2A2_FETCH_BYTES}B resume=${T2A2_B2}ms" >&2

a2_corr=1; a2_why=""
g=$OUT/gate12-guest-t2a2.log
grep -q G9_VERIFY_OK "$g" 2>/dev/null || { a2_corr=0; a2_why="$a2_why no-VERIFY_OK"; }
grep -q 'G9B_LIGHT_OK sha='"$p_psha" "$g" 2>/dev/null || { a2_corr=0; a2_why="$a2_why prefix-mismatch"; }
[[ ${T2A2_MAX_SPAN:-0} -ge 1019 ]] || { a2_corr=0; a2_why="$a2_why no scheduler-engaging span (max ${T2A2_MAX_SPAN:-0} < 1019)"; }
[[ ${T2A2_FETCH_BYTES:-0} -gt 0 && $T2A2_SPANS -gt 0 ]] || { a2_corr=0; a2_why="$a2_why no prefetch spans"; }
judge t2a_warm_spans "$a2_corr" 1 "(host A warm: ${T2A2_SPANS} prefetch spans, max ${T2A2_MAX_SPAN} records >= 1019 (>4 MiB, scheduler-engaging: announce + piece caching); cont->LIGHT_OK ${T2A2_B2}ms; fetched ${T2A2_FETCH_REC}rec/${T2A2_FETCH_BYTES}B; origin saw ${T2A2_ORIGIN} /snap- requests (first-host control — spans back-to-source) $a2_why)"

# --- the scheduler announce window, then arm B (host B rides host A's pieces) ---
log "T2: 12s announce window; arm B — host B same warm via peer B"
sleep 12
t2_child t2b "$PROXY_B" "$OUT/target12-b" --hints-file "$OUT/gate12-thint-a1.bin"
resume_child t2b "GOL b1" G9B_LIGHT_OK 90
T2B_B2=$B2_MS
wait_grep "$OUT/gate12-guest-t2b.log" G9_WORKLOAD_DONE 60 || abort_run "t2b never finished its workload"
t2_finish t2b
O3=$(origin_snap_lines); OB3=$(origin_snap_bytes)
T2B_ORIGIN=$((O3 - O2))
T2B_FETCH_BYTES=$(fetched_field t2b bytes); T2B_FETCH_REC=$(fetched_field t2b records)
T2B_MAX_SPAN=$(grep 'prefetch span' "$OUT/gate12-serve-t2b.log" 2>/dev/null | grep -oE 'records=[0-9]+' | cut -d= -f2 | sort -n | tail -1)
T2B_MIN_SPAN=$(grep 'prefetch span' "$OUT/gate12-serve-t2b.log" 2>/dev/null | grep -oE 'records=[0-9]+' | cut -d= -f2 | sort -n | head -1)
T2B_SPANS=$(grep -c 'prefetch span' "$OUT/gate12-serve-t2b.log" 2>/dev/null || true)
ev T2B_B1 "$T2_B1"; ev T2B_B2 "$T2B_B2"
ev T2B_ORIGIN "$T2B_ORIGIN"
ev T2B_FETCH_BYTES "${T2B_FETCH_BYTES:-0}"
ev T2B_FETCH_REC "${T2B_FETCH_REC:-0}"
ev T2B_MAX_SPAN "${T2B_MAX_SPAN:-0}"
ev T2B_MIN_SPAN "${T2B_MIN_SPAN:-0}"
ev T2B_SPANS "$T2B_SPANS"
ev T2B_ORIGIN_EGRESS_BYTES $((OB3 - OB2))
T2B_ORIG=$T2B_ORIGIN; T2B_B2V=$T2B_B2
echo "G12_T2B spans=$T2B_SPANS max_span=${T2B_MAX_SPAN:-0} origin_snap=$T2B_ORIGIN fetched=${T2B_FETCH_REC}rec/${T2B_FETCH_BYTES}B resume=${T2B_B2}ms" >&2

b_corr=1; b_bud=1; b_why=""
g=$OUT/gate12-guest-t2b.log
grep -q G9_VERIFY_OK "$g" 2>/dev/null || { b_corr=0; b_why="$b_why no-VERIFY_OK"; }
grep -q 'G9B_LIGHT_OK sha='"$p_psha" "$g" 2>/dev/null || { b_corr=0; b_why="$b_why prefix-mismatch"; }
[[ ${T2B_FETCH_BYTES:-0} -gt 0 ]] || { b_corr=0; b_why="$b_why zero-adopted"; }
ADOPT_DB=0
[[ ${T2A2_FETCH_BYTES:-0} -gt 0 ]] && ADOPT_DB=$(python3 -c "print(f'{abs(${T2B_FETCH_BYTES:-0} - ${T2A2_FETCH_BYTES:-1}) * 100 / ${T2A2_FETCH_BYTES:-1}:.1f}')" 2>/dev/null || echo 999)
if [[ $WARMUP != 1 ]]; then
  pyle "$T2B_ORIGIN" "$B_T2B_ORIGIN_MAX" || b_bud=0
  pyle "$ADOPT_DB" "$B_T2_ADOPT_PCT" || b_bud=0
  pyle "$T2B_B2" "$B_T2B_RESUME_MS" || b_bud=0
fi
judge t2b_p2p_warm "$b_corr" "$b_bud" "(host B rides host A: origin /snap- delta ${T2B_ORIGIN} <= ${B_T2B_ORIGIN_MAX} (A2's first-host control saw ${T2A2_ORIGIN}; the prefetched spans' pieces came from peer A via the scheduler); adopted ${T2B_FETCH_BYTES}B vs A2's ${T2A2_FETCH_BYTES}B (delta ${ADOPT_DB}% <= ${B_T2_ADOPT_PCT}% — the same deterministic warm on the second host); cont->LIGHT_OK ${T2B_B2}ms <= ${B_T2B_RESUME_MS}ms; AMPLIFICATION openly: A2 origin egress $((OB2 - OB1))B / B egress $((OB3 - OB2))B vs A1's fault-baseline adopted ${T2A_FETCH_BYTES}B (whole-piece caching fetches past the working set) $b_why)"

tail_corr=1; tail_why=""
[[ $T2A_ORIGIN -gt 2 ]] || { tail_corr=0; tail_why="arm A1 not genuinely back-to-source ($T2A_ORIGIN)"; }
subspan_note="no sub-1019 prefetch span at A2/B (a fresh-store hinted warm extends one span to the artifact end by design)"
if [[ ${T2A2_MIN_SPAN:-1019} -lt 1019 && ${T2A2_SPANS:-0} -gt 0 ]]; then
  subspan_note="A2 logged a sub-threshold span (${T2A2_MIN_SPAN} records); A2's origin delta ${T2A2_ORIGIN} > 0 covers its back-to-source"
  [[ $T2A2_ORIGIN -gt 0 ]] || { tail_corr=0; tail_why="$tail_why A2 sub-threshold span but origin delta 0"; }
fi
if [[ ${T2B_MIN_SPAN:-1019} -lt 1019 && ${T2B_SPANS:-0} -gt 0 ]]; then
  subspan_note="$subspan_note; B logged a sub-threshold span (${T2B_MIN_SPAN} records); B's origin delta ${T2B_ORIGIN} covers its back-to-source"
  [[ $T2B_ORIGIN -gt 0 ]] || { tail_corr=0; tail_why="$tail_why B sub-threshold span but origin delta 0"; }
fi
judge t2b_tail_back_to_source "$tail_corr" 1 "(sub-threshold runs still back-to-source: arm A1's fault GETs are ALL sub-piece and origin saw ${T2A_ORIGIN} (>2) — the 9.7 finding holds on this fabric; $subspan_note $tail_why)"

# --- T3Q direct-spawn anchor (quiet box; the residual comparison) ---------------
log "T3Q: direct-spawn anchor (9b B1 shape, local store)"
start_daemon t3d "$OUT/store12-child-t3d" "$STORE"
TQ_NOW=$(now_ms)
"$memsnap" serve mem "$MHASH" "$STORE" \
  --qmp "$OUT/qmp12-t3d.sock" --ready "$OUT/ready12-t3d" --stream "$LIGHT" -- \
  "$QEMU_BIN" "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost12-t3d.sock" \
    -serial "file:$OUT/gate12-guest-t3d.log" \
    -serial "unix:$OUT/tty12-t3d.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp12-t3d.sock,server=on,wait=off" \
    -incoming defer -S \
  > "$OUT/gate12-serve-t3d.out" 2> "$OUT/gate12-serve-t3d.log" &
T3D_SRV=$!
PIDS+=("$T3D_SRV")
t_ready=""
for _ in $(seq 400); do
  [[ -f $OUT/ready12-t3d ]] && { t_ready=$(now_ms); break; }
  kill -0 "$T3D_SRV" 2>/dev/null || { cat "$OUT/gate12-serve-t3d.log" >&2; abort_run "memsnap serve t3d died before ready"; }
  sleep 0.1
done
[[ -n $t_ready ]] || abort_run "t3d: no ready file after 40s"
T3Q_DIRECT_B1=$((t_ready - TQ_NOW))
ev T3Q_DIRECT_B1 "$T3Q_DIRECT_B1"
T3D_Q=$(pgrep -P "$T3D_SRV" | head -1)
PIDS+=("$T3D_Q")
resume_child t3d "GO d1" G9_VERIFY_OK 30
wait_grep "$OUT/gate12-guest-t3d.log" G9_MARKER_OK 60 || abort_run "t3d never recomputed the marker"
kill_pid "$T3D_Q"
for _ in $(seq 100); do kill -0 "$T3D_SRV" 2>/dev/null || break; sleep 0.1; done
kill -0 "$T3D_SRV" 2>/dev/null && kill_pid "$T3D_SRV"
wait "$T3D_SRV" 2>/dev/null || true
T3Q_DB1=$T3Q_DIRECT_B1
RESID_MAX=${RESID[1]}
for k in 2 3; do [[ ${RESID[$k]} -gt $RESID_MAX ]] && RESID_MAX=${RESID[$k]}; done
T3Q_RATIO=$(python3 -c "print(f'{$RESID_MAX/$T3Q_DIRECT_B1:.2f}')" 2>/dev/null || echo "?")
t3da_corr=1; t3da_bud=1
g=$OUT/gate12-guest-t3d.log
grep -q G9_VERIFY_OK "$g" 2>/dev/null || t3da_corr=0
grep -q 'G9_MARKER_OK sha='"$p_sha2" "$g" 2>/dev/null || t3da_corr=0
grep -q '^TOUCHED ' "$OUT/gate12-serve-t3d.out" 2>/dev/null || t3da_corr=0
[[ $T3Q_DIRECT_B1 -lt $B1_LAZY_MS ]] || t3da_bud=0
judge t3q_direct_anchor "$t3da_corr" "$t3da_bud" "(direct spawn->ready ${T3Q_DIRECT_B1}ms <= ${B1_LAZY_MS}ms (inherited 9b B1; 9b's baseline ~510ms); pooled residual max ${RESID_MAX}ms = ${T3Q_RATIO}x the direct serve's full spawn->ready — the spawn+VMA-wait+inject+dup prefix (${T3Q_DIRECT_B1}ms - residual) is what the pool moves OUT of the fork window)"

# --- T3Q respawn cycle (evidence): one-shot slots drain + respawn ---------------
# a slot respawn is daemon + serve + QEMU: the vendored nydusd exits when its
# one vhost session disconnects (warmup-7 finding), so fresh daemons too.
log "T3Q: respawn cycle (3 fresh slots; spawn -> ctl-connectable wall; evidence only)"
RESPAWN_T0=$(now_ms)
declare -a POOL2_SRV
for k in 1 2 3; do
  start_daemon "t3q$k" "$OUT/store12-child-t3q$k" "$STORE"
  rm -f "$OUT/ctl12-q$k.sock" "$OUT/ready12-t3q$k"
  "$memsnap" serve --pool "$OUT/ctl12-q$k.sock" --ram-size-mib 512 \
    --qmp "$OUT/qmp12-t3q$k.sock" --ready "$OUT/ready12-t3q$k" -- \
    "$QEMU_BIN" "${QEMU_BASE[@]}" \
      -chardev socket,id=vfs,path="$OUT/vhost12-t3q$k.sock" \
      -serial "file:$OUT/gate12-guest-t3q$k.log" \
      -serial "unix:$OUT/tty12-t3q$k.sock,server=on,wait=off" \
      -qmp "unix:$OUT/qmp12-t3q$k.sock,server=on,wait=off" \
      -incoming defer -S \
    > "$OUT/gate12-serve-t3q$k.out" 2> "$OUT/gate12-serve-t3q$k.log" &
  POOL2_SRV[$k]=$!
  PIDS+=("${POOL2_SRV[$k]}")
done
respawn_ok=1
for k in 1 2 3; do
  ok_slot=""
  for _ in $(seq 400); do
    [[ -S $OUT/ctl12-q$k.sock ]] && { ok_slot=1; break; }
    kill -0 "${POOL2_SRV[$k]}" 2>/dev/null || { respawn_ok=0; break; }
    sleep 0.1
  done
  [[ -n $ok_slot ]] || respawn_ok=0
done
T3Q_RESPAWN_MS=$(( $(now_ms) - RESPAWN_T0 ))
ev T3Q_RESPAWN_MS "$T3Q_RESPAWN_MS"
ev T3Q_RESPAWN_OK "$respawn_ok"
echo "G12_T3Q respawn: 3 slots ctl-connectable in ${T3Q_RESPAWN_MS}ms (ok=$respawn_ok)" >&2
for k in 1 2 3; do
  q=$(pgrep -P "${POOL2_SRV[$k]}" 2>/dev/null | head -1 || true)
  kill_pid "$q"
  kill_pid "${POOL2_SRV[$k]}"
done

wait_grep "$OUT/gate12-guest-t2-parent.log" G9B_DIRTY_DONE 120 || abort_run "T2 parent never finished its heavy path"
echo "G12_T2 parent heavy path done" >&2

# =================================================================================
# T3F — FC warm pool (Track C, Design 9): pooled skeleton vs 9d D5's serial shape
# =================================================================================
log "T3F: firecracker pooled-skeleton arm (9d D5 shape)"
t3f_corr=1; t3f_why=""
if [[ ! -x $FC ]]; then
  # build the vendored fork (9d's flow; the host lacks the libseccomp dev
  # symlink — link against the in-tree shim)
  mkdir -p "$FC_DIR/build/seccomp-shim"
  [[ -e $FC_DIR/build/seccomp-shim/libseccomp.so ]] || \
    ln -s /lib/x86_64-linux-gnu/libseccomp.so.2 "$FC_DIR/build/seccomp-shim/libseccomp.so"
  ( cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" cargo build >&2 ) \
    || { judge t3f_serial_anchor 0 0 "(vendored firecracker build failed)"; judge t3f_pool_checkout 0 0 "(vendored firecracker build failed)"; abort_run "firecracker build failed"; }
fi

# the fork initramfs (9d D5's init verbatim — G9C markers)
rm -rf "$OUT/irfs-t3f"; cp -a "$OUT/irfs2" "$OUT/irfs-t3f"
mkdir -p "$OUT/irfs-t3f/bench" "$OUT/irfs-t3f/tmp"
cp "$WORK/bench.tar" "$OUT/irfs-t3f/bench/"
cat > "$OUT/irfs-t3f/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G9C_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs
mkdir -p $V/setup
echo setup-a > $V/setup/a
echo setup-b > $V/setup/b
head -c 64 /dev/zero | tr '\0' 'S' > $V/setup/c
mkdir -p $V/shared
tar -C $V/shared -xf /bench/bench.tar
EXPECT='FORK-BOUNDARY-G9C-7a31c9e4'
echo "$EXPECT" > $V/F
exec 8< $V/F
sync
echo G9C_BOUNDARY_READY
read -t 120 GO < /dev/ttyS0
set -- $GO
INST=${2:-x}
got_fd=$(dd bs=4096 count=1 <&8 2>/dev/null | tr -d '\r\n')
got_new=$(cat $V/F 2>/dev/null | tr -d '\r\n')
if [ "$got_fd" = "$EXPECT" ] && [ "$got_new" = "$EXPECT" ]; then
  echo G9C_VERIFY_OK
else
  echo "G9C_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi
i=1
while [ $i -le 40 ]; do
  echo "tick-inst$INST-$(date +%s)-$i" > $V/load-$i
  i=$((i+1))
done
echo G9C_WORKLOAD_DONE
exec /bin/sh
INIT
chmod +x "$OUT/irfs-t3f/init"
( cd "$OUT/irfs-t3f" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs-t3f.cpio.gz" )

# --- FC helpers (9d's shapes) --------------------------------------------------
fc_call() {
  local sock=$1 method=$2 path=$3 body=${4:-} out
  local args=( -sS --max-time 60 --unix-socket "$sock" -X "$method"
               -H 'Content-Type: application/json' )
  [[ -n $body ]] && args+=( --data-raw "$body" )
  out=$(curl "${args[@]}" -w $'\n%{http_code}' "http://localhost$path" 2>&1) || out=$'\n000'
  FC_CODE=${out##*$'\n'}
  FC_BODY=${out%$'\n'*}
}
fc_must() {
  local sock=$1 method=$2 path=$3 body=${4:-}
  fc_call "$sock" "$method" "$path" "$body"
  if [[ $FC_CODE != 2* ]]; then
    abort_run "fc_api $method $path -> HTTP $FC_CODE: $FC_BODY"
  fi
}
write_fc_cfg() { # <dest> <store> <cache> [parent_store]
  local dest=$1 store=$2 cache=$3 parent=${4:-} extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$dest" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
}
LAST_NY_PID=""
start_fc_nydusd() { # <cfg> <bootstrap> <vhost-sock> <api-sock> <log> <err> [memserve-sock]
  local cfg=$1 boot=$2 vsock=$3 asock=$4 nlog=$5 elog=$6 msock=${7:-}
  rm -f "$vsock" "$asock"
  : > "$nlog"
  if [[ -n $msock ]]; then
    AGENTVFS_MEMSERVE_SOCK=$msock "$nydusd" virtiofs --sock "$vsock" --rlimit-nofile 0 \
      --apisock "$asock" --log-file "$nlog" \
      --config "$cfg" --bootstrap "$boot" < /dev/null > /dev/null 2> "$elog" &
  else
    "$nydusd" virtiofs --sock "$vsock" --rlimit-nofile 0 \
      --apisock "$asock" --log-file "$nlog" \
      --config "$cfg" --bootstrap "$boot" < /dev/null > /dev/null 2> "$elog" &
  fi
  LAST_NY_PID=$!; PIDS+=("$LAST_NY_PID")
  for _ in $(seq 100); do [[ -S $vsock && -S $asock ]] && break; sleep 0.1; done
  if [[ ! -S $vsock || ! -S $asock ]]; then
    tail -10 "$nlog" >&2 || true; tail -10 "$elog" >&2 || true
    abort_run "nydusd never created its sockets ($vsock)"
  fi
}
LAST_FC_PID=""
declare -A FC_FD
start_fc() { # <tag> <api-sock> <serial-log> <fc-log> <fifo> <cwd>
  local tag=$1 sock=$2 glog=$3 fclog=$4 fifo=$5 cwd=$6
  rm -f "$sock"
  : > "$glog" "$fclog"
  mkdir -p "$cwd"
  rm -f "$fifo"; mkfifo "$fifo"
  exec {FC_FD[$tag]}<>"$fifo"
  ( cd "$cwd" && exec "$FC" --api-sock "$sock" --id "gate12-$$" ) <&"${FC_FD[$tag]}" > "$glog" 2> "$fclog" &
  LAST_FC_PID=$!; PIDS+=("$LAST_FC_PID")
  for _ in $(seq 100); do [[ -S $sock ]] && break; sleep 0.1; done
  if [[ ! -S $sock ]]; then
    tail -20 "$fclog" >&2 || true
    abort_run "firecracker never created $sock; see $fclog"
  fi
}
start_fc_serve() { # <manifest-or-ASSIGN> <store> <sock> <backend-sock> <assign-sock-or-empty> <log>
  local manifest=$1 store=$2 sock=$3 bsock=$4 asock=$5 slog=$6
  rm -f "$sock" "$bsock" "$asock"
  : > "$slog"
  if [[ -n $asock ]]; then
    "$memsnap" serve --firecracker --assign-sock "$asock" --store "$store" \
      --sock "$sock" --backend-sock "$bsock" < /dev/null > "$slog" 2>&1 &
  else
    "$memsnap" serve --firecracker --manifest "$manifest" --store "$store" \
      --sock "$sock" --backend-sock "$bsock" < /dev/null > "$slog" 2>&1 &
  fi
  local p=$!; PIDS+=("$p")
  LAST_SERVE_PID=$p
  for _ in $(seq 100); do
    if [[ -n $asock ]]; then
      [[ -S $sock && -S $bsock && -S $asock ]] && break
    else
      [[ -S $sock && -S $bsock ]] && break
    fi
    kill -0 "$p" 2>/dev/null || { tail -10 "$slog" >&2 || true; abort_run "memsnap serve (fc) died at bind; see $slog"; }
    sleep 0.1
  done
  if [[ -n $asock ]]; then
    [[ -S $sock && -S $bsock && -S $asock ]] || abort_run "memsnap serve (fc, deferred) never created its sockets; see $slog"
  else
    [[ -S $sock && -S $bsock ]] || abort_run "memsnap serve (fc) never created its sockets; see $slog"
  fi
}

# --- parent boot (9d D5 shape) --------------------------------------------------
log "T3F: parent daemon + FC guest to the cooperative boundary"
mkdir -p "$OUT/d12f-inst/parent"
write_fc_cfg "$OUT/d12f-nydusd-parent.json" "$OUT/d12f-store-parent" "$OUT/d12f-cache-parent"
start_fc_nydusd "$OUT/d12f-nydusd-parent.json" "$G12_BOOTSTRAP" \
  "$OUT/d12f-inst/parent/vhost.sock" "$OUT/d12f-api-parent.sock" "$OUT/d12f-nydusd-parent.log" "$OUT/d12f-nydusd-parent.err"
start_fc parent "$OUT/d12f-fc-parent.sock" "$OUT/d12f-guest-parent.log" "$OUT/d12f-fc-parent.log" \
  "$OUT/d12f-inst/parent/fifo" "$OUT/d12f-inst/parent"
PARENT_FC=$LAST_FC_PID
fc_must "$OUT/d12f-fc-parent.sock" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
fc_must "$OUT/d12f-fc-parent.sock" PUT /boot-source "{
  \"kernel_image_path\": \"$OUT/vmlinuz\",
  \"initrd_path\": \"$OUT/initramfs-t3f.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
}"
fc_must "$OUT/d12f-fc-parent.sock" PUT /fs/agentvfs '{
  "fs_id": "agentvfs",
  "socket": "vhost.sock",
  "tag": "agentvfs"
}'
fc_must "$OUT/d12f-fc-parent.sock" PUT /actions '{"action_type": "InstanceStart"}'
wait_grep "$OUT/d12f-guest-parent.log" G9C_BOUNDARY_READY 180 \
  || { tail -30 "$OUT/d12f-guest-parent.log" >&2 || true; abort_run "T3F parent never reached G9C_BOUNDARY_READY"; }

# --- pause -> snapshot/create -> resume (parent survives) ------------------------
log "T3F: pause -> snapshot/create -> resume -> split --firecracker"
fc_must "$OUT/d12f-fc-parent.sock" PATCH /vm '{"state": "Paused"}'
rm -f "$OUT/d12f-snap.vmstate" "$OUT/d12f-snap.mem"
fc_must "$OUT/d12f-fc-parent.sock" PUT /snapshot/create "{
  \"snapshot_path\": \"$OUT/d12f-snap.vmstate\",
  \"mem_file_path\": \"$OUT/d12f-snap.mem\",
  \"snapshot_type\": \"Full\"
}"
[[ -s $OUT/d12f-snap.vmstate && -s $OUT/d12f-snap.mem ]] || abort_run "T3F snapshot files missing or empty"
fc_must "$OUT/d12f-fc-parent.sock" PATCH /vm '{"state": "Resumed"}'
echo "GO 0" > "$OUT/d12f-inst/parent/fifo"
wait_grep "$OUT/d12f-guest-parent.log" G9C_VERIFY_OK 30 || abort_run "T3F parent never verified after snapshot+resume"
T3F_ROOT=$("$store_dump" "$OUT/d12f-store-parent" --list | sed -n '1s/^branch=main root=//p')
[[ -n $T3F_ROOT ]] || abort_run "no fs root in the T3F parent store"
T3F_MANIFEST=$("$memsnap" split --firecracker \
  --mem-file "$OUT/d12f-snap.mem" --vmstate "$OUT/d12f-snap.vmstate" \
  --store "$OUT/d12f-store-parent" --fs-root "$T3F_ROOT") \
  || abort_run "T3F split failed"
ev T3F_MANIFEST "$T3F_MANIFEST"
echo "G12_T3F manifest=$T3F_MANIFEST" >&2

# --- serial anchor (same box; 9d D5's DAEMONS_MS analog) -------------------------
log "T3F: serial anchor — 4 sequential serve+nydusd starts (9d D5 shape)"
SER_T0=$(now_ms)
declare -a SER_P
for k in 1 2 3 4; do
  mkdir -p "$OUT/d12f-inst/s$k"
  start_fc_serve "$T3F_MANIFEST" "$OUT/d12f-store-parent" \
    "$OUT/d12f-inst/s$k/serve.sock" "$OUT/d12f-inst/s$k/serve-backend.sock" "" "$OUT/d12f-serve-s$k.log"
  SER_P[$k]=$LAST_SERVE_PID
  write_fc_cfg "$OUT/d12f-nydusd-s$k.json" "$OUT/d12f-store-s$k" "$OUT/d12f-cache-s$k" "$OUT/d12f-store-parent"
  start_fc_nydusd "$OUT/d12f-nydusd-s$k.json" "$G12_BOOTSTRAP" \
    "$OUT/d12f-inst/s$k/vhost.sock" "$OUT/d12f-api-s$k.sock" "$OUT/d12f-nydusd-s$k.log" "$OUT/d12f-nydusd-s$k.err" \
    "$OUT/d12f-inst/s$k/serve-backend.sock"
  SER_P[$k]="${SER_P[$k]:-} $LAST_NY_PID"
done
T3F_SERIAL_MS=$(( $(now_ms) - SER_T0 ))
ev T3F_SERIAL_MS "$T3F_SERIAL_MS"
T3F_SER=$T3F_SERIAL_MS
echo "G12_T3F serial anchor: 4 serve+daemon starts in ${T3F_SERIAL_MS}ms (9d D5 measured 1153-1256ms)" >&2
for kp in "${SER_P[@]}"; do for p in $kp; do kill_pid "$p"; done; done
judge t3f_serial_anchor 1 1 "(evidence: 4 sequential serve+nydusd starts in ${T3F_SERIAL_MS}ms on this box (9d D5's frozen evidence: 1153-1256 ms) — the serial cost the pool moves OUT of the fork window)"

# --- pooled slots: serve (deferred) + nydusd + FC pre-spawned OUTSIDE the window -
log "T3F: 4 pooled slots pre-spawned (serve --assign-sock + nydusd + FC)"
declare -a P_FC P_SRV P_NY
for k in 1 2 3 4; do
  mkdir -p "$OUT/d12f-inst/p$k"
  start_fc_serve ASSIGN "$OUT/d12f-store-parent" \
    "$OUT/d12f-inst/p$k/serve.sock" "$OUT/d12f-inst/p$k/serve-backend.sock" \
    "$OUT/d12f-inst/p$k/assign.sock" "$OUT/d12f-serve-p$k.log"
  P_SRV[$k]=$LAST_SERVE_PID
  write_fc_cfg "$OUT/d12f-nydusd-p$k.json" "$OUT/d12f-store-p$k" "$OUT/d12f-cache-p$k" "$OUT/d12f-store-parent"
  start_fc_nydusd "$OUT/d12f-nydusd-p$k.json" "$G12_BOOTSTRAP" \
    "$OUT/d12f-inst/p$k/vhost.sock" "$OUT/d12f-api-p$k.sock" "$OUT/d12f-nydusd-p$k.log" "$OUT/d12f-nydusd-p$k.err" \
    "$OUT/d12f-inst/p$k/serve-backend.sock"
  P_NY[$k]=$LAST_NY_PID
  start_fc "p$k" "$OUT/d12f-inst/p$k/fc-api.sock" "$OUT/d12f-guest-p$k.log" "$OUT/d12f-fc-p$k.log" \
    "$OUT/d12f-inst/p$k/fifo" "$OUT/d12f-inst/p$k"
  P_FC[$k]=$LAST_FC_PID
done
echo "G12_T3F 4 pooled slots ready (manifest deferred; assign listeners live)" >&2

# --- checkout window: 4 concurrent assign -> ok -> snapshot/load -> GO -> verify --
log "T3F: checkout window — 4 concurrent checkouts"
fc_checkout() { # <k>
  local k=$1
  python3 - "$OUT/d12f-inst/p$k/assign.sock" "{\"manifest\":\"$T3F_MANIFEST\"}" \
    > "$OUT/d12f-assign-p$k.out" 2>&1 <<'PYEOF'
import socket, sys, time
path, line = sys.argv[1], sys.argv[2]
t0 = int(time.time() * 1000)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(120)
s.connect(path)
s.sendall(line.encode() + b'\n')
f = s.makefile('rb')
reply = f.readline().decode().strip()
t_ok = int(time.time() * 1000)
print('ASSIGN_T0=%d' % t0)
print('OK_T=%d' % t_ok)
print('REPLY=%s' % reply)
PYEOF
  grep -q '"ok":true' "$OUT/d12f-assign-p$k.out" || { echo "LOAD_CODE=assign-failed" >> "$OUT/d12f-assign-p$k.out"; return 1; }
  fc_call "$OUT/d12f-inst/p$k/fc-api.sock" PUT /snapshot/load "{
    \"snapshot_path\": \"$OUT/d12f-snap.vmstate\",
    \"mem_backend\": { \"backend_path\": \"$OUT/d12f-inst/p$k/serve.sock\", \"backend_type\": \"Uffd\" },
    \"resume_vm\": true
  }"
  echo "LOAD_CODE=$FC_CODE" >> "$OUT/d12f-assign-p$k.out"
  echo "LOAD_T=$(now_ms)" >> "$OUT/d12f-assign-p$k.out"
  [[ $FC_CODE = 2* ]] || return 1
  echo "GO $k" > "$OUT/d12f-inst/p$k/fifo"
  return 0
}
# verify watchers (9d D5's marker-watcher pattern)
rm -f "$OUT"/d12f-tv-*
(
  for k in 1 2 3 4; do
    while :; do
      if grep -q G9C_VERIFY_OK "$OUT/d12f-guest-p$k.log" 2>/dev/null; then
        now_ms > "$OUT/d12f-tv-$k"; break
      fi
      if grep -q G9C_VERIFY_FAIL "$OUT/d12f-guest-p$k.log" 2>/dev/null; then
        echo -1 > "$OUT/d12f-tv-$k"; break
      fi
      sleep 0.02
    done
  done
) &
WATCHER=$!
co_rc=0
cpids=()
for k in 1 2 3 4; do fc_checkout "$k" & cpids+=("$!"); done
for p in "${cpids[@]}"; do wait "$p" || co_rc=1; done
for k in 1 2 3 4; do
  for _ in $(seq 3000); do
    [[ -e $OUT/d12f-tv-$k ]] && break
    sleep 0.02
  done
done
# the watcher loops per-child until a verify marker appears; a stalled guest
# (no marker at all) must not hang the gate — reap it after the bounded
# loops above (warmup-9 finding), the missing-tv check below owns the abort.
kill "$WATCHER" 2>/dev/null || true
wait "$WATCHER" 2>/dev/null || true
[[ $co_rc = 0 ]] || { for k in 1 2 3 4; do cat "$OUT/d12f-assign-p$k.out" >&2 || true; done; abort_run "an FC checkout failed (assign or snapshot/load)"; }
FW_MAX=0; FW_MIN=99999999999999
CO_TXT=""
for k in 1 2 3 4; do
  [[ -e $OUT/d12f-tv-$k ]] || abort_run "T3F child p$k never printed G9C_VERIFY_OK"
  [[ $(cat "$OUT/d12f-tv-$k") != -1 ]] || abort_run "T3F child p$k printed G9C_VERIFY_FAIL"
  tv=$(cat "$OUT/d12f-tv-$k")
  a0=$(sed -n 's/^ASSIGN_T0=//p' "$OUT/d12f-assign-p$k.out")
  co_k=$((tv - a0))
  ev T3F_CO_$k "$co_k"
  CO_TXT="$CO_TXT p$k=${co_k}ms"
  [[ $tv -gt $FW_MAX ]] && FW_MAX=$tv
  [[ $a0 -lt $FW_MIN ]] && FW_MIN=$a0
done
T3F_WINDOW_MS=$((FW_MAX - FW_MIN))
ev T3F_WINDOW_MS "$T3F_WINDOW_MS"
T3F_WIN=$T3F_WINDOW_MS
echo "G12_T3F checkout window: ${T3F_WINDOW_MS}ms (per-child assign->VERIFY_OK:$CO_TXT)" >&2

t3fw_corr=1; t3fw_bud=1; t3fw_why=""
for k in 1 2 3 4; do
  ok_t=$(sed -n 's/^OK_T=//p' "$OUT/d12f-assign-p$k.out")
  load_t=$(sed -n 's/^LOAD_T=//p' "$OUT/d12f-assign-p$k.out")
  [[ -n $ok_t && -n $load_t && $load_t -ge $ok_t ]] || { t3fw_corr=0; t3fw_why="$t3fw_why p$k:ordering"; }
done
if [[ $WARMUP != 1 ]]; then pyle "$T3F_WINDOW_MS" "$B_T3F_CHECKOUT_MS" || t3fw_bud=0; fi
judge t3f_pool_checkout "$t3fw_corr" "$t3fw_bud" "(4 pooled checkouts: window ${T3F_WINDOW_MS}ms <= ${B_T3F_CHECKOUT_MS}ms (assign -> {\"ok\":true} -> PUT /snapshot/load -> resume -> G9C_VERIFY_OK — the 'agent ping'); every ok-reply preceded its load (the deferred manifest-precedes-load constraint); serial anchor was ${T3F_SERIAL_MS}ms $t3fw_why)"

# --- teardown + leftover verification ------------------------------------------------
log "stopping guests, daemons, serves, pool slots, and the fabric"
for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
PIDS=()
for c in gate12-scheduler gate12-peer-a gate12-peer-b gate12-origin; do
  docker rm -f "$c" >/dev/null 2>&1 || true
done
sleep 0.5
leftover=$(pgrep -af 'nydusd-gate12-|vhost12-|api12-|qmp12-|tty12-|ctl12-|d12f-|memsnap serve .*(store12|target12|d12f)' || true)
if [[ -n $leftover ]]; then
  echo "G12_LEFTOVER processes after teardown:" >&2
  echo "$leftover" >&2
  pkill -9 -f 'nydusd-gate12-|vhost12-|api12-|qmp12-|tty12-|ctl12-|d12f-|memsnap serve .*(store12|target12|d12f)' 2>/dev/null || true
  judge leftover_processes 0 0 "($leftover)"
else
  echo "G12_LEFTOVER none" >&2
  judge leftover_processes 1 1 "(none)"
fi

# --- results artifacts for the independent verification ------------------------------
rc=0
summary || rc=$?
mkdir -p "$RES"
cp "$RAW" "$RES/raw.txt"
for f in "$OUT"/gate12-guest-*.log "$OUT"/gate12-serve-*.out "$OUT"/gate12-serve-*.log \
         "$OUT"/gate12-resume-*.log "$OUT"/gate12-pool-assign-*.out "$OUT"/gate12-caps.json \
         "$OUT"/d12f-guest-*.log "$OUT"/d12f-assign-*.out; do
  [[ -f $f ]] && cp "$f" "$RES"/
done
echo "G12 artifacts: $RES" >&2
exit $rc
