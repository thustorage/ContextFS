#!/usr/bin/env bash
# gate-noise-preflight: certify a quiet window for gate runs (p58 leg 3;
# spec: docs/superpowers/specs/2026-08-21-agentvfs-phase56-capture-arc-
# design.md, "Leg 3 — p58", the fallback path — temporal isolation,
# honestly labeled; this is the check the spec expects to actually run).
#
# WHY (the c46 saga, compressed): all three gate24 MISCALIBRATION stamps
# (#1/#2/#3, scripts/gate24-block-hybrid.sh:19-94) were environment-class
# confusions; p54's same-hour dedicated dig proved 2.5-3.5x tail and 4-9x
# checkpoint inflation with ZERO code delta (stamp #3, :70-94), and the
# stamped contingency — twice (:67-69, :92-94) — reads "gate-environment
# isolation ... never another numeric bump". gate24's precondition "Host
# must be otherwise idle" (:124) was checkable only by hand until now;
# this script makes it a loud, read-only, knobbed certificate to run
# BEFORE a gate and DURING it (--watch). Under a certified-quiet window
# a c46 breach is regression evidence first — the environment excuse
# expires (the spec's inversion).
#
# The measured noise source on this host (2026-08-21, /tmp/p56-leg3-
# digest.md; re-verified at authoring): four gate95-* docker containers,
# Root Dir /mnt/disk/docker, on the bench device — plus the agent session
# itself. Device-accounting facts measured at authoring (controlled 32 +
# 16 MiB oflag=direct writes to /mnt/disk with io.stat watched):
#   - cgroup io.stat charges the WHOLE DISK node (259:0 for nvme0n1);
#     the partition node (259:1) never appears;
#   - io.stat is ancestor-inclusive (the 16 MiB write moved root,
#     system.slice AND ssh.service by exactly 16 MiB each) — so the root
#     cgroup's bench-device line IS the machine total and per-tenant
#     shares must be SUBTRACTED from it, never summed over the tree.
#
# Checks (each LOUD; env knobs, house-defensible defaults):
#   1. loadavg(1m) <= PF_LOAD_FRAC * nproc   (0.25 -> 6.0 on 24 cpus)
#   2. no leftover firecracker/nydusd/memsnap  (gate24:142-145's guard)
#   3. docker: ZERO containers running (any = FAIL — the recorded
#      tenant); per-container recent cpu% + bench-device MB/s reported
#      (docker stats' CPU/Block columns are cumulative-since-start, so
#      "recent" comes from cgroup cpu.stat/io.stat window deltas)
#   4. PSI some avg10: cpu/io <= 2.0%, memory <= 1.0% (io full avg10
#      <= 2.0%) — the 0.4-4.1 s burst class (gate24 stamp #2) recurring
#      every ~30 s sits at 1-13% io-some; 2.0 makes one burst per 10 s
#      window a tripwire, not a certainty
#   5. swap-in-use <= PF_SWAP_MAX_MB (p56c relevance: host swap is
#      pressure history; the guest-scoped swap-clean proof stays the
#      staleness authority)
#   6. MemAvailable >= PF_MEMAVAIL_MIN_GB (8 GiB: a 4 GiB guest + packs
#      with 2x margin on this 60 GiB host)
#   7. Dirty+Writeback <= PF_DIRTY_MAX_MB (a stalled flush draining
#      INTO the gate's first cells)
#   8. bench-mount free >= PF_DISK_FREE_MIN_GB (100 GiB; the Phase 44
#      ENOSPC lesson — ~1.1 TB hand-swept, gate24:503-505)
#   9. other-cgroup bench-device I/O over the sample window: root total
#      MINUS the invoker's own subtree (a --watch beside a gate launched
#      from this same shell never blames the gate) MINUS PF_EXCLUDE_CG
#      (default the p58 isolation scope), <= PF_CGIO_MAX_MB_S. The
#      invoker-subtree rate is REPORTED, not certified: the agent session
#      is a recorded tenant but cannot fail a certificate it issues from
#      inside itself — its device pressure is what the PSI lines catch.
#
# --watch <seconds>: re-sample every PF_WATCH_INTERVAL s for the run
# window; the verdict aggregates worst-of across samples. Exit 0 only on
# full PASS. Every verdict names the window so a stamp can quote its
# environment class (dedicated / certified-quiet / shared).
#
# Usage: bash scripts/gate-noise-preflight.sh               # one window
#        bash scripts/gate-noise-preflight.sh --watch 1800  # beside a gate
# Read-only; writes nothing anywhere. Host tooling — no repo deps.
set -euo pipefail

