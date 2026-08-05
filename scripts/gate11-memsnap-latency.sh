#!/usr/bin/env bash
# Gate 11 memsnap latency (spec: docs/superpowers/specs/
# 2026-08-04-agentvfs-phase11-memsnap-latency-design.md, "Gate 11 (sketch)")
# at system scale on the 512 MiB gate9b fixture: Phase 11's four capture/
# restore latency mechanisms, gated on the real QEMU flow.
#
#   Capture ordering (warmup 1 finding, folded into the design): a child
#   that restores a snapshot must resume into the guest's verify path, so
#   every child-restored capture is taken at the GO (first) cooperative
#   boundary — a capture at the GO2 boundary restores a guest that already
#   printed its verify/marker lines into the PARENT's console and never
#   re-prints them (the restore itself was fine). Hence the streamed
#   capture is capture 1 and A0's legacy capture is capture 2 (at GO2):
#   A0's anchors and S2's re-splits do not restore children.
#
#   A0 baseline   legacy capture + split (migrate file: URI at the GO2
#                 boundary, then `memsnap split --hash-threads 1`): the
#                 pre-Phase-11 critical path. Anchors only (no new
#                 budget): capture ms, migrate-completed -> split-done
#                 delta, split wall; plus a join-full sanity.
#   S1 streaming  capture 1 (at the GO boundary) rides
#                 `migrate {'uri':'exec:memsnap split -
#                 <store11-s1> > <mhash.out> 2> <split.log>; echo $? >
#                 <split.rc>'}` — QEMU 8.2.2 spawns /bin/sh -c with the
#                 stream on the command's stdin (migration/exec.c), so the
#                 split overlaps the capture; stdout is redirected so
#                 QEMU's unread pipe can never back-pressure (spec risk).
#                 Assert: split-done (split.rc appears) minus
#                 migrate-completed (query-migrate) <= B_S1_DELTA_MS — the
#                 tail drain + mman + one commit, far under A0's full
#                 split — and the resulting store passes the 9a check set
#                 (join full, two eager children restore from the
#                 regenerated stream, 64 MiB marker sha256 == parent's,
#                 FS VERIFY_OK). If exec: proves unworkable on 8.2.2 the
#                 fallback is a FIFO + `migrate file:<fifo>`, stamped as a
#                 deviation with evidence (not needed as of the freeze).
#   S2 parallel   A0's captured stream file re-split into FRESH stores
#                 with --hash-threads 1/2/4/8: byte-identical manifest
#                 hashes across all N (and == A0's), speedup
#                 t1/t8 >= B_S2_SPEEDUP_X100/100.
#   S3 mapped-ram probe query-migrate-capabilities on the parent QEMU;
#                 absent (host QEMU 8.2.2; the capability is "since 9.0",
#                 spec verified facts) -> GATE11_SKIP mapped_ram_live with
#                 the probe evidence + GATE11_PASS mapped_ram_synthetic
#                 from `cargo test -p agentvfs --test memsnap_mapped`
#                 (golden streams per the vendored 11.0.91 reader/writer).
#                 Present -> the full live arm (capture with the
#                 capability set, split, join full + light, children
#                 restore + verify). Declared in the header: the live arm
#                 is conditional and DORMANT on this host.
#   R1 readahead  the 9b lazy flow (join --light + memsnap serve) with
#                 --readahead 0 vs 32 across two children from the SAME
#                 snapshot/store (A/B): the STREAMED capture's manifest
#                 served locally from store11-s1. Asserts: identical
#                 guest-visible results (G9_VERIFY_OK + 64 MiB marker
#                 sha256 both == parent's), faults/pages/extents from the
#                 SERVED lines (extents collapse >=
#                 B_R1_EXTENT_MIN_X100/100 x; speculative page overshoot
#                 <= PAGES_OVERSHOOT_PCT%), cont -> G9_VERIFY_OK latency
#                 ra32 <= ra0 * B_R1_LAT_PCT/100.
#   R2 prefetch   cold-restore arm shaped like 9.7 with a SIMPLIFIED
#                 TOPOLOGY, declared here: NO dfdaemon fabric — the origin
#                 is scripts/range-server.py (HTTP Range) serving the
#                 export artifact dir on 127.0.0.1, and serves fetch
#                 DIRECT (no --proxy). Sequence: the streamed capture's
#                 split + `memsnap export` of its manifest into the origin
#                 dir; child r2a on a FRESH store with --fetch (no hints)
#                 runs the light path; at child exit the serve prints
#                 TOUCHED <hex>; the gate exports the thint record
#                 (`memsnap export-thint`, see below) into the origin dir;
#                 child r2b on ANOTHER FRESH store curls the record
#                 (explicit transport — "discovery is explicit", spec
#                 Design item 4) and serves with --fetch + --hints-file.
#                 Assert: cont -> G9B_LIGHT_OK improvement >=
#                 B_R2_IMPROVE_PCT% vs r2a, bytes-adopted equality within
#                 B_R2_ADOPT_PCT% (FETCHED lines; guest page touches are
#                 not bit-exact deterministic — 9.7's recorded trickle),
#                 and a mismatch arm (r2a's thint offered to a serve of
#                 A0's different manifest -> nonzero exit, "recorded
#                 against manifest", no QEMU spawned). A --prefault arm
#                 (fresh store r2c, --fetch + --hints-file + --prefault)
#                 is EVIDENCE ONLY: resume latency vs pc.ram RSS delta
#                 reported openly, no budget.
#
#   Phase 11 gate-discovered CLI addition (this gate's prerequisite fix,
#   landed with it): the thint record is written into the SERVING store
#   at serve exit, and the export artifact is manifest-keyed (mman | mtail
#   | chunks) — so a --fetch serve on a FRESH store had no way to obtain
#   another serve's thint record (load_serve_hints reads the local store
#   only). The transport added for R2: `memsnap export-thint <hex> <store>
#   <out>` (wire form, exact-framing + checksum) and `serve --hints-file
#   <path>` (verify + adopt, then the same load_thint manifest pinning;
#   mutually exclusive with --hints). Cargo coverage: tests/memsnap.rs
#   thint_record_export_adopt_round_trip + adopt_thint_record_is_strict.
#
#   Phase 12 accommodation (2026-08-05, stamped not retconned): Phase 12
#   Track B changed the hinted warm's fetch semantics under a fetching
#   resolver — prefetch spans extend over EVERY consecutive missing
#   artifact record (hinted or not, "the Phase-11 coalescing parity" —
#   memserve.rs FetchingChunks::prefetch_span) and floor at 1019 records;
#   on a fresh store the first span runs to the artifact end (~5x the
#   Phase-11 per-slot warm's volume here; measured 2026-08-05: 39.4k
#   records/162.9 MB vs cold's 7.5k/31.2 MB). --prefetch-min-run 1 removes
#   the floor but NOT the run extension, so B_R2_ADOPT_PCT=15 (frozen
#   2026-08-04 on Phase-11 per-slot warm volume) cannot hold under any
#   flag — a miscalibration against Phase 12, stamped: the budget VALUE is
#   preserved below in its frozen form and check 13 now asserts the
#   Phase-12 invariant (hinted warm is a SUPERSET of the cold working
#   set: cold <= hinted <= artifact records) with the amplification
#   reported openly, per the Phase 12 spec ("piece-boundary amplification
#   ... reported, not budgeted away"). The no-hints arms (r2a, the
#   mismatch arm) are byte-exact Phase-11 (no hints + no --prefetch-all =
#   no prefetch work) and needed no accommodation. The big-span scheduler
#   behavior itself is gated in gate12 T2.
#
#   Modes (argv[1]; default run1):
#     run1|run2|run3  a counted pass: every check stamped GATE11_PASS /
#                     GATE11_FAIL; budgets asserted.
#     warmup          the identical pass with budget assertions RELAXED to
#                     evidence lines (GATE11_WARMUP <check> ...);
#                     correctness invariants still hard-fail. A warmup run
#                     is never a counted run. `WARMUP=1` forces the same.
#     verify          independent verification: a fresh process re-derives
#                     every check's claim from the results artifacts of
#                     run1..3 ($OUT/gate11-results/<run>/) alone —
#                     re-parses the copied guest/serve logs, recomputes
#                     deltas/ratios, re-applies the frozen budgets — and
#                     stamps GATE11_VERIFY_PASS/GATE11_VERIFY_FAIL.
#     regress         cargo test -p agentvfs + clippy -D warnings +
#                     scripts/gate9-memsnap.sh and scripts/gate9b-runcow.sh
#                     UNMODIFIED (they now exercise the default
#                     --readahead 32 on the old flow); GATE11_REGRESS_*.
#
#   Run protocol (house convention): budgets frozen in this header BEFORE
#   the counted runs from the harness's own warmup evidence; misses and
#   miscalibrations stamped with component evidence, never retconned.
#
#   Checks (GATE11_PASS/GATE11_FAIL each + summary; SKIP for the
#   conditional arm — a skip is not a failure):
#     1 parent_snapshot            capture completed, snapshot non-empty,
#                                  parent verify+workload (as gate9b)
#     2 uffd_prereq                /dev/userfaultfd probe
#     3 a0_baseline_anchors        split --hash-threads 1 wall <= 2000 ms
#                                  (inherited 9a M1 bound) and capture
#                                  <= 2000 ms; anchors recorded openly
#     4 s1_streaming_split         exec:-piped split: migrate completed,
#                                  split.rc == 0, manifest hash printed;
#                                  split-done - migrate-completed <=
#                                  B_S1_DELTA_MS
#     5 s1_streamed_store_9a       the streamed store: join full ok, two
#                                  eager children restore from the join
#                                  (start -> VERIFY_OK < 1000 ms each,
#                                  inherited 9a bound), marker sha256 ==
#                                  parent's, FS VERIFY_OK everywhere
#     6 s2_parallel_identical      manifest hashes byte-identical for
#                                  --hash-threads 1/2/4/8 and == A0's
#     7 s2_parallel_speedup        t(1)/t(8) >= B_S2_SPEEDUP_X100/100
#     8 mapped_ram_synthetic       (SKIP mapped_ram_live on this host)
#                                  cargo --test memsnap_mapped green
#     9 r1_readahead_results       ra0 vs ra32: VERIFY_OK + marker sha256
#                                  identical (== parent's)
#    10 r1_readahead_extents      extents(ra0)/extents(ra32) >=
#                                  B_R1_EXTENT_MIN_X100/100; pages(ra32)
#                                  <= pages(ra0) * PAGES_OVERSHOOT_PCT/100
#    11 r1_readahead_latency      cont -> VERIFY_OK(ra32) <= ra0 *
#                                  B_R1_LAT_PCT/100 (spawn->ready <= 4000
#                                  ms each, inherited 9b B1 bound)
#    12 r2_prefetch_gain          both children LIGHT_OK + prefix sha ==
#                                  parent's; cont -> LIGHT_OK improvement
#                                  >= B_R2_IMPROVE_PCT% vs the no-hints
#                                  cold child
#    13 r2_bytes_adopted          |fetched bytes delta| <=
#                                  B_R2_ADOPT_PCT% of the cold child's
#                                  (and records likewise)
#    14 r2_hints_mismatch_loud    hints recorded against another manifest
#                                  -> serve exits nonzero, "recorded
#                                  against manifest", no QEMU spawned
#    15 r2_prefault_evidence      prefault child LIGHT_OK; resume latency
#                                  vs pc.ram RSS delta reported (no
#                                  budget — evidence only)
#    16 leftover_processes        none after teardown
#
#   Frozen budgets (frozen 2026-08-04 from warmup evidence — two full
#   warmup passes (gate11-warmup2/4.out + gate11-results/warmup/raw.txt),
#   consistent to <2% on every timed metric):
#     B_S1_DELTA_MS=200          s1: split-done - migrate-completed was
#                                14 ms in BOTH passes (tail drain + mman +
#                                one commit; A0's serialized split: 829 /
#                                871 ms). 14x headroom; still >=3.5x under
#                                A0's split. (Warmup 1 also proved exec:
#                                works on 8.2.2 — no FIFO fallback needed.)
#     B_S2_SPEEDUP_X100=110      s2: t1/t8 measured 1.25x and 1.23x
#                                (822/660, 815/665 ms; t2 was fastest both
#                                times). FINDING, recorded openly: the
#                                hash pool's win is small on this stream —
#                                the debug-build split is parse/copy/
#                                append-bound, not blake3-bound; 8 hashers
#                                keep hashing off the single parse thread
#                                for ~1.25x. Frozen at 1.10x.
#     B_R1_EXTENT_MIN_X100=400   r1: extent collapse measured 9.43x
#                                (27,782 per-page fills -> 2,945 extents;
#                                pages 27,782 -> 32,150 = +15.7%
#                                speculative overshoot, inside the a-priori
#                                150% bound). Frozen at 4.00x for
#                                guest-touch variance.
#     B_R1_LAT_PCT=150           r1: cont->G9_VERIFY_OK 114 ms (ra0) vs
#                                115 ms (ra32) — a handful of faults either
#                                way; the bound is a not-worse band.
#     B_R2_IMPROVE_PCT=25        r2: cont->G9B_LIGHT_OK 5,014/5,011 ms
#                                cold -> 2,765/2,766 ms hinted = 44.9/44.8%
#                                both passes. Frozen at 25% (loopback
#                                noise + the spec's prefetch mutex
#                                head-of-line caveat).
#     B_R2_ADOPT_PCT=15          r2: FETCHED deltas 7.6% records / 7.6%
#                                bytes both passes (the hinted child
#                                prefetches the cold child's whole touched
#                                set; its own novel touches are the
#                                recorded 9.7-style trickle). Frozen at 15%.
#     PAGES_OVERSHOOT_PCT=150      r1 readahead speculative-fill bound
#                                  (a-priori, like 9b's economy bounds)
#
#   Environment prerequisites: /dev/kvm + /dev/userfaultfd access (probed,
#   aborts loud), qemu-system-x86_64 8.2.2 in PATH (exec: migrate URIs; no
#   mapped-ram) — QEMU_BIN=<path> overrides the binary (Phase 12 Track A),
#   mapped-ram), the /tmp/p0 fixture set (boot-workbench.rafs, vmlinuz,
#   blobs — built by scripts/gate9-memsnap.sh / build-workbench-fixture.sh
#   if missing; fixture images are NEVER deleted here).
#
# Idempotent: store11*/target11-*/cache11-*/gate11-origin are recreated
# per run; gate11-suffixed processes (and `memsnap serve` on this gate's
# stores, this gate's range-server) are swept at start; the EXIT trap
# kills everything this run started. Per-run evidence lands in
# $OUT/gate11-results/<run>/ (raw key=values + copied logs) for the
# verify mode. Logs: $OUT/gate11-guest-*.log, $OUT/gate11-serve-*.out/.log,
# $OUT/gate11-resume-*.log, snapshot $OUT/parent11.vmstate, streams
# $OUT/regen11.vmstate (full) / $OUT/light11.vmstate (page-less) /
# $OUT/regen11-s1.vmstate (from the streamed store).
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
MODE=${1:-run1}
WARMUP=${WARMUP:-0}
[[ $MODE = warmup ]] && WARMUP=1
G11_BOOTSTRAP=${G11_BOOTSTRAP:-$OUT/boot-workbench.rafs}
FORK_STR='FORK-BOUNDARY-G9-3f9c27d1'

