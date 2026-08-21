#!/usr/bin/env bash
# gate-isolate: root-assisted cgroup isolation wrapper for gate runs
# (p58 leg 3; spec: docs/superpowers/specs/2026-08-21-agentvfs-phase56-
# capture-arc-design.md "Leg 3 — p58"; digest /tmp/p56-leg3-digest.md —
# host facts measured 2026-08-21 there and re-verified at authoring).
#
# WHY (the c46 saga): all three gate24 MISCALIBRATION stamps were
# environment-class confusions, and the contingency is stamped TWICE —
# scripts/gate24-block-hybrid.sh:67-69 and :92-94: "If c46 breaches THESE
# the stamped response is gate-environment isolation (cgroup slice/IO),
# never another numeric bump." This wrapper is that response made
# concrete: a transient systemd scope (no persistent config) with the
# gate pinned away from housekeeping CPUs, weighted up on the bench
# device, and memory-bounded on this 60 GiB host. It is PRINT-ONLY in
# effect on this host: sudo is password-required (sudo -n true fails),
# so a bare invocation REFUSES loudly — a gate must never hang on a
# password prompt — and emits the exact command an owner blesses
# interactively. The actually-used quietness path is the spec's
# fallback: scripts/gate-noise-preflight.sh (temporal isolation,
# certified windows); this wrapper is the escalation the stamps name.
#
# Host facts (measured 2026-08-21): systemd 255 (255.4-1ubuntu8.17);
# cgroup v2 unified (cgroup2fs) with cpuset cpu io memory enabled at
# root, user.slice and system.slice; 24 CPUs, 60 GiB RAM; bench mount
# /mnt/disk = ext4 on the nvme0n1 disk — everything a gate touches
# (store packs, sandboxes /mnt/disk/asfc, upper images, OUT trees,
# fixture) is on that ONE device; the recorded noise source: four
# gate95-* docker containers, Root Dir /mnt/disk/docker.
#
# Property-by-property honesty (digest §1, kept): AllowedCPUs=6-23 (18
# of 24) keeps the observed user-session noise (openclaw-gateway 11.8%
# CPU) in the complement — reduces collision probability, not an
# enforcement shield. IOWeight=9000 (range 1-10000, default 100) takes
# the proportional lion's share vs other WEIGHTED cgroups; does nothing
# vs unclassified/root writers. MemoryHigh=40G (soft reclaim) /
# MemoryMax=48G (hard) keep reclaim off the gate's warm packs and
# incidentally shrink the p49 stale-inherit precondition (competing
# ~27 GiB anon pressure); too-low MemoryHigh evicts the gate's page
# cache (p51 falsified cache pressure as THE mechanism but tails still
# move with it) — 40G/48G is the starting point, not a law.
# IORead/WriteBandwidthMax (io.max) are OFF by default: they cap the
# GATE's own I/O — a politeness bound + determinism envelope, never a
# shield from other tenants — and the digest forbids guessing the value.
# Measured at authoring: 1 GiB iflag=direct read = 4.5 GB/s (so the
# sketch's 1200M would throttle the gate's ~4 GiB checkpoint round
# trips, ~3.4 s-worth at that cap); one 32 MiB oflag=direct write ran
# 31.6 MB/s (single datapoint, unexplained). Set ISO_IO_READ_MAX /
# ISO_IO_WRITE_MAX only after the p58 step-0 dry-run measures the
# dedicated-dig throughput. TWO corrections to the digest sketch,
# measured here: (a) the device node must be the WHOLE DISK — cgroup
# io.stat charges 259:0 for /mnt/disk IO and the partition node 259:1
# never appears (controlled 32 MiB direct write landed exactly on
# 259:0), so the wrapper auto-derives /dev/nvme0n1 from the mount;
# (b) systemd 255 rejects the sketch's colon form —
# IOReadBandwidthMax=/dev/nvme0n1p1:1200M fails "Failed to parse
# IOReadBandwidthMax value"; the accepted form is "device value" with a
# SPACE (verified to reach D-Bus auth). Isolation arbitrates, it does
# not shield: ext4/jbd2 has no per-cgroup fairness; a metadata-heavy
# tenant can still stall the gate's fsync paths (the 0.4-4.1 s burst
# class, stamp #2). The scope's job is to shrink and CLASSIFY residual
# noise, not eliminate it.
#
# Usage: scripts/gate-isolate.sh [--print-only] -- <cmd ...>
#   --print-only: emit the exact owner command + the --user diagnosis +
#     the one-time blessing options; exit 0.
#   without it: refuse loudly unless passwordless sudo actually works
#     (probed via `sudo -n true` FIRST — never a password prompt), then
#     exec the scope for real.
#   env rides inside the command:
#     scripts/gate-isolate.sh -- env OUT=/mnt/disk/agentstate/gate24-p58-iso \
#       bash scripts/gate24-block-hybrid.sh
# Knobs: ISO_UNIT ISO_CPUS ISO_IO_WEIGHT ISO_MEM_HIGH ISO_MEM_MAX
#   ISO_IO_READ_MAX ISO_IO_WRITE_MAX (bare values, e.g. 1200M; empty =
#   omitted) ISO_RUN_USER ISO_MOUNT ISO_STAT_DIR. ISO_STAT_DIR=<dir>
#   wraps the command to copy the scope's cpu/io/memory.stat there at
#   end-of-run (the transient scope is destroyed at exit — the copy
#   must come from inside; io.stat-per-device doubles as the run's
#   noise telemetry). gate24/p47 themselves are untouched: the runbook
#   below drives them from outside, sequencing included.
#
# =========================== p58 RUNBOOK ================================
# (spec Leg 3's re-baseline protocol; the honest-run rules bind every
# step — budgets frozen pre-run, failed verifies stamped verbatim in
# the script header AND baselines-config and never retconned, every
# breach gets a same-hour dedicated dig with zero code delta BEFORE
# any budget change, unexplained breaches get instrumented-and-
# falsified hypotheses (p51/p52: five mechanisms), verification =
# PASS 6/6 x2, default flips owner-approved/evidence-backed/
# consumer-swept. Full text: docs/explore.md:966-984.)
#
#   0. FREEZE. Budgets stay at STAMPED #3 (median <= 900 / max <=
#      1100 ms, gate24:34-35). The isolation leg changes the
#      ENVIRONMENT, never the budget; no new stamp until isolated data
#      exists. Pre-run certification:
#        bash scripts/gate-noise-preflight.sh        # must PASS
#      (beside long runs: ... --watch 1800). A FAILing preflight means
#      environment class "shared" — quiet the host or do not stamp.
#   1. ISOLATED CONTROL GATE (p55 posture: fs-arm live, block stock):
#        scripts/gate-isolate.sh -- env \
#          OUT=/mnt/disk/agentstate/gate24-p58-iso \
#          bash scripts/gate24-block-hybrid.sh
#      Acceptance: GATE24_VERDICT: PASS 6/6 AND c46-on walls CONVERGE
#      toward the dedicated band (216-283 ms tails, the p54 dig) from
#      the shared-host envelope (p55 [489,380,683]; p54 [713,818,415]).
#      If they do NOT converge: isolation is not the lever — STOP,
#      re-attribute (the p54 pattern), do not touch budgets.
#   2. ISOLATED p47 BLOCK A/B (the script pins both arms):
#        scripts/gate-isolate.sh -- env P47_ARM=block \
#          OUT=/mnt/disk/agentstate/p58-live-ab-iso \
#          bash benchmarks/agent-state/p47-live-ab.sh
#      Acceptance: 6/6 cells clean AND the live verb-e2e advantage
#      >= 2x reproduced (vs 2.23-2.59x, benchmarks/agent-state/out/
#      p47-live-block-ab/ab-table.txt).
#   3. ISOLATED gate24 WITH BLOCK-ARM LIVE ON, x2 (Phase 44 pattern):
#        scripts/gate-isolate.sh -- env AGENTVFS_FC_LIVE=1 \
#          OUT=/mnt/disk/agentstate/gate24-p58-live-iso \
#          bash scripts/gate24-block-hybrid.sh
#      then the verification repeat to ...-live-iso-v2.
#   4. FLIP CRITERIA (ALL must hold; the honest bar):
#      a. steps 1-3 PASS under the SAME isolated environment class,
#         gate runs x2 consecutive;
#      b. a NEW stamp frozen pre-run for live-ON c46 budgets, calibrated
#         on the isolated live-ON distribution, tripwire arithmetic
#         stated IN the stamp (a 2x dedicated-band regression must still
#         trip); 650/2500 and 650/5000 stay stamped as record, never
#         reused;
#      c. net-wall accounting recomputed under isolation (STAMPED #2's
#         frame: live saves ~2-2.6 s/checkpoint vs ~1.4-1.7 s rollback
#         inflation);
#      d. no new risk class: the p49 stale-inherit hole is shared with
#         stock (p56 closes it for live if landed — the sequencing
#         pays off here);
#      e. consumer sweep of AGENTVFS_FC_BLOCK: scripts/gate24-block-
#         hybrid.sh, scripts/gate25-cross-host.sh, scripts/spike/
#         p27-redirect-rename.sh, benchmarks/agent-state/{adapters_fc.py,
#         p47-live-ab.sh} — VERIFY gate25/p27 never run block-arm
#         rollback verbs (§4aa says linear; read them before this
#         freezes);
#      f. owner approval; the flip lands in adapters_fc.py:1042-1046
#         (block-arm fallthrough -> True), env-table row + new §4
#         entry; AGENTVFS_FC_LIVE=0 remains the opt-out on either arm.
#
# THE INVERSION (the payoff): under a certified-quiet isolated
# environment a c46 breach LOSES the "environment, not regression"
# excuse — attribution digs still come first, but a confirmed
# isolated-environment breach IS regression evidence. The environment
# excuse expires the day the scope lands.
# ========================================================================
set -euo pipefail