PF_MOUNT="${PF_MOUNT:-/mnt/disk}"
PF_LOAD_FRAC="${PF_LOAD_FRAC:-0.25}"
PF_PSI_CPU_SOME10="${PF_PSI_CPU_SOME10:-2.0}"
PF_PSI_IO_SOME10="${PF_PSI_IO_SOME10:-2.0}"
PF_PSI_IO_FULL10="${PF_PSI_IO_FULL10:-2.0}"
PF_PSI_MEM_SOME10="${PF_PSI_MEM_SOME10:-1.0}"
PF_SWAP_MAX_MB="${PF_SWAP_MAX_MB:-1024}"
PF_MEMAVAIL_MIN_GB="${PF_MEMAVAIL_MIN_GB:-8}"
PF_DIRTY_MAX_MB="${PF_DIRTY_MAX_MB:-256}"
PF_DISK_FREE_MIN_GB="${PF_DISK_FREE_MIN_GB:-100}"
PF_CGIO_MAX_MB_S="${PF_CGIO_MAX_MB_S:-20}"
PF_DELTA_WINDOW_S="${PF_DELTA_WINDOW_S:-5}"
PF_WATCH_INTERVAL="${PF_WATCH_INTERVAL:-15}"
PF_EXCLUDE_CG="${PF_EXCLUDE_CG:-/system.slice/agentvfs-gate-iso.scope}"

WATCH=0
while [ $# -gt 0 ]; do
  case "$1" in
    --watch) WATCH="${2:?--watch needs <seconds>}"; shift 2 ;;
    *) echo "usage: $0 [--watch <seconds>]   (knobs: PF_*, see header)" >&2; exit 64 ;;
  esac
done

log() { echo "[$(date +%H:%M:%S)] $*"; }
PASS_N=0; FAIL_N=0
pok()  { echo "PREFLIGHT_PASS $*"; PASS_N=$((PASS_N + 1)); }
pbad() { echo "PREFLIGHT_FAIL $*"; FAIL_N=$((FAIL_N + 1)); }
note() { echo "    $*"; }
le() { awk -v a="$1" -v b="$2" 'BEGIN{exit !(a+0 <= b+0)}'; }
ge() { awk -v a="$1" -v b="$2" 'BEGIN{exit !(a+0 >= b+0)}'; }

# bench device = the WHOLE DISK backing PF_MOUNT (io.stat charges the
# disk node, never the partition — measured 2026-08-21, see header)
SRC="$(findmnt -no SOURCE "$PF_MOUNT")"
PK="$(lsblk -no pkname "$SRC" | head -1)"
if [ -n "$PK" ]; then BENCH_DEV="/dev/$PK"; else BENCH_DEV="$SRC"; fi
MAJMIN="$(lsblk -no MAJ:MIN "$BENCH_DEV" | head -1 | tr -d ' ')"
SELF_CG="$(sed 's/^0:://' /proc/self/cgroup)"
NCPU="$(nproc)"
MAXLOAD="$(awk -v n="$NCPU" -v f="$PF_LOAD_FRAC" 'BEGIN{printf "%.2f", n*f}')"

# inclusive bench-device bytes of one cgroup (relative path; "" = root).
# io.stat is ancestor-inclusive, so a cgroup's value covers its subtree.
cg_bytes() {
  awk -v d="$MAJMIN" '$1==d {for (i=2;i<=NF;i++){split($i,kv,"=");
    if (kv[1]=="rbytes"||kv[1]=="wbytes") s+=kv[2]}} END {print s+0}' \
    "/sys/fs/cgroup$1/io.stat" 2>/dev/null || echo 0
}
# cpu.stat usage_usec of one cgroup (recent-cpu numerator for containers)
cg_cpu_usec() {
  awk '/^usage_usec /{print $2}' "/sys/fs/cgroup$1/cpu.stat" 2>/dev/null || echo 0
}
psi10() { awk -v t="$2" '$1==t {split($2,a,"="); print a[2]}' "/proc/pressure/$1"; }
dock_scopes() { ls -d /sys/fs/cgroup/system.slice/docker-*.scope 2>/dev/null || true; }