# --- frozen budgets (header block — do not retcon; stamp misses) ---------------
# frozen 2026-08-04 from warmup evidence (two full warmup passes; see the
# header block for the measured values behind each number)
B_S1_DELTA_MS=200
B_S2_SPEEDUP_X100=110
B_R1_EXTENT_MIN_X100=400
B_R1_LAT_PCT=150
B_R2_IMPROVE_PCT=25
B_R2_ADOPT_PCT=15
PAGES_OVERSHOOT_PCT=150
# inherited sanity bounds (gate9a M1 / gate9b B1/B2 conventions, not frozen here)
B_SPLIT1_MS=2000
B_CAPTURE_MS=2000
B_EAGER_RESUME_MS=1000
B1_LAZY_MS=4000
B2_HEAVY_MS=5000
B2_COLD_MS=30000

log() { printf '\n=== %s\n' "$*" >&2; }
now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

# --- verify mode: a fresh process re-deriving claims from results artifacts ---
if [[ $MODE = verify ]]; then
  RESBASE=$OUT/gate11-results
  vpass=0; vfail=0
  vok()  { vpass=$((vpass+1)); echo "GATE11_VERIFY_PASS $1${2:+ $2}"; }
  vbad() { vfail=$((vfail+1)); echo "GATE11_VERIFY_FAIL $1${2:+ $2}"; }
  for b in B_S1_DELTA_MS B_S2_SPEEDUP_X100 B_R1_EXTENT_MIN_X100 B_R1_LAT_PCT B_R2_IMPROVE_PCT B_R2_ADOPT_PCT; do
    if [[ ${!b} = TBD ]]; then echo "GATE11_VERIFY_ABORT: budgets not frozen ($b=TBD)"; exit 1; fi
  done
  rv() { # rv <run> <key> -> value from the run's raw evidence
    sed -n "s/^G11_$2=//p" "$RESBASE/$1/raw.txt" 2>/dev/null | tail -1
  }
  verdict_of() { # verdict_of <run> <check> -> PASS|FAIL|SKIP|<empty>
    sed -n "s/^GATE11_\(PASS\|FAIL\|SKIP\) $2 .*/\1/p;s/^GATE11_\(PASS\|FAIL\|SKIP\) $2\$/\1/p" "$RESBASE/$1/raw.txt" 2>/dev/null | tail -1
  }
  pycmp() { python3 -c "import sys; sys.exit(0 if ($1) else 1)"; }
  for run in run1 run2 run3; do
    d=$RESBASE/$run
    if [[ ! -f $d/raw.txt ]]; then
      echo "GATE11_VERIFY_FAIL $run (no results artifacts at $d)"
      vfail=$((vfail+1)); continue
    fi
    # the run's own summary must have been a PASS — and only then is the
    # raw evidence complete enough to re-derive from. raw.txt is the
    # stamp stream; run-stdout.txt is the run's full stdout capture
    # (archive-ordering repair, 2026-08-04: runs 1-3's raw.txt was copied
    # before the summary stamp landed — the run's stdout capture,
    # verified a strict superset of raw.txt, supplies the line; the
    # archive step now runs summary-first, so raw.txt is self-sufficient
    # from run 4 on).
    if grep -q '^GATE11_PASS (' "$d/raw.txt" \
       || { [[ -f $d/run-stdout.txt ]] && grep -q '^GATE11_PASS (' "$d/run-stdout.txt"; }; then
      vok "$run/summary" "(run's own summary stamped PASS)"
    else
      vbad "$run/summary" "(no GATE11_PASS summary line in $d/raw.txt — run incomplete or failed; skipping its re-derivation)"
      continue
    fi
    # s1: recompute the streaming delta from the raw timestamps
    delta=$(( $(rv $run S1_SPLIT_RC_T) - $(rv $run S1_END_T) ))
    a0split=$(rv $run A0_SPLIT_MS)
    if [[ $(rv $run S1_MIG_ST) = completed && $(rv $run S1_RC) = 0 && -n $(rv $run S1_MHASH) ]] \
       && pycmp "$delta <= $B_S1_DELTA_MS" && pycmp "$delta < $a0split"; then
      vok "$run/s1_streaming_split" "(re-derived delta=${delta}ms <= $B_S1_DELTA_MS; A0 split=${a0split}ms)"
    else
      vbad "$run/s1_streaming_split" "(delta=${delta}ms a0=${a0split}ms rc=$(rv $run S1_RC) st=$(rv $run S1_MIG_ST))"
    fi
    # s2: hash equality + speedup from the raw evidence
    h0=$(rv $run MHASH); h1=$(rv $run S2_HASH_1); h2=$(rv $run S2_HASH_2)
    h4=$(rv $run S2_HASH_4); h8=$(rv $run S2_HASH_8)
    t1=$(rv $run S2_MS_1); t8=$(rv $run S2_MS_8)
    if [[ -n $h0 && $h1 = "$h0" && $h2 = "$h0" && $h4 = "$h0" && $h8 = "$h0" ]]; then
      vok "$run/s2_parallel_identical" "(hashes identical across N=1/2/4/8 and == A0's ${h0:0:12}…)"
    else
      vbad "$run/s2_parallel_identical" "(h0=$h0 h1=$h1 h2=$h2 h4=$h4 h8=$h8)"
    fi
    if pycmp "$t1 * 100 / $t8 >= $B_S2_SPEEDUP_X100"; then
      vok "$run/s2_parallel_speedup" "(t1=${t1}ms t8=${t8}ms speedup=$(python3 -c "print(f'{$t1/$t8:.2f}')")x >= $(python3 -c "print(f'{$B_S2_SPEEDUP_X100/100:.2f}')")x)"
    else
      vbad "$run/s2_parallel_speedup" "(t1=${t1}ms t8=${t8}ms < budget)"
    fi
    # s3: the skip/pass stamps exist as recorded
    if [[ $(verdict_of $run mapped_ram_live) = SKIP && $(verdict_of $run mapped_ram_synthetic) = PASS ]]; then
      vok "$run/mapped_ram" "(SKIP live + PASS synthetic as recorded)"
    elif [[ $(verdict_of $run mapped_ram_live) = PASS ]]; then
      vok "$run/mapped_ram" "(live arm PASS as recorded)"
    else
      vbad "$run/mapped_ram" "(stamps missing: live=$(verdict_of $run mapped_ram_live) synth=$(verdict_of $run mapped_ram_synthetic))"
    fi
    # r1: re-derive marker equality from the COPIED guest logs + ratios from SERVED
    psha=$(sed -n 's/^G9_MARKER_SHA=//p' "$d/gate11-guest-parent.log" 2>/dev/null | head -1 | tr -d '\r')
    ra_ok=1
    for t in r1a r1b; do
      grep -q 'G9_MARKER_OK sha='"$psha" "$d/gate11-guest-$t.log" 2>/dev/null || ra_ok=0
      grep -q G9_VERIFY_OK "$d/gate11-guest-$t.log" 2>/dev/null || ra_ok=0
    done
    e0=$(rv $run R1_EXTENTS_0); e32=$(rv $run R1_EXTENTS_32)
    b20=$(rv $run R1_B2_0); b232=$(rv $run R1_B2_32)
    p0=$(rv $run R1_PAGES_0); p32=$(rv $run R1_PAGES_32)
    [[ $ra_ok = 1 && -n $psha ]] \
      && vok "$run/r1_readahead_results" "(re-grepped copied logs: both children MARKER_OK sha == parent's ${psha:0:12}… + VERIFY_OK)" \
      || vbad "$run/r1_readahead_results" "(re-grep failed; psha=$psha)"
    pycmp "$e0 * 100 / $e32 >= $B_R1_EXTENT_MIN_X100" && pycmp "$p32 * 100 <= $p0 * $PAGES_OVERSHOOT_PCT" \
      && vok "$run/r1_readahead_extents" "(extents $e0 -> $e32 ($(python3 -c "print(f'{$e0/$e32:.1f}')")x collapse), pages $p0 -> $p32)" \
      || vbad "$run/r1_readahead_extents" "(extents $e0 -> $e32, pages $p0 -> $p32)"
    pycmp "$b232 * 100 <= $b20 * $B_R1_LAT_PCT" \
      && vok "$run/r1_readahead_latency" "(cont->VERIFY_OK ra0=${b20}ms ra32=${b232}ms)" \
      || vbad "$run/r1_readahead_latency" "(ra0=${b20}ms ra32=${b232}ms)"
    # r2: improvement + adoption equality + mismatch, all from raw evidence
    c1=$(rv $run R2_B2_COLD); c2=$(rv $run R2_B2_HINTS)
    fa=$(rv $run R2_FETCH_BYTES_COLD); fb=$(rv $run R2_FETCH_BYTES_HINTS)
    ra2=$(rv $run R2_FETCH_REC_COLD); rb2=$(rv $run R2_FETCH_REC_HINTS)
    psha2=$(sed -n 's/^G9B_PREFIX_SHA=//p' "$d/gate11-guest-parent.log" 2>/dev/null | head -1 | tr -d '\r')
    lt_ok=1
    for t in r2a r2b; do
      grep -q 'G9B_LIGHT_OK sha='"$psha2" "$d/gate11-guest-$t.log" 2>/dev/null || lt_ok=0
    done
    [[ $lt_ok = 1 && -n $psha2 ]] \
      && pycmp "($c1 - $c2) * 100 / $c1 >= $B_R2_IMPROVE_PCT" \
      && vok "$run/r2_prefetch_gain" "(cold=${c1}ms hints=${c2}ms ($(python3 -c "print(f'{($c1-$c2)*100/$c1:.0f}')")% faster); prefix sha re-grepped == parent's)" \
      || vbad "$run/r2_prefetch_gain" "(cold=${c1}ms hints=${c2}ms lt_ok=$lt_ok)"
    # Phase-12 form (2026-08-05, stamped in the header): superset invariant,
    # not the frozen Phase-11 volume equality.
    artrec=$(( $(rv $run R2_ARTIFACT_BYTES) / 4126 ))
    pycmp "$fb > 0 and $fa > 0 and $rb2 >= $ra2 and $rb2 <= $artrec" \
      && vok "$run/r2_bytes_adopted" "(Phase-12 superset: cold $ra2 <= hints $rb2 <= $artrec artifact records; bytes $fa -> $fb; amplification reported by the run)" \
      || vbad "$run/r2_bytes_adopted" "(bytes $fa -> $fb, records $ra2 -> $rb2, artifact $artrec)"
    if [[ $(rv $run R2_MISMATCH_RC) != 0 && -n $(rv $run R2_MISMATCH_RC) ]] \
       && grep -q 'recorded against manifest' "$d/gate11-mismatch.err" 2>/dev/null; then
      vok "$run/r2_hints_mismatch_loud" "(rc=$(rv $run R2_MISMATCH_RC), stderr names the manifest mismatch)"
    else
      vbad "$run/r2_hints_mismatch_loud" "(rc=$(rv $run R2_MISMATCH_RC))"
    fi
    # r1/r2 serve-side TOUCHED records present in the copied serve outs
    t_ok=1
    for t in r1a r1b r2a r2b r2c; do
      grep -q '^TOUCHED ' "$d/gate11-serve-$t.out" 2>/dev/null || t_ok=0
    done
    [[ $t_ok = 1 ]] && vok "$run/touched_records" "(TOUCHED <hex> in all five serve outs)" \
      || vbad "$run/touched_records" "(missing TOUCHED line)"
    # prefault evidence presence
    if grep -q 'G9B_LIGHT_OK' "$d/gate11-guest-r2c.log" 2>/dev/null && [[ -n $(rv $run R2_PREFAULT_RSS) ]]; then
      vok "$run/r2_prefault_evidence" "(LIGHT_OK + RSS=$(rv $run R2_PREFAULT_RSS)B recorded)"
    else
      vbad "$run/r2_prefault_evidence" "(incomplete)"
    fi
  done
  echo
  if [[ $vfail = 0 && $vpass -gt 0 ]]; then
    echo "GATE11_VERIFY_PASS (3 runs re-derived from $RESBASE/{run1,run2,run3}: s1 deltas, s2 hash equality + speedups, r1 marker/extents/latency, r2 gain/adoption/mismatch/touched, prefault evidence — all budgets re-applied from the frozen header)"
    exit 0
  fi
  echo "GATE11_VERIFY_FAIL ($vpass passed, $vfail failed)"
  exit 1