ISO_UNIT="${ISO_UNIT:-agentvfs-gate-iso}"
ISO_CPUS="${ISO_CPUS:-6-23}"
ISO_IO_WEIGHT="${ISO_IO_WEIGHT:-9000}"
ISO_MEM_HIGH="${ISO_MEM_HIGH:-40G}"
ISO_MEM_MAX="${ISO_MEM_MAX:-48G}"
ISO_IO_READ_MAX="${ISO_IO_READ_MAX:-}"    # bare value, e.g. 1200M; empty = omit
ISO_IO_WRITE_MAX="${ISO_IO_WRITE_MAX:-}"  # empty until the step-0 dry-run measures
ISO_RUN_USER="${ISO_RUN_USER:-zzh}"
ISO_MOUNT="${ISO_MOUNT:-/mnt/disk}"
ISO_STAT_DIR="${ISO_STAT_DIR:-}"          # set = wrap cmd to snapshot scope stats

PRINT_ONLY=0
if [ "${1:-}" = "--print-only" ]; then PRINT_ONLY=1; shift; fi
if [ "${1:-}" != "--" ] || [ $# -lt 2 ]; then
  cat >&2 <<'EOF'
usage: scripts/gate-isolate.sh [--print-only] -- <cmd ...>
  env rides inside the command, e.g.:
  scripts/gate-isolate.sh --print-only -- \
    env OUT=/mnt/disk/agentstate/gate24-p58-iso bash scripts/gate24-block-hybrid.sh
  knobs: ISO_UNIT ISO_CPUS ISO_IO_WEIGHT ISO_MEM_HIGH ISO_MEM_MAX
         ISO_IO_READ_MAX ISO_IO_WRITE_MAX ISO_RUN_USER ISO_MOUNT ISO_STAT_DIR
EOF
  exit 64
fi
shift  # drop the --

# io.max device node: the WHOLE DISK backing ISO_MOUNT — cgroup io.stat
# charges 259:0 for /mnt/disk IO, the partition 259:1 never appears
# (measured 2026-08-21: a controlled 32 MiB direct write to /mnt/disk
# landed exactly on 259:0 in io.stat)
SRC="$(findmnt -no SOURCE "$ISO_MOUNT")"
PK="$(lsblk -no pkname "$SRC" | head -1)"
if [ -n "$PK" ]; then ISO_BENCH_DEV="/dev/$PK"; else ISO_BENCH_DEV="$SRC"; fi

[[ "$ISO_UNIT" =~ ^[A-Za-z0-9_.@:-]+$ ]] || { echo "bad ISO_UNIT: $ISO_UNIT" >&2; exit 64; }

# the scope's properties (exec form; IO caps appended only when set —
# note the SPACE between device and value: systemd 255 rejects the
# sketch's colon form, "Failed to parse IOReadBandwidthMax value")
PROPS=(-p CPUAccounting=yes -p IOAccounting=yes -p MemoryAccounting=yes
       -p AllowedCPUs="$ISO_CPUS" -p IOWeight="$ISO_IO_WEIGHT"
       -p MemoryHigh="$ISO_MEM_HIGH" -p MemoryMax="$ISO_MEM_MAX")
if [ -n "$ISO_IO_READ_MAX" ]; then
  PROPS+=(-p "IOReadBandwidthMax=$ISO_BENCH_DEV $ISO_IO_READ_MAX")
fi
if [ -n "$ISO_IO_WRITE_MAX" ]; then
  PROPS+=(-p "IOWriteBandwidthMax=$ISO_BENCH_DEV $ISO_IO_WRITE_MAX")
fi

# inner argv: verbatim, or wrapped to snapshot the scope's stats at
# end-of-run (the transient scope is destroyed on exit — the copy must
# come from inside; runs as ISO_RUN_USER so the dir must be writable)
if [ -n "$ISO_STAT_DIR" ]; then
  INNER=(bash -c 'stat_dir="$1"; shift
    "$@"; rc=$?
    cg="$(sed "s/^0:://" /proc/self/cgroup)"
    mkdir -p "$stat_dir"
    for f in cpu io memory; do
      cp "/sys/fs/cgroup$cg/$f.stat" "$stat_dir/$f.stat" 2>/dev/null \
        || echo "WARN: could not snapshot $f.stat" >&2
    done
    exit $rc' iso-stat "$ISO_STAT_DIR" "$@")
else
  INNER=("$@")
fi

# the exact owner command, one -p per line, %q-quoted (continuation
# backslashes between whole arguments — safe to copy-paste)
emit_cmd() {
  echo "The isolation command (an owner runs this interactively):"
  echo ""
  echo "  sudo systemd-run --scope --unit=$ISO_UNIT \\"
  local i=0
  while [ "$i" -lt "${#PROPS[@]}" ]; do
    echo "    -p $(printf '%q' "${PROPS[$((i + 1))]}") \\"
    i=$((i + 2))
  done
  echo "    -- sudo -u $ISO_RUN_USER \\"
  local n="${#INNER[@]}"
  i=0
  while [ "$i" -lt "$n" ]; do
    if [ "$((i + 1))" -lt "$n" ]; then
      echo "      $(printf '%q' "${INNER[$i]}") \\"
    else
      echo "      $(printf '%q' "${INNER[$i]}")"
    fi
    i=$((i + 1))
  done
}

emit_print_only() {
  echo "================ p58 isolation wrapper: print-only ================"
  date
  echo "bench device for io.max: $ISO_BENCH_DEV ($(lsblk -no MAJ:MIN "$ISO_BENCH_DEV" | head -1 | tr -d ' ')) — the WHOLE DISK, not the partition (measured; see header)"
  echo ""
  emit_cmd
  cat <<EOF

why not systemd-run --user (measured 2026-08-21 on this host):
  systemctl --user fails: "Failed to connect to bus: No medium found" —
  there is no user manager for uid 1000 (/run/user holds only 0 and 996;
  loginctl show-user $ISO_RUN_USER: "not logged in or lingering"), so
  systemd-run --user cannot work as-is. Even after \`sudo loginctl
  enable-linger $ISO_RUN_USER\`, user@.service on this host delegates
  only "pids memory cpu" (grep Delegate /usr/lib/systemd/system/
  user@.service) — cpuset and io are NOT in the delegated set, so a user
  scope could not own AllowedCPUs/IOWeight/... anyway: linger is a
  prerequisite for a user-manager route, not a sufficient blessing.

one-time owner blessings (pick one):
  1. sudoers (visudo) — concedes exactly "$ISO_RUN_USER may create root
     transient scopes with arbitrary properties, no password":
       $ISO_RUN_USER ALL=(root) NOPASSWD: /usr/bin/systemd-run --scope --unit=$ISO_UNIT *
     (a sudoers * spans whole argument strings — this is as tight as
     systemd-run permits; if too broad for the owner, use option 2)
  2. nothing persistent: the owner runs the command above BY HAND,
     interactively, once per gate — the default posture on this host.

io caps are OFF by default: io.max on $ISO_BENCH_DEV caps the GATE's own
I/O and the value must come from a measured dedicated dig (the digest's
rule: measure, do not guess). Measured this session: 1 GiB direct read
4.5 GB/s; one 32 MiB direct write 31.6 MB/s (single datapoint). Export
ISO_IO_READ_MAX / ISO_IO_WRITE_MAX (bare values, e.g. 1200M) once the
p58 step-0 dry-run measures the dedicated-dig throughput.

after the run: with ISO_STAT_DIR set, the scope's cpu/io/memory.stat are
copied there from inside the command (the transient scope vanishes at
exit). Pair every gate with scripts/gate-noise-preflight.sh (--watch
beside long runs) and stamp the environment class with the walls.
EOF
}

if [ "$PRINT_ONLY" -eq 1 ]; then
  emit_print_only
  exit 0
fi

# refusing posture: probe passwordless sudo FIRST — a gate must never
# sit at a password prompt
if ! sudo -n true 2>/dev/null; then
  echo "REFUSING: passwordless sudo unavailable (sudo -n true fails on this host)." >&2
  echo "A gate must never hang on a password prompt. Re-run with --print-only," >&2
  echo "have the owner bless one of the documented options, or run the emitted" >&2
  echo "command by hand. Print-only output follows:" >&2
  echo "" >&2
  emit_print_only >&2
  exit 1
fi

exec sudo systemd-run --scope --unit="$ISO_UNIT" "${PROPS[@]}" -- \
  sudo -u "$ISO_RUN_USER" "${INNER[@]}"