sample_once() {  # <window-s> <tag>
  local win="$1" tag="$2"
  log "== sample $tag (window ${win}s, bench dev $BENCH_DEV $MAJMIN)"

  # 1. loadavg vs nproc
  local l1; l1="$(cut -d' ' -f1 /proc/loadavg)"
  if le "$l1" "$MAXLOAD"; then pok "loadavg1 ${l1} <= ${MAXLOAD} (${NCPU} cpus x ${PF_LOAD_FRAC})"
  else pbad "loadavg1 ${l1} > ${MAXLOAD} (${NCPU} cpus x ${PF_LOAD_FRAC})"; fi

  # 2. leftover gate processes (the gate24 guard)
  local bad_pids="" p
  for p in firecracker nydusd memsnap; do
    if pgrep -x "$p" >/dev/null 2>&1; then
      bad_pids="$bad_pids $p:$(pgrep -x "$p" | paste -sd, -)"
    fi
  done
  if [ -z "$bad_pids" ]; then pok "no_leftover firecracker/nydusd/memsnap"
  else pbad "leftover_processes — kill first:${bad_pids}"; fi

  # 3. docker (the recorded tenant)
  if ! command -v docker >/dev/null 2>&1; then
    pok "docker_not_installed"
  elif ! DPS="$(docker ps --format '{{.ID}} {{.Names}}' 2>/dev/null)"; then
    pbad "docker_ps_failed — cannot certify (dockerd unreachable)"
  elif [ -z "$DPS" ]; then
    pok "docker_quiet (0 containers running)"
  else
    pbad "docker_containers_running ($(printf '%s\n' "$DPS" | wc -l)) — the recorded bench-device tenant:$(printf '%s\n' "$DPS" | awk '{printf " %s", $2}')"
    docker stats --no-stream --format '{{.Name}} cpu={{.CPUPerc}} block={{.BlockIO}} (cumulative-since-start, NOT recent)' 2>/dev/null | sed 's/^/    /' || true
  fi

  # 4. PSI snapshots
  if [ -d /proc/pressure ]; then
    local cs is iff ms
    cs="$(psi10 cpu some)"; is="$(psi10 io some)"
    iff="$(psi10 io full)"; ms="$(psi10 memory some)"
    note "psi avg10: cpu.some=${cs} io.some=${is} io.full=${iff} mem.some=${ms} mem.full=$(psi10 memory full)"
    if le "$cs" "$PF_PSI_CPU_SOME10"; then pok "psi_cpu_some10 ${cs} <= ${PF_PSI_CPU_SOME10}"
    else pbad "psi_cpu_some10 ${cs} > ${PF_PSI_CPU_SOME10}"; fi
    if le "$is" "$PF_PSI_IO_SOME10"; then pok "psi_io_some10 ${is} <= ${PF_PSI_IO_SOME10}"
    else pbad "psi_io_some10 ${is} > ${PF_PSI_IO_SOME10}"; fi
    if le "$iff" "$PF_PSI_IO_FULL10"; then pok "psi_io_full10 ${iff} <= ${PF_PSI_IO_FULL10}"
    else pbad "psi_io_full10 ${iff} > ${PF_PSI_IO_FULL10}"; fi
    if le "$ms" "$PF_PSI_MEM_SOME10"; then pok "psi_mem_some10 ${ms} <= ${PF_PSI_MEM_SOME10}"
    else pbad "psi_mem_some10 ${ms} > ${PF_PSI_MEM_SOME10}"; fi
  else
    pbad "psi_unavailable (/proc/pressure missing — cannot certify)"
  fi

  # 5-7. memory picture
  local swap_mb mavail_gb dirty_mb
  swap_mb="$(awk '/^SwapTotal:/{t=$2}/^SwapFree:/{f=$2}END{print (t-f)/1024}' /proc/meminfo)"
  mavail_gb="$(awk '/^MemAvailable:/{printf "%.1f", $2/1048576}' /proc/meminfo)"
  dirty_mb="$(awk '/^Dirty:/{d=$2}/^Writeback:/{w=$2}/^WritebackTmp:/{x=$2}END{print (d+w+x)/1024}' /proc/meminfo)"
  if le "$swap_mb" "$PF_SWAP_MAX_MB"; then pok "swap_in_use ${swap_mb} MiB <= ${PF_SWAP_MAX_MB}"
  else pbad "swap_in_use ${swap_mb} MiB > ${PF_SWAP_MAX_MB} (pressure history; p56c's guest-scoped proof is the staleness authority)"; fi
  if ge "$mavail_gb" "$PF_MEMAVAIL_MIN_GB"; then pok "mem_available ${mavail_gb} GiB >= ${PF_MEMAVAIL_MIN_GB}"
  else pbad "mem_available ${mavail_gb} GiB < ${PF_MEMAVAIL_MIN_GB}"; fi
  if le "$dirty_mb" "$PF_DIRTY_MAX_MB"; then pok "dirty_writeback ${dirty_mb} MiB <= ${PF_DIRTY_MAX_MB}"
  else pbad "dirty_writeback ${dirty_mb} MiB > ${PF_DIRTY_MAX_MB} (a stalled flush would drain into the gate)"; fi
  note "mem: $(free -h | awk 'NR==2{print "used="$3" free="$4" avail="$7}')"

  # 8. bench-mount free space
  local free_gb; free_gb="$(df -B1G --output=avail "$PF_MOUNT" | tail -1 | tr -d ' ')"
  if ge "$free_gb" "$PF_DISK_FREE_MIN_GB"; then pok "bench_free ${free_gb} GiB >= ${PF_DISK_FREE_MIN_GB} (${PF_MOUNT} on ${BENCH_DEV} ${MAJMIN})"
  else pbad "bench_free ${free_gb} GiB < ${PF_DISK_FREE_MIN_GB} (${PF_MOUNT}) — the Phase 44 ENOSPC lesson"; fi

  # 9. bench-device cgroup I/O over the window (sleeps win seconds).
  # others = root total - invoker subtree - PF_EXCLUDE_CG (io.stat is
  # ancestor-inclusive, so subtraction — not a tree sum — is the math).
  local s n
  declare -A T0B T0C
  for s in $(dock_scopes); do
    n="$(basename "$s")"
    T0B["$n"]="$(cg_bytes "${s#/sys/fs/cgroup}")"
    T0C["$n"]="$(cg_cpu_usec "${s#/sys/fs/cgroup}")"
  done
  local t0_tot t0_self t0_excl t1_tot t1_self t1_excl
  t0_tot="$(cg_bytes "")"; t0_self="$(cg_bytes "$SELF_CG")"; t0_excl="$(cg_bytes "$PF_EXCLUDE_CG")"
  sleep "$win"
  t1_tot="$(cg_bytes "")"; t1_self="$(cg_bytes "$SELF_CG")"; t1_excl="$(cg_bytes "$PF_EXCLUDE_CG")"
  local others_rate self_rate d_bytes d_usec
  others_rate="$(awk -v a="$t0_tot" -v b="$t0_self" -v c="$t0_excl" \
    -v x="$t1_tot" -v y="$t1_self" -v z="$t1_excl" -v w="$win" \
    'BEGIN{printf "%.2f", ((x-y-z)-(a-b-c))/1048576/w}')"
  self_rate="$(awk -v a="$t0_self" -v b="$t1_self" -v w="$win" \
    'BEGIN{printf "%.2f", (b-a)/1048576/w}')"
  for s in $(dock_scopes); do
    n="$(basename "$s")"
    d_bytes=$(( $(cg_bytes "${s#/sys/fs/cgroup}") - ${T0B["$n"]} ))
    d_usec=$(( $(cg_cpu_usec "${s#/sys/fs/cgroup}") - ${T0C["$n"]} ))
    note "docker ${n#docker-}: bench-io $(awk -v b="$d_bytes" -v w="$win" 'BEGIN{printf "%.2f", b/1048576/w}') MB/s, recent cpu $(awk -v u="$d_usec" -v w="$win" 'BEGIN{printf "%.2f", u/1e6/w*100}')%"
  done
  note "invoker subtree (${SELF_CG}) bench-io ${self_rate} MB/s — reported, not certified (the session cannot fail its own certificate; PSI carries its pressure)"
  if le "$others_rate" "$PF_CGIO_MAX_MB_S"; then pok "bench_io_others ${others_rate} MB/s <= ${PF_CGIO_MAX_MB_S} (root minus self minus excluded scope)"
  else pbad "bench_io_others ${others_rate} MB/s > ${PF_CGIO_MAX_MB_S} (root minus self minus excluded scope)"; fi
}

MODE="single-shot, window ${PF_DELTA_WINDOW_S}s"
if [ "$WATCH" -gt 0 ]; then
  MODE="--watch ${WATCH}s, interval ${PF_WATCH_INTERVAL}s"
  log "gate-noise-preflight: watching for ${WATCH}s (interval ${PF_WATCH_INTERVAL}s)"
  end=$(( $(date +%s) + WATCH )); k=0
  while [ "$(date +%s)" -lt "$end" ]; do
    k=$((k + 1))
    sample_once "$PF_WATCH_INTERVAL" "watch-$k"
  done
else
  log "gate-noise-preflight: one ${PF_DELTA_WINDOW_S}s window"
  sample_once "$PF_DELTA_WINDOW_S" "single"
fi

echo ""
echo "PREFLIGHT_SUMMARY pass=$PASS_N fail=$FAIL_N (${MODE})"
if [ "$FAIL_N" -eq 0 ]; then
  echo "PREFLIGHT_VERDICT: PASS (certified-quiet; ${MODE})"
  exit 0
fi
echo "PREFLIGHT_VERDICT: FAIL (${MODE}) — environment class: shared; do not stamp gate walls from this window"
exit 1