fi

# --- regress mode: cargo tests + clippy + gates 9a/9b unmodified ----------------
if [[ $MODE = regress ]]; then
  rpass=0; rfail=0
  rok()  { rpass=$((rpass+1)); echo "GATE11_REGRESS_PASS $1${2:+ $2}"; }
  rbad() { rfail=$((rfail+1)); echo "GATE11_REGRESS_FAIL $1${2:+ $2}"; }
  cd "$ROOT"
  log "regress: cargo test -p agentvfs"
  tlog=$OUT/gate11-regress-cargo.log
  if cargo test -p agentvfs > "$tlog" 2>&1; then
    n=$(grep -oE '[0-9]+ passed' "$tlog" | awk '{s+=$1} END {print s}')
    rok cargo_test "($n passed, 0 failed)"
  else
    rbad cargo_test "(see $tlog)"
  fi
  log "regress: cargo clippy -p agentvfs -- -D warnings"
  if cargo clippy -p agentvfs -- -D warnings > "$OUT/gate11-regress-clippy.log" 2>&1; then
    rok clippy "(clean)"
  else
    rbad clippy "(see $OUT/gate11-regress-clippy.log)"
  fi
  for g in gate9-memsnap gate9b-runcow; do
    log "regress: scripts/$g.sh UNMODIFIED (default --readahead 32 on the old flow)"
    if OUT=$OUT bash "$ROOT/scripts/$g.sh" > "$OUT/gate11-regress-$g.log" 2>&1; then
      line=$(grep -E '^GATE9B?_PASS \(' "$OUT/gate11-regress-$g.log" | tail -1)
      rok "$g" "($line)"
    else
      tail -5 "$OUT/gate11-regress-$g.log" >&2 || true
      rbad "$g" "(see $OUT/gate11-regress-$g.log)"
    fi
  done
  echo
  if [[ $rfail = 0 ]]; then
    echo "GATE11_REGRESS_PASS (cargo test + clippy + gate9 + gate9b)"
    exit 0
  fi
  echo "GATE11_REGRESS_FAIL ($rpass passed, $rfail failed)"
  exit 1
fi

# === counted / warmup pass =====================================================
RUN=$MODE
[[ $WARMUP = 1 ]] && RUN=warmup
RES=$OUT/gate11-results/$RUN
RAW=$OUT/gate11-raw-$RUN.txt

if [[ $WARMUP != 1 ]]; then
  for b in B_S1_DELTA_MS B_S2_SPEEDUP_X100 B_R1_EXTENT_MIN_X100 B_R1_LAT_PCT B_R2_IMPROVE_PCT B_R2_ADOPT_PCT; do
    if [[ ${!b} = TBD ]]; then
      echo "GATE11_ABORT: budgets not frozen ($b=TBD) — run '$0 warmup' first and freeze the header" >&2
      exit 1
    fi
  done
fi

STORE=$OUT/store11
S1_STORE=$OUT/store11-s1
VMSTATE=$OUT/parent11.vmstate
REGEN=$OUT/regen11.vmstate
LIGHT=$OUT/light11.vmstate
S1_REGEN=$OUT/regen11-s1.vmstate
QMPY=$OUT/gate11-qmp.py
ORIGIN=$OUT/gate11-origin
TARGET_A=$OUT/target11-a
TARGET_B=$OUT/target11-b
TARGET_C=$OUT/target11-c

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

P_NY=""; P_Q=""; RSV=""
declare -a C_NY C_Q C_SRV
declare -A SRV_PID QEMU_PID
cleanup() {
  for p in "${C_Q[@]:-}"; do kill_pid "$p"; done
  for p in "${QEMU_PID[@]:-}"; do kill_pid "$p"; done
  for p in "${C_SRV[@]:-}"; do kill_pid "$p"; done
  for p in "${SRV_PID[@]:-}"; do kill_pid "$p"; done
  kill_pid "$P_Q"
  kill_pid "$RSV"
  for p in "${C_NY[@]:-}"; do kill_pid "$p"; done
  kill_pid "$P_NY"
  P_NY=""; P_Q=""; RSV=""; C_NY=(); C_Q=(); C_SRV=(); SRV_PID=(); QEMU_PID=()
}
trap cleanup EXIT

# --- 1. builds + fixture + kernel + stray sweep --------------------------------
log "building vendored nydusd + memsnap"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
cargo build --bin memsnap --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd
memsnap=$ROOT/target/debug/memsnap
"$ROOT/scripts/build-workbench-fixture.sh"

if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# sweep leftovers from previous gate11 runs (patterns are gate11-specific)
pkill -f 'nydusd-gate11-|vhost11-|api11-|qmp11-|tty11-' 2>/dev/null || true
pkill -f 'memsnap serve .*store11|memsnap serve .*target11' 2>/dev/null || true
pkill -f 'range-server.py.*gate11-origin' 2>/dev/null || true
sleep 0.5
pkill -9 -f 'nydusd-gate11-|vhost11-|api11-|qmp11-|tty11-' 2>/dev/null || true
pkill -9 -f 'memsnap serve .*store11|memsnap serve .*target11' 2>/dev/null || true
pkill -9 -f 'range-server.py.*gate11-origin' 2>/dev/null || true

rm -rf "$STORE" "$S1_STORE" "$OUT"/store11-s2-1 "$OUT"/store11-s2-2 "$OUT"/store11-s2-4 "$OUT"/store11-s2-8 \
       "$OUT"/store11-mapped "$OUT"/store11-child-* "$TARGET_A" "$TARGET_B" "$TARGET_C" "$ORIGIN" \
       "$OUT"/cache11-parent "$OUT"/cache11-*
rm -f "$OUT"/vhost11-*.sock "$OUT"/api11-*.sock "$OUT"/qmp11-*.sock "$OUT"/tty11-*.sock \
      "$OUT"/gate11-guest-*.log "$OUT"/gate11-nydusd-*.log "$OUT"/gate11-qemu-*.err \
      "$OUT"/gate11-resume-*.log "$OUT"/gate11-serve-*.out "$OUT"/gate11-serve-*.log \
      "$OUT"/nydusd-gate11-*.json "$OUT"/ready11-* "$VMSTATE" "$REGEN" "$LIGHT" "$S1_REGEN" \
      "$OUT"/parent11-mapped.vmstate "$OUT"/regen11-mapped.vmstate "$OUT"/light11-mapped.vmstate \
      "$OUT"/gate11-s1-mhash.out "$OUT"/gate11-s1-split.log "$OUT"/gate11-s1-split.rc "$OUT"/gate11-s1-join.err \
      "$OUT"/gate11-thint-*.bin "$OUT"/gate11-mismatch.* "$OUT"/gate11-caps.json \
      "$OUT"/gate11-origin.port "$OUT"/gate11-origin.log
mkdir -p "$RES"
rm -f "$RES"/* "$RAW"

# --- 2. pass/fail machinery ------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="parent_snapshot uffd_prereq a0_baseline_anchors s1_streaming_split s1_streamed_store_9a s2_parallel_identical s2_parallel_speedup mapped_ram_synthetic r1_readahead_results r1_readahead_extents r1_readahead_latency r2_prefetch_gain r2_bytes_adopted r2_hints_mismatch_loud r2_prefault_evidence leftover_processes"
stamp() { echo "$*" | tee -a "$RAW"; }
ok()  { pass=$((pass+1)); seen="$seen $1"; stamp "GATE11_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; stamp "GATE11_FAIL $1${2:+ $2}"; }
skip() { seen="$seen $1"; stamp "GATE11_SKIP $1${2:+ $2}"; }
ev()  { stamp "G11_$1=$2"; }
# judge <check> <corr_ok> <budget_ok> <evidence>: warmup relaxes budgets to
# evidence lines; correctness failures are real in every mode.
judge() { # judge <check> <corr:0/1> <budget:0/1> <evidence>
  local c=$1 corr=$2 bud=$3 evd=$4
  if [[ $WARMUP = 1 ]]; then
    if [[ $corr = 1 ]]; then
      stamp "GATE11_WARMUP $c $evd"
    else
      bad "$c" "(correctness: $evd)"
    fi
    return 0
  fi
  if [[ $corr = 1 && $bud = 1 ]]; then ok "$c" "$evd"; else bad "$c" "$evd"; fi
}

summary() {
  echo
  echo "guest logs:  $OUT/gate11-guest-*.log (copies in $RES)"
  echo "serve logs:  $OUT/gate11-serve-*.out/.log"
  echo "snapshot:    $VMSTATE (regen: $REGEN; light: $LIGHT; s1: $S1_REGEN)"
  if [[ $fail = 0 && ( $pass -gt 0 || $WARMUP = 1 ) ]]; then
    local word=PASS rc=0
    [[ $WARMUP = 1 ]] && word=WARMUP
    stamp "GATE11_${word} (16 checks; a0 capture=${CAPTURE_MS}ms split=${SPLIT1_MS}ms; s1 delta=${S1_DELTA}ms total=${S1_TOTAL}ms; s2 speedup=${S2_SPEEDUP}x; r1 extents ${R1_EXT_0}->${R1_EXT_32} B2 ${R1_B2_0}->${R1_B2_32}ms; r2 cold=${R2_B2A}ms hints=${R2_B2B}ms adopt ${R2_FBA}->${R2_FBB}B; run=$RUN)"
    return $rc
  fi
  stamp "GATE11_FAIL ($pass passed, $fail failed; run=$RUN)"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE11_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

CAPTURE_MS="?"; SNAP_BYTES="?"; SPLIT1_MS="?"; S1_DELTA="?"; S1_TOTAL="?"
S2_SPEEDUP="?"; R1_EXT_0="?"; R1_EXT_32="?"; R1_B2_0="?"; R1_B2_32="?"
R2_B2A="?"; R2_B2B="?"; R2_FBA="?"; R2_FBB="?"

# --- 3. helpers --------------------------------------------------------------------
wait_grep() { # <file> <pattern> <timeout-s> -> rc 0 when the pattern appears
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}
# float compare via python (integer-scaled arithmetic elsewhere)
pyle() { python3 -c "import sys; sys.exit(0 if ($1) <= ($2) else 1)"; }
pyge() { python3 -c "import sys; sys.exit(0 if ($1) >= ($2) else 1)"; }
pyf() { python3 -c "print(f'{$1:.2f}')"; }
bx() { # bx <x100-budget>: display an x100-scaled budget (TBD-safe)
  if [[ $1 = TBD ]]; then echo TBD; else python3 -c "print(f'{$1/100:.2f}')"; fi
}

# --- QMP driver (gate9b's capture/cont_go + gate9's resume + a caps probe) -----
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

def cmd_capture(qsock, uri, tty, goline, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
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
    if st == 'completed':
        send_go(tty, goline)
        print('GO_SENT=1')
        return 0
    try:
        send_go(tty, goline)
    except Exception:
        pass
    return 1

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
        elif sys.argv[1] == 'resume':
            rc = cmd_resume(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5])
        elif sys.argv[1] == 'cont_go':
            rc = cmd_cont_go(sys.argv[2], sys.argv[3], sys.argv[4])
        elif sys.argv[1] == 'caps':
            rc = cmd_caps(sys.argv[2])
        else:
            sys.stderr.write('usage: qmp.py capture|resume|cont_go|caps ...\n')
            rc = 2
    except Exception as e:
        print('DRIVER_ERROR=%s' % e)
        rc = 1
    sys.exit(rc)
PY

# --- 4. guest initramfs (ONE image — parent and children run identical code) -------
# gate9b's init verbatim: heavy path (GO) = verify + full 64 MiB marker +
# workload + 32 MiB dirty; light path (GOL) = verify + 1 MiB marker-prefix
# sha + tiny workload. Cooperative boundary over ttyS1.
rm -rf "$OUT/irfs11"; mkdir -p "$OUT/irfs11"
cat > "$OUT/irfs11/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G9_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs

# --- small setup workload (pre-fork state) ---
mkdir -p $V/setup
echo setup-a > $V/setup/a
echo setup-b > $V/setup/b
head -c 64 /dev/zero | tr '\0' 'S' > $V/setup/c
mkdir -p $V/shared
tar -C $V/shared -xf /bench/bench.tar
EXPECT='FORK-BOUNDARY-G9-3f9c27d1'
echo "$EXPECT" > $V/F
exec 8< $V/F
# --- RAM fidelity marker: 64 MiB in guest RAM; the full sha proves the heavy
# child's fault path; the 1 MiB prefix sha is the light child's proof ---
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

# --- post-resume verification (both paths) ---
got_fd=$(dd bs=4096 count=1 <&8 2>/dev/null | tr -d '\r\n')
got_new=$(cat $V/F 2>/dev/null | tr -d '\r\n')
if [ "$got_fd" = "$EXPECT" ] && [ "$got_new" = "$EXPECT" ]; then
  echo G9_VERIFY_OK
else
  echo "G9_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi

if [ "$MODE" = "GOL" ]; then
  # light path (GOL): touch only the marker's first 1 MiB + a tiny workload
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

# --- heavy path (parent + r1 children + s1 eager children) ---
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
mkdir -p "$OUT/irfs11"/{bin,proc,sys,dev,mnt,bench,lib/modules}
cp "$(command -v busybox)" "$OUT/irfs11/bin/busybox"
cp "$WORK/bench.tar" "$OUT/irfs11/bench/"
( cd "$OUT/irfs11/bin" && for f in $(./busybox --list); do
    [[ $f = busybox ]] && continue
    ln -sf busybox "$f"
  done )
ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
case "$ko" in
  *.zst) zstd -dq -c "$ko" > "$OUT/irfs11/lib/modules/virtiofs.ko" ;;
  *.xz)  xz -dc "$ko" > "$OUT/irfs11/lib/modules/virtiofs.ko" ;;
  *.gz)  gzip -dc "$ko" > "$OUT/irfs11/lib/modules/virtiofs.ko" ;;
  *)     cp "$ko" "$OUT/irfs11/lib/modules/virtiofs.ko" ;;
esac
chmod +x "$OUT/irfs11/init"
( cd "$OUT/irfs11" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs11.cpio.gz" )

# --- 5. daemon + guest starters -----------------------------------------------------
LAST_DAEMON_PID=""
start_daemon() { # <tag> <store> [parent_store]; sets LAST_DAEMON_PID
  local tag=$1 store=$2 parent=${3:-}
  local nlog=$OUT/gate11-nydusd-$tag.log
  local extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$OUT/nydusd-gate11-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache11-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
  rm -f "$OUT/vhost11-$tag.sock" "$OUT/api11-$tag.sock"
  : > "$nlog"
  ( umask 077; exec "$nydusd" virtiofs --sock "$OUT/vhost11-$tag.sock" --rlimit-nofile 0 \
      --apisock "$OUT/api11-$tag.sock" --log-file "$nlog" \
      --config "$OUT/nydusd-gate11-$tag.json" --bootstrap "$G11_BOOTSTRAP" ) &
  LAST_DAEMON_PID=$!
  for _ in $(seq 100); do [[ -S $OUT/vhost11-$tag.sock && -S $OUT/api11-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost11-$tag.sock || ! -S $OUT/api11-$tag.sock ]]; then
    tail -20 "$nlog" >&2 || true
    abort_run "nydusd ($tag) never created its sockets; see $nlog"
  fi
}

# the migration-identical machine config shared by parent and children;
# QEMU_BIN overrides the binary (Phase 12 Track A). Unset = PATH lookup,
# no behavior change.
# WARNING (2026-08-05, Gate 12 finding): this script's dormant S3 arm
# captures mapped-ram at the post-GO2 shell, so its restored child would
# never print VERIFY_OK — do NOT run this script with QEMU_BIN set to a
# mapped-ram-capable QEMU (≥9.0, e.g. the vendored 11.0.91 build); Gate
# 12's T1 arm supersedes S3 for the live mapped-ram claim.
QEMU_BIN=${QEMU_BIN:-qemu-system-x86_64}
QEMU_BASE=( -m 512 -smp 2 -display none -monitor none -no-reboot
  -enable-kvm -cpu host
  -object memory-backend-memfd,id=mem,size=512M,share=on
  -numa node,memdev=mem
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs11.cpio.gz"
  -append "console=ttyS0 rdinit=/init" )

boot_parent() {
  local glog=$OUT/gate11-guest-parent.log
  "$QEMU_BIN" "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost11-parent.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty11-parent.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp11-parent.sock,server=on,wait=off" \
    > "$OUT/gate11-qemu-parent.err" 2>&1 &
  P_Q=$!
  wait_grep "$glog" G9_BOUNDARY_READY 60 && return 0
  tail -30 "$glog" >&2 || true
  tail -20 "$OUT/gate11-qemu-parent.err" >&2 || true
  return 1
}

# a fresh store root for memsnap (MemStore::open wants the pack-layout
# version file; serve --fetch creates its own target this way too)
fresh_store() { # <path>
  rm -rf "$1"
  mkdir -p "$1"
  printf '2\n' > "$1/version"
}

# cont + GO a lazy child, wait for a guest marker, report cont->marker ms.
# resume_child <tag> <go-line> <marker> <timeout-s>; sets B2_MS.
resume_child() {
  local tag=$1 goline=$2 marker=$3 timeout=$4
  python3 "$QMPY" cont_go "$OUT/qmp11-$tag.sock" "$OUT/tty11-$tag.sock" "$goline" \
    > "$OUT/gate11-resume-$tag.log" 2>&1 || {
    cat "$OUT/gate11-resume-$tag.log" >&2
    abort_run "cont_go $tag failed"
  }
  local cont_t
  cont_t=$(sed -n 's/^CONT_T=//p' "$OUT/gate11-resume-$tag.log" | tail -1)
  wait_grep "$OUT/gate11-guest-$tag.log" "$marker" "$timeout" || {
    tail -30 "$OUT/gate11-guest-$tag.log" >&2 || true
    echo "--- serve log" >&2; tail -10 "$OUT/gate11-serve-$tag.log" >&2 || true
    abort_run "$tag never printed $marker"
  }
  B2_MS=$(( $(now_ms) - cont_t ))
  echo "G11_RESUME $tag cont->$marker ${B2_MS}ms" >&2
}

served_field() { # <tag> <field> -> value from the SERVED line of the .out
  grep '^SERVED ' "$OUT/gate11-serve-$1.out" 2>/dev/null | tail -1 | grep -oE "$2=[0-9]+" | tail -1 | cut -d= -f2 || true
}
fetched_field() { # <tag> <field> -> value from the FETCHED line of the .out
  grep '^FETCHED ' "$OUT/gate11-serve-$1.out" 2>/dev/null | tail -1 | grep -oE "$2=[0-9]+" | tail -1 | cut -d= -f2 || true
}
touched_hash() { # <tag> -> hex from the TOUCHED line
  sed -n 's/^TOUCHED //p' "$OUT/gate11-serve-$1.out" 2>/dev/null | tail -1 | tr -d '\r'
}

# pc_ram_rss <pid> -> bytes: Rss of the child's main-RAM memfd VMA(s) (9b idiom)
pc_ram_rss() {
  python3 - "$1" <<'PYEOF'
import sys
total = 0
cur = False
try:
    for line in open(f'/proc/{sys.argv[1]}/smaps'):
        head = line.split()[0]
        if '-' in head and all(c in '0123456789abcdef-' for c in head):
            a, b = head.split('-')
            cur = (int(b, 16) - int(a, 16) == 536870912) and 'memfd' in line
        elif line.startswith('Rss:') and cur:
            total += int(line.split()[1])
except FileNotFoundError:
    pass
print(total * 1024)
PYEOF
}

# --- 6. parent boot -----------------------------------------------------------------
log "phase 1: parent daemon + guest to the cooperative boundary"
start_daemon parent "$STORE"; P_NY=$LAST_DAEMON_PID
boot_parent || abort_run "parent never reached G9_BOUNDARY_READY; $OUT/gate11-guest-parent.log"

# --- uffd environment prerequisite (before any lazy child is booted) ---------------
log "phase 1: uffd prerequisite probe"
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
if uffd_probe; then
  judge uffd_prereq 1 1 "(/dev/userfaultfd accessible — injected USERFAULTFD_IOC_NEW will succeed)"
else
  judge uffd_prereq 0 0 "(/dev/userfaultfd not accessible; run: sudo chmod 0666 /dev/userfaultfd — or set vm.unprivileged_userfaultfd=1)"
  abort_run "uffd prerequisite missing"
fi

# --- S1: streamed split via exec: pipe (capture 1, AT the cooperative boundary) ------
# Every child-restored snapshot must be captured at the GO (first) boundary:
# a capture at the GO2 boundary restores a guest that already printed its
# verify/marker lines into the PARENT's console, so a restored child never
# re-prints them (warmup 1 finding — the restore itself was fine). The
# streamed capture is therefore the FIRST capture; A0's legacy file:
# capture follows at the GO2 boundary (its split/join/children-free anchors
# and S2's re-splits do not care which boundary the stream came from).
log "phase 1 (S1): QMP stop -> migrate exec:'memsnap split -' -> completed -> cont (+GO 0)"
fresh_store "$S1_STORE"
S1_MHASH_OUT=$OUT/gate11-s1-mhash.out
S1_SPLIT_LOG=$OUT/gate11-s1-split.log
S1_SPLIT_RC=$OUT/gate11-s1-split.rc
S1_URI="exec:$memsnap split - $S1_STORE > $S1_MHASH_OUT 2> $S1_SPLIT_LOG; echo \$? > $S1_SPLIT_RC"
echo "G11_S1 uri=$S1_URI" >&2
cap1_out=$(python3 "$QMPY" capture "$OUT/qmp11-parent.sock" "$S1_URI" "$OUT/tty11-parent.sock" "GO 0" 120) || cap1_rc=1
cap1_rc=${cap1_rc:-0}
echo "$cap1_out" | sed 's/^/G11_S1_CAPTURE /' >&2
S1_MIG_ST=$(echo "$cap1_out" | sed -n 's/^MIGRATE_STATUS=//p')
S1_STOP_T=$(echo "$cap1_out" | sed -n 's/^STOP_T=//p')
S1_END_T=$(echo "$cap1_out" | sed -n 's/^END_T=//p')
S1_CAPTURE_MS=$((S1_END_T - S1_STOP_T))
# poll for the split's exit record (the pipe drained + commit done)
S1_SPLIT_RC_T=""
for _ in $(seq 1500); do
  [[ -f $S1_SPLIT_RC ]] && { S1_SPLIT_RC_T=$(now_ms); break; }
  sleep 0.02
done
if [[ -z $S1_SPLIT_RC_T ]]; then
  cat "$S1_SPLIT_LOG" >&2 2>/dev/null || true
  abort_run "S1: no split.rc after 30s (migrate status $S1_MIG_ST; split log above)"
fi
S1_RC=$(cat "$S1_SPLIT_RC" 2>/dev/null || echo "?")
S1_MHASH=$(cat "$S1_MHASH_OUT" 2>/dev/null | tr -d '\r\n ' || true)
S1_DELTA=$((S1_SPLIT_RC_T - S1_END_T))
S1_TOTAL=$((S1_SPLIT_RC_T - S1_STOP_T))
ev S1_MIG_ST "$S1_MIG_ST"
ev S1_RC "$S1_RC"
ev S1_MHASH "$S1_MHASH"
ev S1_CAPTURE_MS "$S1_CAPTURE_MS"
ev S1_END_T "$S1_END_T"
ev S1_SPLIT_RC_T "$S1_SPLIT_RC_T"
ev S1_DELTA_MS "$S1_DELTA"
ev S1_TOTAL_MS "$S1_TOTAL"
echo "G11_S1 migrate_status=$S1_MIG_ST rc=$S1_RC capture=${S1_CAPTURE_MS}ms delta=${S1_DELTA}ms (split-done - migrate-completed) stop->split-done=${S1_TOTAL}ms manifest=$S1_MHASH" >&2

# check 4: s1_streaming_split (budget compared against A0's split, measured below)
s1_corr=1
[[ $cap1_rc = 0 && $S1_MIG_ST = completed && $S1_RC = 0 && -n $S1_MHASH ]] || s1_corr=0

# --- the streamed store's 9a check set (join + eager children + marker + FS) --------
# The parent runs its post-GO heavy path concurrently (gate9's overlap);
# the eager children wait for its dirty print so their timing evidence gets
# a quiet box (the parent then sits idle at the GO2 read until A0).
log "phase 2 (S1): join full from the streamed store; two eager children restore from it"
wait_grep "$OUT/gate11-guest-parent.log" G9B_DIRTY_DONE 90 || abort_run "parent never printed G9B_DIRTY_DONE"
t0=$(now_ms)
S1_JOIN_OK=1
"$memsnap" join "$S1_MHASH" "$S1_STORE" "$S1_REGEN" 2>"$OUT/gate11-s1-join.err" || S1_JOIN_OK=0
S1_JOIN_MS=$(( $(now_ms) - t0 ))
S1_REGEN_BYTES=$(stat -c %s "$S1_REGEN" 2>/dev/null || echo 0)
ev S1_JOIN_MS "$S1_JOIN_MS"
ev S1_REGEN_BYTES "$S1_REGEN_BYTES"
# the page-less stream (R1/R2 lazy children) + the R2 export artifact, both
# from the streamed store before any serve touches it
"$memsnap" join --light mem "$S1_MHASH" "$S1_STORE" "$LIGHT" || abort_run "memsnap join --light failed (rc=$?)"
LIGHT_BYTES=$(stat -c %s "$LIGHT" 2>/dev/null || echo 0)
ev S1_LIGHT_BYTES "$LIGHT_BYTES"
mkdir -p "$ORIGIN"
t0=$(now_ms)
"$memsnap" export "$S1_MHASH" "$S1_STORE" "$ORIGIN/snap-$S1_MHASH" || abort_run "memsnap export failed (rc=$?)"
EXPORT_MS=$(( $(now_ms) - t0 ))
ART_BYTES=$(stat -c %s "$ORIGIN/snap-$S1_MHASH" 2>/dev/null || echo 0)
ev R2_EXPORT_MS "$EXPORT_MS"
ev R2_ARTIFACT_BYTES "$ART_BYTES"
echo "G11_S1 join=${S1_JOIN_MS}ms regen=${S1_REGEN_BYTES}B light=${LIGHT_BYTES}B export=${EXPORT_MS}ms artifact=${ART_BYTES}B" >&2

declare -a S1_RMS
for k in 1 2; do
  start_daemon "s1c$k" "$OUT/store11-child-s1c$k" "$STORE"; C_NY+=($LAST_DAEMON_PID)
done
for k in 1 2; do
  TQ_NOW=$(now_ms)
  "$QEMU_BIN" "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost11-s1c$k.sock" \
    -serial "file:$OUT/gate11-guest-s1c$k.log" \
    -serial "unix:$OUT/tty11-s1c$k.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp11-s1c$k.sock,server=on,wait=off" \
    -incoming "file:$S1_REGEN" -S \
    > "$OUT/gate11-qemu-s1c$k.err" 2>&1 &
  QEMU_PID[s1c$k]=$!
  python3 "$QMPY" resume "$OUT/qmp11-s1c$k.sock" "$OUT/tty11-s1c$k.sock" "GO 10$k" 120 \
    > "$OUT/gate11-resume-s1c$k.log" 2>&1 || abort_run "resume s1c$k failed; $(cat "$OUT/gate11-resume-s1c$k.log")"
  wait_grep "$OUT/gate11-guest-s1c$k.log" G9_VERIFY_OK 30 || {
    tail -20 "$OUT/gate11-guest-s1c$k.log" >&2 || true
    abort_run "s1c$k never printed G9_VERIFY_OK (restored from the streamed store's join)"
  }
  S1_RMS[$k]=$(( $(now_ms) - TQ_NOW ))
  echo "G11_S1_CHILD s1c$k start->VERIFY_OK ${S1_RMS[$k]}ms" >&2
  wait_grep "$OUT/gate11-guest-s1c$k.log" G9_MARKER_OK 60 || abort_run "s1c$k never recomputed the marker"
  wait_grep "$OUT/gate11-guest-s1c$k.log" G9_WORKLOAD_DONE 60 || abort_run "s1c$k never finished its workload"
done
ev S1_CHILD1_MS "${S1_RMS[1]}"
ev S1_CHILD2_MS "${S1_RMS[2]}"

p_sha=$(sed -n 's/^G9_MARKER_SHA=//p' "$OUT/gate11-guest-parent.log" | head -1 | tr -d '\r')

# check 1: parent_snapshot (the boundary capture + the parent's own verify path)
p_vfail=$(grep G9_VERIFY_FAIL "$OUT/gate11-guest-parent.log" 2>/dev/null || true)
if [[ -z $p_vfail && $S1_MIG_ST = completed && -n $S1_MHASH ]]; then
  judge parent_snapshot 1 1 "(boundary capture completed in ${S1_CAPTURE_MS}ms (streamed); parent cont'ed and verified + finished its workload)"
else
  judge parent_snapshot 0 0 "(status=$S1_MIG_ST ${p_vfail:-parent markers missing})"
fi

# check 5: s1_streamed_store_9a
s1a_corr=1; s1a_bud=1; s1a_why=""
[[ $S1_JOIN_OK = 1 && $S1_REGEN_BYTES -gt 0 && $LIGHT_BYTES -gt 0 && $ART_BYTES -gt 0 ]] || { s1a_corr=0; s1a_why="join/light/export from the streamed store failed (see gate11-s1-join.err)"; }
for k in 1 2; do
  g=$OUT/gate11-guest-s1c$k.log
  grep -q G9_VERIFY_OK "$g" 2>/dev/null || { s1a_corr=0; s1a_why="$s1a_why s1c$k:no-VERIFY_OK"; }
  grep -q G9_VERIFY_FAIL "$g" 2>/dev/null && { s1a_corr=0; s1a_why="$s1a_why s1c$k:VERIFY_FAIL"; }
  grep -q 'G9_MARKER_OK sha='"$p_sha" "$g" 2>/dev/null || { s1a_corr=0; s1a_why="$s1a_why s1c$k:marker-mismatch"; }
  grep -q G9_MARKER_FAIL "$g" 2>/dev/null && { s1a_corr=0; s1a_why="$s1a_why s1c$k:MARKER_FAIL"; }
  [[ ${S1_RMS[$k]} -lt $B_EAGER_RESUME_MS ]] || s1a_bud=0
done
grep -q G9_VERIFY_OK "$OUT/gate11-guest-parent.log" 2>/dev/null || { s1a_corr=0; s1a_why="$s1a_why parent:no-VERIFY_OK"; }
judge s1_streamed_store_9a "$s1a_corr" "$s1a_bud" "(streamed store: join full ok (${S1_JOIN_MS}ms, ${S1_REGEN_BYTES}B); s1c1+s1c2 restored from it (start->VERIFY_OK ${S1_RMS[1]},${S1_RMS[2]}ms < ${B_EAGER_RESUME_MS}ms), 64 MiB marker sha256 == parent's ${p_sha:0:12}…, FS VERIFY_OK everywhere $s1a_why)"

# --- A0: legacy capture (migrate file:) + single-threaded split (capture 2, GO2) -----
log "phase 3 (A0): QMP stop -> migrate file: -> completed -> cont (+GO2 0)"
cap_out=$(python3 "$QMPY" capture "$OUT/qmp11-parent.sock" "file:$VMSTATE" "$OUT/tty11-parent.sock" "GO2 0" 120) || cap_rc=1
cap_rc=${cap_rc:-0}
echo "$cap_out" | sed 's/^/G11_CAPTURE /' >&2
MIG_ST=$(echo "$cap_out" | sed -n 's/^MIGRATE_STATUS=//p')
if [[ $cap_rc != 0 || $MIG_ST != completed ]]; then
  tail -30 "$OUT/gate11-nydusd-parent.log" >&2 || true
  abort_run "parent migrate (A0) failed (rc=$cap_rc status=$MIG_ST); QMP said: $(echo "$cap_out" | grep '^MIGRATE_JSON=' | head -1)"
fi
A0_STOP_T=$(echo "$cap_out" | sed -n 's/^STOP_T=//p')
A0_END_T=$(echo "$cap_out" | sed -n 's/^END_T=//p')
CAPTURE_MS=$((A0_END_T - A0_STOP_T))
SNAP_BYTES=$(stat -c %s "$VMSTATE" 2>/dev/null || echo 0)
[[ $SNAP_BYTES -gt 0 ]] || abort_run "snapshot file $VMSTATE empty after completed migrate"
ev A0_CAPTURE_MS "$CAPTURE_MS"
ev A0_SNAP_BYTES "$SNAP_BYTES"
echo "G11_A0 capture=${CAPTURE_MS}ms snapshot=${SNAP_BYTES}B" >&2

t0=$(now_ms)
MHASH=$("$memsnap" split --hash-threads 1 "$VMSTATE" "$STORE") || abort_run "memsnap split (A0) failed (rc=$?)"
SPLIT1_MS=$(( $(now_ms) - t0 ))
A0_DELTA=$((A0_END_T + SPLIT1_MS - A0_END_T)) # migrate-completed -> split-done == the split wall here
A0_TOTAL=$((A0_END_T + SPLIT1_MS - A0_STOP_T))
ev MHASH "$MHASH"
ev A0_SPLIT_MS "$SPLIT1_MS"
ev A0_DELTA_MS "$A0_DELTA"
ev A0_TOTAL_MS "$A0_TOTAL"
echo "G11_A0 split=${SPLIT1_MS}ms (hash-threads 1) stop->split-done=${A0_TOTAL}ms (vs S1 streamed ${S1_TOTAL}ms) manifest=$MHASH" >&2

t0=$(now_ms)
"$memsnap" join "$MHASH" "$STORE" "$REGEN" || abort_run "memsnap join failed (rc=$?)"
JOIN_MS=$(( $(now_ms) - t0 ))
REGEN_BYTES=$(stat -c %s "$REGEN" 2>/dev/null || echo 0)
ev A0_JOIN_MS "$JOIN_MS"
ev A0_REGEN_BYTES "$REGEN_BYTES"
echo "G11_A0 join=${JOIN_MS}ms regen=${REGEN_BYTES}B" >&2

# check 4 (budget half, now that A0's split wall exists)
s1_bud=1
if [[ $WARMUP != 1 ]]; then pyle "$S1_DELTA" "$B_S1_DELTA_MS" || s1_bud=0; fi
judge s1_streaming_split "$s1_corr" "$s1_bud" "(exec:-piped split: migrate completed; split rc=$S1_RC; split-done - migrate-completed = ${S1_DELTA}ms (budget ${B_S1_DELTA_MS}ms; A0's serialized split was ${SPLIT1_MS}ms); stop -> split-done ${S1_TOTAL}ms vs A0's ${A0_TOTAL}ms; manifest ${S1_MHASH:0:12}…)"

# check 3: a0_baseline_anchors (inherited sanity bounds; anchors recorded)
a0_corr=1; a0_bud=1
[[ -n $MHASH && $REGEN_BYTES -gt 0 && $SNAP_BYTES -gt 0 ]] || a0_corr=0
pyle "$SPLIT1_MS" "$B_SPLIT1_MS" || a0_bud=0
pyle "$CAPTURE_MS" "$B_CAPTURE_MS" || a0_bud=0
judge a0_baseline_anchors "$a0_corr" "$a0_bud" "(legacy path: capture ${CAPTURE_MS}ms (<= $B_CAPTURE_MS) + split(1 thread) ${SPLIT1_MS}ms (<= $B_SPLIT1_MS, inherited 9a M1) — migrate-completed -> split-done ${A0_DELTA}ms serialized AFTER capture; join ${JOIN_MS}ms; regen ${REGEN_BYTES}B; manifest ${MHASH:0:12}…)"

# --- S2: parallel re-splits of A0's captured stream into fresh stores ---------------
log "phase 3 (S2): re-split the A0 stream with --hash-threads 1/2/4/8 (fresh stores)"
declare -a S2_H S2_T
for n in 1 2 4 8; do
  fresh_store "$OUT/store11-s2-$n"
  t0=$(now_ms)
  S2_H[$n]=$("$memsnap" split --hash-threads "$n" "$VMSTATE" "$OUT/store11-s2-$n") \
    || abort_run "memsnap split --hash-threads $n failed (rc=$?)"
  S2_T[$n]=$(( $(now_ms) - t0 ))
  ev S2_HASH_$n "${S2_H[$n]}"
  ev S2_MS_$n "${S2_T[$n]}"
  echo "G11_S2 threads=$n split=${S2_T[$n]}ms manifest=${S2_H[$n]}" >&2
done
S2_SPEEDUP=$(python3 -c "print(f'{${S2_T[1]}/${S2_T[8]}:.2f}')")

# check 6: s2_parallel_identical
s2i_corr=1
[[ ${S2_H[1]} = "$MHASH" && ${S2_H[2]} = "$MHASH" && ${S2_H[4]} = "$MHASH" && ${S2_H[8]} = "$MHASH" ]] || s2i_corr=0
judge s2_parallel_identical "$s2i_corr" 1 "(manifest hash byte-identical for --hash-threads 1/2/4/8 and == A0's single-thread ${MHASH:0:12}… — the pool preserves parse-order last-writer-wins)"

# check 7: s2_parallel_speedup
s2s_bud=1
if [[ $WARMUP != 1 ]]; then pyge "$(python3 -c "print(${S2_T[1]}*100/${S2_T[8]})")" "$B_S2_SPEEDUP_X100" || s2s_bud=0; fi
judge s2_parallel_speedup 1 "$s2s_bud" "(t1=${S2_T[1]}ms t2=${S2_T[2]}ms t4=${S2_T[4]}ms t8=${S2_T[8]}ms — speedup ${S2_SPEEDUP}x >= $(bx "$B_S2_SPEEDUP_X100")x budget)"

# --- S3: mapped-ram (conditional live arm; synthetic conformance always) ------------
log "phase 4 (S3): query-migrate-capabilities probe"
python3 "$QMPY" caps "$OUT/qmp11-parent.sock" > "$OUT/gate11-caps.json" 2>&1 || abort_run "caps probe failed"
CAPS=$(sed -n 's/^CAPS_JSON=//p' "$OUT/gate11-caps.json" | head -1)
echo "G11_S3 caps=$CAPS" >&2
if echo "$CAPS" | grep -q mapped-ram; then
  # --- live arm (DORMANT on this host — host QEMU 8.2.2 lacks the capability) ---
  log "phase 4 (S3): mapped-ram present — live arm"
  # enable on the parent, capture 3 to a file: URI (mapped-ram requires a
  # seekable channel), split (auto-detects the fixed-offset format), join
  # full + light (mapped framing), then the 9a + 9b check sets.
  python3 - "$OUT/qmp11-parent.sock" <<'PYEOF' || abort_run "migrate-set-capabilities mapped-ram failed"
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
  # the parent sits at its post-workload shell (exec /bin/sh after GO2): a
  # plain stop/migrate file:/cont needs no GO line — reuse capture with a
  # harmless extra GO (the shell ignores ttyS1 input until read)
  fresh_store "$OUT/store11-mapped"
  capm_out=$(python3 "$QMPY" capture "$OUT/qmp11-parent.sock" "file:$OUT/parent11-mapped.vmstate" "$OUT/tty11-parent.sock" "" 120) || capm_rc=1
  capm_rc=${capm_rc:-0}
  MIGM_ST=$(echo "$capm_out" | sed -n 's/^MIGRATE_STATUS=//p')
  [[ $capm_rc = 0 && $MIGM_ST = completed ]] || abort_run "mapped-ram capture failed (rc=$capm_rc status=$MIGM_ST)"
  MMAP_HASH=$("$memsnap" split "$OUT/parent11-mapped.vmstate" "$OUT/store11-mapped") \
    || abort_run "mapped-ram split failed"
  "$memsnap" join "$MMAP_HASH" "$OUT/store11-mapped" "$OUT/regen11-mapped.vmstate" \
    || abort_run "mapped-ram join failed"
  "$memsnap" join --light mem "$MMAP_HASH" "$OUT/store11-mapped" "$OUT/light11-mapped.vmstate" \
    || abort_run "mapped-ram join --light failed"
  # an eager child from the mapped join (the destination enables the
  # capability over QMP before migrate-incoming)
  start_daemon s3c1 "$OUT/store11-child-s3c1" "$STORE"; C_NY+=($LAST_DAEMON_PID)
  "$QEMU_BIN" "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost11-s3c1.sock" \
    -serial "file:$OUT/gate11-guest-s3c1.log" \
    -serial "unix:$OUT/tty11-s3c1.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp11-s3c1.sock,server=on,wait=off" \
    -incoming defer -S \
    > "$OUT/gate11-qemu-s3c1.err" 2>&1 &
  QEMU_PID[s3c1]=$!
  python3 - "$OUT/qmp11-s3c1.sock" "$OUT/regen11-mapped.vmstate" <<'PYEOF' || abort_run "mapped-ram incoming failed"
import socket, json, sys, time
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(30)
deadline = time.time() + 15
while True:
    try: s.connect(sys.argv[1]); break
    except OSError:
        if time.time() > deadline: raise
        time.sleep(0.1); s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(30)
f = s.makefile('rwb', buffering=0)
f.readline()
def ex(cmd, args=None):
    f.write((json.dumps({'execute': cmd, 'arguments': args or {}}) + '\n').encode())
    while True:
        m = json.loads(f.readline().decode())
        if 'return' in m: return m['return']
        if 'error' in m: raise RuntimeError(m['error'])
ex('qmp_capabilities')
ex('migrate-set-capabilities', {'capabilities': [{'capability': 'mapped-ram', 'state': True}]})
ex('migrate-incoming', {'uri': 'file:' + sys.argv[2]})
deadline = time.time() + 120
st = ''
while time.time() < deadline and st != 'completed':
    st = ex('query-migrate').get('status', '')
    time.sleep(0.05)
assert st == 'completed', st
ex('cont')
PYEOF
  python3 "$QMPY" cont_go "$OUT/qmp11-s3c1.sock" "$OUT/tty11-s3c1.sock" "GO 31" > "$OUT/gate11-resume-s3c1.log" 2>&1 || true
  wait_grep "$OUT/gate11-guest-s3c1.log" G9_VERIFY_OK 60 || abort_run "mapped-ram child never verified"
  wait_grep "$OUT/gate11-guest-s3c1.log" 'G9_MARKER_OK' 60 || abort_run "mapped-ram child marker failed"
  ev S3_LIVE 1
  ok mapped_ram_live "(host QEMU has mapped-ram: capture/split/join full+light, child restored + marker verified)"
else
  ev S3_LIVE 0
  ev S3_CAPS "$CAPS"
  skip mapped_ram_live "(QEMU $("$QEMU_BIN" --version | head -1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1), capability since 9.0 — probe: $(echo "$CAPS" | grep -o '"capability"' | wc -l) capabilities listed, mapped-ram absent)"
  mt_out=$(cargo test -p agentvfs --test memsnap_mapped --manifest-path "$ROOT/Cargo.toml" 2>&1 | grep -E '^test result' | tail -1)
  mt_n=$(echo "$mt_out" | grep -oE '[0-9]+ passed' | grep -oE '^[0-9]+')
  ev S3_SYNTHETIC_TESTS "${mt_n:-0}"
  if echo "$mt_out" | grep -q 'ok\.' && [[ ${mt_n:-0} -gt 0 ]]; then
    judge mapped_ram_synthetic 1 1 "(cargo test -p agentvfs --test memsnap_mapped: ${mt_n} green — golden mapped streams per the vendored 11.0.91 reader/writer, split/join round-trip, legacy content equality, corrupt-stream loudness; the live arm self-activates on a QEMU >= 9.0 host)"
  else
    judge mapped_ram_synthetic 0 0 "(cargo --test memsnap_mapped: $mt_out)"
  fi
fi

# --- R1: readahead A/B on the 9b lazy flow -------------------------------------------
# Both children serve the STREAMED capture's manifest from its store (the
# snapshot taken at the GO boundary) — local chunks, --readahead 0 vs 32.
log "phase 5 (R1): two lazy children from the same snapshot — --readahead 0 vs 32"
declare -A R1_B1 R1_B2 R1_FAULTS R1_PAGES R1_BYTES R1_EXT
for spec in "r1a 0" "r1b 32"; do
  set -- $spec; tag=$1; ra=$2
  start_daemon "$tag" "$OUT/store11-child-$tag" "$STORE"; C_NY+=($LAST_DAEMON_PID)
  TQ_NOW=$(now_ms)
  "$memsnap" serve mem "$S1_MHASH" "$S1_STORE" \
    --qmp "$OUT/qmp11-$tag.sock" --ready "$OUT/ready11-$tag" --stream "$LIGHT" \
    --readahead "$ra" -- \
    "$QEMU_BIN" "${QEMU_BASE[@]}" \
      -chardev socket,id=vfs,path="$OUT/vhost11-$tag.sock" \
      -serial "file:$OUT/gate11-guest-$tag.log" \
      -serial "unix:$OUT/tty11-$tag.sock,server=on,wait=off" \
      -qmp "unix:$OUT/qmp11-$tag.sock,server=on,wait=off" \
      -incoming defer -S \
    > "$OUT/gate11-serve-$tag.out" 2> "$OUT/gate11-serve-$tag.log" &
  SRV_PID[$tag]=$!
  t_ready=""
  for _ in $(seq 400); do
    [[ -f $OUT/ready11-$tag ]] && { t_ready=$(now_ms); break; }
    kill -0 "${SRV_PID[$tag]}" 2>/dev/null || {
      cat "$OUT/gate11-serve-$tag.log" >&2
      abort_run "memsnap serve $tag died before ready"
    }
    sleep 0.1
  done
  [[ -n $t_ready ]] || abort_run "$tag: no ready file after 40s"
  R1_B1[$tag]=$((t_ready - TQ_NOW))
  QEMU_PID[$tag]=$(pgrep -P "${SRV_PID[$tag]}" | head -1)
  echo "G11_R1_CHILD_START $tag=${R1_B1[$tag]}ms (readahead $ra)" >&2
  resume_child "$tag" "GO $tag" G9_VERIFY_OK 30
  R1_B2[$tag]=$B2_MS
  wait_grep "$OUT/gate11-guest-$tag.log" G9_MARKER_OK 60 || abort_run "$tag never recomputed the marker"
  wait_grep "$OUT/gate11-guest-$tag.log" G9_WORKLOAD_DONE 60 || abort_run "$tag never finished its workload"
  wait_grep "$OUT/gate11-guest-$tag.log" G9B_DIRTY_DONE 60 || abort_run "$tag never dirtied 32 MiB"
  sleep 1   # quiesce so the SERVED counters are final
  kill_pid "${QEMU_PID[$tag]}"; QEMU_PID[$tag]=""
  for _ in $(seq 100); do kill -0 "${SRV_PID[$tag]}" 2>/dev/null || break; sleep 0.1; done
  wait "${SRV_PID[$tag]}" 2>/dev/null || true
  SRV_PID[$tag]=""
  grep -q '^SERVED ' "$OUT/gate11-serve-$tag.out" || abort_run "$tag: no SERVED line after child exit"
  R1_FAULTS[$tag]=$(served_field "$tag" faults)
  R1_PAGES[$tag]=$(served_field "$tag" pages)
  R1_BYTES[$tag]=$(served_field "$tag" bytes)
  R1_EXT[$tag]=$(served_field "$tag" extents)
  [[ -n $(touched_hash "$tag") ]] || abort_run "$tag: no TOUCHED line after child exit"
  echo "G11_R1_SERVED $tag readahead=$ra faults=${R1_FAULTS[$tag]} pages=${R1_PAGES[$tag]} bytes=${R1_BYTES[$tag]} extents=${R1_EXT[$tag]} B1=${R1_B1[$tag]}ms B2=${R1_B2[$tag]}ms" >&2
  ev R1_B1_$ra "${R1_B1[$tag]}"
  ev R1_B2_$ra "${R1_B2[$tag]}"
  ev R1_FAULTS_$ra "${R1_FAULTS[$tag]}"
  ev R1_PAGES_$ra "${R1_PAGES[$tag]}"
  ev R1_BYTES_$ra "${R1_BYTES[$tag]}"
  ev R1_EXTENTS_$ra "${R1_EXT[$tag]}"
  ev R1_TOUCHED_$ra "$(touched_hash "$tag")"
done
R1_EXT_0=${R1_EXT[r1a]}; R1_EXT_32=${R1_EXT[r1b]}
R1_B2_0=${R1_B2[r1a]}; R1_B2_32=${R1_B2[r1b]}

# check 9: r1_readahead_results (identical guest-visible results)
r1r_corr=1; r1r_why=""
for tag in r1a r1b; do
  g=$OUT/gate11-guest-$tag.log
  grep -q G9_VERIFY_OK "$g" 2>/dev/null || { r1r_corr=0; r1r_why="$r1r_why $tag:no-VERIFY_OK"; }
  grep -q 'G9_MARKER_OK sha='"$p_sha" "$g" 2>/dev/null || { r1r_corr=0; r1r_why="$r1r_why $tag:marker-mismatch"; }
  grep -qE 'G9_(VERIFY|MARKER)_FAIL' "$g" 2>/dev/null && { r1r_corr=0; r1r_why="$r1r_why $tag:FAIL"; }
done
judge r1_readahead_results "$r1r_corr" 1 "(identical guest-visible results: ra0 + ra32 both VERIFY_OK and the full 64 MiB marker sha256 == parent's ${p_sha:0:12}… $r1r_why)"

# check 10: r1_readahead_extents
r1e_corr=1; r1e_bud=1
[[ -n ${R1_EXT[r1a]} && -n ${R1_EXT[r1b]} && ${R1_EXT[r1b]} -gt 0 ]] || r1e_corr=0
pyle "${R1_PAGES[r1b]} * 100" "$(( ${R1_PAGES[r1a]} * PAGES_OVERSHOOT_PCT ))" || r1e_bud=0
if [[ $WARMUP != 1 ]]; then pyge "$(python3 -c "print(${R1_EXT[r1a]}*100/${R1_EXT[r1b]})")" "$B_R1_EXTENT_MIN_X100" || r1e_bud=0; fi
judge r1_readahead_extents "$r1e_corr" "$r1e_bud" "(SERVED: ra0 faults=${R1_FAULTS[r1a]} extents=${R1_EXT[r1a]}; ra32 faults=${R1_FAULTS[r1b]} extents=${R1_EXT[r1b]} — extent collapse $(pyf "$(python3 -c "print(${R1_EXT[r1a]}/${R1_EXT[r1b]})")")x (budget $(bx "$B_R1_EXTENT_MIN_X100")x); pages ${R1_PAGES[r1a]} -> ${R1_PAGES[r1b]} (overshoot <= ${PAGES_OVERSHOOT_PCT}%); bytes ${R1_BYTES[r1a]} -> ${R1_BYTES[r1b]})"

# check 11: r1_readahead_latency
r1l_corr=1; r1l_bud=1
[[ -n ${R1_B2[r1a]} && -n ${R1_B2[r1b]} ]] || r1l_corr=0
pyle "${R1_B1[r1a]}" "$B1_LAZY_MS" && pyle "${R1_B1[r1b]}" "$B1_LAZY_MS" || r1l_bud=0
pyle "${R1_B2[r1a]}" "$B2_HEAVY_MS" || r1l_bud=0
if [[ $WARMUP != 1 ]]; then pyle "${R1_B2[r1b]} * 100" "$(( ${R1_B2[r1a]} * B_R1_LAT_PCT ))" || r1l_bud=0; fi
judge r1_readahead_latency "$r1l_corr" "$r1l_bud" "(cont -> G9_VERIFY_OK: ra0 ${R1_B2[r1a]}ms vs ra32 ${R1_B2[r1b]}ms (budget <= ${B_R1_LAT_PCT}% of ra0; inherited bounds: B1 ${R1_B1[r1a]},${R1_B1[r1b]}ms <= $B1_LAZY_MS, B2 <= $B2_HEAVY_MS))"

# --- R2: touched-set prefetch (cold cross-host, simplified topology) -----------------
log "phase 6 (R2): range-server origin + cold/hints/prefault children on fresh stores"
python3 "$ROOT/scripts/range-server.py" 0 "$ORIGIN" > "$OUT/gate11-origin.port" 2> "$OUT/gate11-origin.log" &
RSV=$!
RPORT=""
for _ in $(seq 50); do
  RPORT=$(head -1 "$OUT/gate11-origin.port" 2>/dev/null | tr -d '\r\n ')
  [[ -n $RPORT ]] && break
  sleep 0.1
done
[[ -n $RPORT ]] || { tail -5 "$OUT/gate11-origin.log" >&2 || true; abort_run "range-server never bound"; }
ART_URL="http://127.0.0.1:$RPORT/snap-$S1_MHASH"
curl -sf --max-time 5 -r 0-7 "$ART_URL" -o /dev/null || abort_run "origin does not answer ranged GETs at $ART_URL"
echo "G11_R2 origin=http://127.0.0.1:$RPORT (range-server.py, direct fetch, no proxy) artifact=${ART_BYTES}B" >&2
ev R2_ORIGIN_PORT "$RPORT"

r2_child() { # <tag> <go-inst> <fresh-target-store> <extra serve flags...> -> B2_MS, R2_B1 set
  local tag=$1 inst=$2; shift 2
  start_daemon "$tag" "$OUT/store11-child-$tag" "$STORE"; C_NY+=($LAST_DAEMON_PID)
  TQ_NOW=$(now_ms)
  "$memsnap" serve mem "$S1_MHASH" "$1" \
    --qmp "$OUT/qmp11-$tag.sock" --ready "$OUT/ready11-$tag" --stream "$LIGHT" \
    --fetch "$ART_URL" "${@:2}" -- \
    "$QEMU_BIN" "${QEMU_BASE[@]}" \
      -chardev socket,id=vfs,path="$OUT/vhost11-$tag.sock" \
      -serial "file:$OUT/gate11-guest-$tag.log" \
      -serial "unix:$OUT/tty11-$tag.sock,server=on,wait=off" \
      -qmp "unix:$OUT/qmp11-$tag.sock,server=on,wait=off" \
      -incoming defer -S \
    > "$OUT/gate11-serve-$tag.out" 2> "$OUT/gate11-serve-$tag.log" &
  SRV_PID[$tag]=$!
  local t_ready=""
  for _ in $(seq 600); do
    [[ -f $OUT/ready11-$tag ]] && { t_ready=$(now_ms); break; }
    kill -0 "${SRV_PID[$tag]}" 2>/dev/null || {
      cat "$OUT/gate11-serve-$tag.log" >&2; cat "$OUT/gate11-serve-$tag.out" >&2
      abort_run "memsnap serve $tag died before ready"
    }
    sleep 0.1
  done
  [[ -n $t_ready ]] || abort_run "$tag: no ready file after 60s"
  R2_B1=$((t_ready - TQ_NOW))
  QEMU_PID[$tag]=$(pgrep -P "${SRV_PID[$tag]}" | head -1)
  echo "G11_R2_CHILD_START $tag=${R2_B1}ms" >&2
  resume_child "$tag" "GOL $inst" G9B_LIGHT_OK 60
  wait_grep "$OUT/gate11-guest-$tag.log" G9_WORKLOAD_DONE 60 || abort_run "$tag never finished its workload"
}

r2_finish() { # <tag>: quiesce, kill the child, collect SERVED/TOUCHED/FETCHED
  local tag=$1
  sleep 1
  kill_pid "${QEMU_PID[$tag]}"; QEMU_PID[$tag]=""
  for _ in $(seq 100); do kill -0 "${SRV_PID[$tag]}" 2>/dev/null || break; sleep 0.1; done
  wait "${SRV_PID[$tag]}" 2>/dev/null || true
  SRV_PID[$tag]=""
  grep -q '^SERVED ' "$OUT/gate11-serve-$tag.out" || abort_run "$tag: no SERVED line after child exit"
  grep -q '^TOUCHED ' "$OUT/gate11-serve-$tag.out" || abort_run "$tag: no TOUCHED line after child exit"
}

# r2a: cold — fresh store, --fetch, no hints
r2_child r2a 1 "$TARGET_A"
R2_B2A=$B2_MS
r2_finish r2a
THINT_A=$(touched_hash r2a)
R2_FBA=$(fetched_field r2a bytes); R2_FRA=$(fetched_field r2a records)
R2_SBA=$(served_field r2a bytes)
ev R2_B1_COLD "$R2_B1"
ev R2_B2_COLD "$R2_B2A"
ev R2_TOUCHED_COLD "$THINT_A"
ev R2_FETCH_BYTES_COLD "${R2_FBA:-0}"
ev R2_FETCH_REC_COLD "${R2_FRA:-0}"
ev R2_SERVED_BYTES_COLD "${R2_SBA:-0}"
echo "G11_R2_COLD start=${R2_B1}ms cont->LIGHT_OK=${R2_B2A}ms fetched=${R2_FRA}rec/${R2_FBA}B served=${R2_SBA}B touched=$THINT_A" >&2

# the thint record crosses to the origin as a plain file (gate-discovered
# transport: export-thint + --hints-file)
"$memsnap" export-thint "$THINT_A" "$TARGET_A" "$ORIGIN/thint-$THINT_A" \
  || abort_run "memsnap export-thint failed (rc=$?)"
curl -sf --max-time 30 -o "$OUT/gate11-thint-b.bin" "http://127.0.0.1:$RPORT/thint-$THINT_A" \
  || abort_run "thint fetch from the origin failed"

# r2b: fresh store, --fetch + --hints-file
r2_child r2b 2 "$TARGET_B" --hints-file "$OUT/gate11-thint-b.bin"
R2_B2B=$B2_MS
R2_RSS_B=$(pc_ram_rss "${QEMU_PID[r2b]}")
r2_finish r2b
THINT_B=$(touched_hash r2b)
R2_FBB=$(fetched_field r2b bytes); R2_FRB=$(fetched_field r2b records)
ev R2_B1_HINTS "$R2_B1"
ev R2_B2_HINTS "$R2_B2B"
ev R2_TOUCHED_HINTS "$THINT_B"
ev R2_FETCH_BYTES_HINTS "${R2_FBB:-0}"
ev R2_FETCH_REC_HINTS "${R2_FRB:-0}"
ev R2_RSS_HINTS "$R2_RSS_B"
echo "G11_R2_HINTS start=${R2_B1}ms cont->LIGHT_OK=${R2_B2B}ms fetched=${R2_FRB}rec/${R2_FBB}B touched=$THINT_B rss=${R2_RSS_B}B" >&2

# mismatch arm: r2a's thint (names the streamed manifest S1_MHASH) offered
# to a serve of A0's DIFFERENT manifest on the parent store — hard error
# before any QEMU spawns
mm_rc=0
"$memsnap" serve mem "$MHASH" "$STORE" \
  --qmp "$OUT/qmp11-mm.sock" --ready "$OUT/ready11-mm" --stream "$LIGHT" \
  --hints-file "$OUT/gate11-thint-b.bin" -- true \
  > "$OUT/gate11-mismatch.out" 2> "$OUT/gate11-mismatch.err" || mm_rc=$?
ev R2_MISMATCH_RC "$mm_rc"
MM_QEMU=""
[[ -S $OUT/qmp11-mm.sock ]] && MM_QEMU="qmp socket exists"
echo "G11_R2_MISMATCH rc=$mm_rc err=$(head -1 "$OUT/gate11-mismatch.err") $MM_QEMU" >&2

# prefault arm (evidence only): fresh store, --fetch + --hints-file + --prefault
r2_child r2c 3 "$TARGET_C" --hints-file "$OUT/gate11-thint-b.bin" --prefault
R2_B2C=$B2_MS
R2_RSS_C=$(pc_ram_rss "${QEMU_PID[r2c]}")
r2_finish r2c
ev R2_B2_PREFAULT "$R2_B2C"
ev R2_PREFAULT_RSS "$R2_RSS_C"
ev R2_PREFAULT_FETCH_BYTES "$(fetched_field r2c bytes)"
echo "G11_R2_PREFAULT cont->LIGHT_OK=${R2_B2C}ms rss=${R2_RSS_C}B (hints-only child: ${R2_B2B}ms / ${R2_RSS_B}B)" >&2

kill_pid "$RSV"; RSV=""

# check 12: r2_prefetch_gain
p_psha=$(sed -n 's/^G9B_PREFIX_SHA=//p' "$OUT/gate11-guest-parent.log" | head -1 | tr -d '\r')
r2g_corr=1; r2g_bud=1; r2g_why=""
for tag in r2a r2b; do
  g=$OUT/gate11-guest-$tag.log
  grep -q G9_VERIFY_OK "$g" 2>/dev/null || { r2g_corr=0; r2g_why="$r2g_why $tag:no-VERIFY_OK"; }
  grep -q 'G9B_LIGHT_OK sha='"$p_psha" "$g" 2>/dev/null || { r2g_corr=0; r2g_why="$r2g_why $tag:prefix-mismatch"; }
  grep -qE 'G9_(VERIFY_FAIL)|G9B_LIGHT_FAIL' "$g" 2>/dev/null && { r2g_corr=0; r2g_why="$r2g_why $tag:FAIL"; }
done
[[ -n $THINT_A && -n $THINT_B ]] || { r2g_corr=0; r2g_why="$r2g_why missing-TOUCHED"; }
R2_GAIN_PCT=$(python3 -c "print(f'{($R2_B2A - $R2_B2B) * 100 / $R2_B2A:.1f}')" 2>/dev/null || echo 0)
if [[ $WARMUP != 1 ]]; then pyge "$R2_GAIN_PCT" "$B_R2_IMPROVE_PCT" || r2g_bud=0; fi
judge r2_prefetch_gain "$r2g_corr" "$r2g_bud" "(cold child cont->G9B_LIGHT_OK ${R2_B2A}ms vs hints child ${R2_B2B}ms — ${R2_GAIN_PCT}% faster (budget >= ${B_R2_IMPROVE_PCT}%); both prefix sha256 == parent's ${p_psha:0:12}… $r2g_why)"

# check 13: r2_bytes_adopted — Phase-12 form (header note, 2026-08-05): the
# hinted warm is a SUPERSET of the cold child's working set (big spans
# extend over every consecutive missing record), so the Phase-11 volume
# equality budget (B_R2_ADOPT_PCT=15, frozen on the per-slot walk, kept
# frozen above) is replaced by the superset invariant + open amplification
# reporting. Correctness is unchanged and hard: both FETCHED counts > 0,
# cold <= hinted, hinted <= the artifact's record count.
r2a_corr=1; r2a_bud=1
ART_RECORDS=$(( ART_BYTES / 4126 ))
[[ ${R2_FBA:-0} -gt 0 && ${R2_FBB:-0} -gt 0 ]] || r2a_corr=0
[[ ${R2_FRB:-0} -ge ${R2_FRA:-1} && ${R2_FRB:-999999999} -le $ART_RECORDS ]] || r2a_corr=0
ADOPT_DB=$(python3 -c "print(f'{abs($R2_FBB - $R2_FBA) * 100 / $R2_FBA:.1f}')" 2>/dev/null || echo 999)
ADOPT_DR=$(python3 -c "print(f'{abs($R2_FRB - $R2_FRA) * 100 / $R2_FRA:.1f}')" 2>/dev/null || echo 999)
judge r2_bytes_adopted "$r2a_corr" "$r2a_bud" "(FETCHED: cold ${R2_FRA}rec/${R2_FBA}B vs hints ${R2_FRB}rec/${R2_FBB}B — Phase-12 superset warm: cold <= hints (${R2_FRB}/${ART_RECORDS} artifact records) holds; the +${ADOPT_DR}%/+${ADOPT_DB}% volume amplification over the frozen Phase-11 equality budget (${B_R2_ADOPT_PCT}%) is the big-span run extension + piece completion, reported openly per the Phase-12 spec; adoption CORRECTNESS is proven by the guest checks (prefix sha == parent's) and the verify-mode re-derivation)"

# check 14: r2_hints_mismatch_loud
mm_corr=1
[[ $mm_rc != 0 ]] || mm_corr=0
grep -q 'recorded against manifest' "$OUT/gate11-mismatch.err" 2>/dev/null || mm_corr=0
[[ -z $MM_QEMU ]] || mm_corr=0
judge r2_hints_mismatch_loud "$mm_corr" 1 "(serve of A0's ${MHASH:0:12}… + thint recorded against the streamed ${S1_MHASH:0:12}…: exit $mm_rc, '$(head -c 120 "$OUT/gate11-mismatch.err" | tr -d '\n')', no QEMU spawned — never a silently wrong prefetch)"

# check 15: r2_prefault_evidence (no budget — reported openly)
r2p_corr=1
grep -q 'G9B_LIGHT_OK sha='"$p_psha" "$OUT/gate11-guest-r2c.log" 2>/dev/null || r2p_corr=0
[[ ${R2_RSS_C:-0} -gt 0 ]] || r2p_corr=0
RSS_DELTA=$((R2_RSS_C - R2_RSS_B))
ev R2_PREFAULT_RSS_DELTA "$RSS_DELTA"
judge r2_prefault_evidence "$r2p_corr" 1 "(evidence only: prefault child cont->G9B_LIGHT_OK ${R2_B2C}ms vs hints-only ${R2_B2B}ms; pc.ram RSS ${R2_RSS_C}B vs ${R2_RSS_B}B (delta ${RSS_DELTA}B — the light-child memory model traded for resume latency, spec Design item 4))"

# --- teardown + leftover verification ------------------------------------------------
log "stopping guests, daemons, and serve processes"
for p in "${C_Q[@]:-}"; do kill_pid "$p"; done
C_Q=()
for p in "${QEMU_PID[@]:-}"; do kill_pid "$p"; done
QEMU_PID=()
for p in "${SRV_PID[@]:-}"; do kill_pid "$p"; done
SRV_PID=()
for p in "${C_SRV[@]:-}"; do kill_pid "$p"; done
C_SRV=()
kill_pid "$P_Q"; P_Q=""
for p in "${C_NY[@]:-}"; do kill_pid "$p"; done
C_NY=()
kill_pid "$P_NY"; P_NY=""
sleep 0.5
leftover=$(pgrep -af 'nydusd-gate11-|vhost11-|api11-|qmp11-|tty11-|memsnap serve .*store11|memsnap serve .*target11|range-server.py.*gate11-origin' || true)
if [[ -n $leftover ]]; then
  echo "G11_LEFTOVER processes after teardown:" >&2
  echo "$leftover" >&2
  pkill -9 -f 'nydusd-gate11-|vhost11-|api11-|qmp11-|tty11-|memsnap serve .*store11|memsnap serve .*target11|range-server.py.*gate11-origin' 2>/dev/null || true
  judge leftover_processes 0 0 "($leftover)"
else
  echo "G11_LEFTOVER none" >&2
  judge leftover_processes 1 1 "(none)"
fi

# --- results artifacts for the independent verification ------------------------------
# the summary stamp lands in $RAW first (the verify mode re-reads it)
rc=0
summary || rc=$?
mkdir -p "$RES"
cp "$RAW" "$RES/raw.txt"
for f in "$OUT"/gate11-guest-*.log "$OUT"/gate11-serve-*.out "$OUT"/gate11-resume-*.log \
         "$OUT"/gate11-s1-mhash.out "$OUT"/gate11-s1-split.log "$OUT"/gate11-s1-split.rc \
         "$OUT"/gate11-mismatch.err "$OUT"/gate11-caps.json; do
  [[ -f $f ]] && cp "$f" "$RES"/
done
echo "G11 artifacts: $RES" >&2
exit $rc
