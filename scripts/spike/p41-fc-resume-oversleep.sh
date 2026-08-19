#!/usr/bin/env bash
# p41 — FC PAUSE/RESUME OVER-SLEEP MINIMAL REPRO (2026-08-19). The p32
# spike's ticker gremlin, isolated: is a plain Firecracker guest's
# CLOCK_REALTIME nanosleep enough to reproduce the ~10-11 s over-sleep at
# the first >=0.5 s sleep after the SECOND Pause/Resume cycle — with ZERO
# agentvfs involvement (no nydusd, no virtiofs, no served pages)?
#
#   s500   p32's ticker shape: 500 ms clock_nanosleep(CLOCK_REALTIME)
#   s50    the exec-loop class: 50 ms (p32's unaffected control)
#
# Four pauses in p32's rhythm (checkpoint ~1 s, rollback ~50 ms, twice),
# each bracketed by guest-side marks carrying /proc/uptime, and every
# sleep line carries its CLOCK_MONOTONIC completion time — so the
# analyzer separates STRADDLERS (in-flight across a pause; expected
# extension ~= the pause length) from POST-RESUME starts (the p32
# anomaly class: an over-sleep with no pause to blame).
#   P41_REPRODUCED  a post-resume sleep exceeds req + 2 s of excess
#   P41_CLEAN       only straddle extensions (or nothing) observed
# Firing was ~half the runs in p32 (4/7) — gauge by repetition.
#
# Arms (VHOSTUSER env):
#   0 (default) — pure FC: no devices, no nydusd. RESULT 2026-08-19:
#                 8/8 CLEAN (2 pilots + 6 runs) — plain FC pause/resume +
#                 CLOCK_REALTIME nanosleep is NOT sufficient; p32's shape
#                 carries a necessary ingredient the minimal guest lacks.
#   1           — add the vhost-user ingredient: plain nydusd (NO agentvfs
#                 layer) serving the fixture bootstrap, virtiofs mounted,
#                 a light reader loop for FUSE traffic across the pauses.
#                 Discriminates "FC + vhost-user pause/resume" (the Gate
#                 12 warmup-9 neighborhood) from anything agentvfs-side.
#                 RESULT 2026-08-19: 7/7 CLEAN (pilot + 6 runs) — the
#                 device + traffic are not sufficient either. The untested
#                 ingredients, in suspicion order: the sleepers' SERVED
#                 text pages (p32's ticker rides the swap; both arms here
#                 run initrd-resident sleepers — a read-only plain-nydus
#                 mount can't carry a probe binary), the agentvfs swap
#                 DURING the pause (both arms idle the daemon through it),
#                 2 GiB guests, the 7-probe storm. The anomaly stays
#                 p32-shaped (4/7 there), absorbed spike-side by the p32
#                 poll window; mechanism open, recorded in docs/explore.md.
#
# Usage: OUT=<dir> [VHOSTUSER=1] bash scripts/spike/p41-fc-resume-oversleep.sh
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p41-fc-resume-oversleep}"
FIX=/mnt/disk/agentstate/fc-fixture
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
NYDUSD=$ROOT/target/release/nydusd
VHOSTUSER=${VHOSTUSER:-0}

if pgrep -x firecracker >/dev/null || { [[ $VHOSTUSER = 1 ]] && pgrep -x nydusd >/dev/null; }; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
[ -x "$FC" ] || { echo "missing $FC" >&2; exit 1; }
[ -f "$FIX/vmlinuz" ] || { echo "missing $FIX/vmlinuz" >&2; exit 1; }
if [[ $VHOSTUSER = 1 ]]; then
  [ -x "$NYDUSD" ] || { echo "missing $NYDUSD" >&2; exit 1; }
  [ -f "$FIX/pytest-dev__pytest-5631/boot.rafs" ] || { echo "fixture boot.rafs missing" >&2; exit 1; }
fi

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

gcc -static -O2 -Wall -Wextra -o "$OUT/p41probe" "$ROOT/scripts/spike/p41probe.c"

# --- vhost-user arm: plain nydusd (NO agentvfs layer) on the fixture image --
if [[ $VHOSTUSER = 1 ]]; then
  log "starting plain nydusd (no agentvfs section)"
  cat > "$OUT/cfg.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$FIX/pytest-dev__pytest-5631/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true }
}
JSON
  "$NYDUSD" virtiofs --sock "$OUT/vhost.sock" --rlimit-nofile 0 \
    --apisock "$OUT/api.sock" --log-file "$OUT/nydusd.log" \
    --config "$OUT/cfg.json" --bootstrap "$FIX/pytest-dev__pytest-5631/boot.rafs" &
  PIDS+=($!)
  for _ in $(seq 150); do [ -S "$OUT/vhost.sock" ] && break; sleep 0.2; done
  [ -S "$OUT/vhost.sock" ] || { tail -n 30 "$OUT/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }
fi

# --- minimal initrd: busybox + probe + init (virtiofs.ko only in the
#     vhost-user arm — the pure-FC arm carries NO device by design) --------
PROBE=$OUT/irfs-p41
rm -rf "$PROBE"; mkdir -p "$PROBE/bin" "$PROBE/proc" "$PROBE/dev" "$PROBE/mnt"
cp "$(command -v busybox)" "$PROBE/bin/busybox"
cp "$OUT/p41probe" "$PROBE/bin/p41probe"
if [[ $VHOSTUSER = 1 ]]; then
  # the module must match the FIXTURE's vmlinuz, not the host's running
  # kernel (2026-08-19: the host /lib/modules copy insmods as "invalid
  # module format" in the guest)
  mkdir -p "$PROBE/lib/modules"
  cp "$FIX/irfs/lib/modules/virtiofs.ko" "$PROBE/lib/modules/virtiofs.ko"
fi
cat > "$PROBE/init" <<EOF
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t devtmpfs devtmpfs /dev || true
if [[ $VHOSTUSER = 1 ]]; then
  insmod /lib/modules/virtiofs.ko
  mount -t virtiofs agentvfs /mnt || echo "ASRUN_FATAL: virtiofs mount failed"
  # light FUSE traffic across the pauses (the p32 guest had it; pure-FC did not)
  ( while :; do ls /mnt > /dev/null 2>&1; cat /mnt/etc/hostname > /dev/null 2>&1; sleep 0.1; done ) &
fi
p41probe slp s500 500 90 &
p41probe slp s50 50 700 &
echo P41_INIT_DONE
while :; do
  read l < /dev/console
  case "\$l" in
    P*|R*)  read u _ < /proc/uptime; echo "P41_MARK \$l up=\$u" ;;
    OFF)    break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p41.cpio.gz"

# --- boot (no block, no fs, no net) ----------------------------------------
log "booting the minimal repro guest"
: > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p41-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [ -S "$OUT/fc.sock" ] && break; sleep 0.1; done
[ -S "$OUT/fc.sock" ] || { tail -n 20 "$OUT/fc.log" >&2; echo "FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$OUT/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code"; exit 1; }
}
wait_guest() { # <marker> <timeout-s>
  local t0=$SECONDS
  until grep -q "$1" "$OUT/guest.log" 2>/dev/null; do
    (( SECONDS - t0 > $2 )) && { tail -n 30 "$OUT/guest.log" >&2; echo "timeout waiting for $1" >&2; exit 1; }
    grep -q 'ASRUN_FATAL' "$OUT/guest.log" && { tail -n 30 "$OUT/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
    sleep 0.1
  done
}
pause_resume() { # <tag> <hold-s>
  echo "P$1" > "$OUT/fifo"
  fcapi PATCH /vm '{"state": "Paused"}'
  sleep "$2"
  fcapi PATCH /vm '{"state": "Resumed"}'
  echo "R$1" > "$OUT/fifo"
}

fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 256}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz\",
  \"initrd_path\": \"$OUT/irfs-p41.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
if [[ $VHOSTUSER = 1 ]]; then
  fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$OUT/vhost.sock\", \"tag\": \"agentvfs\"}"
fi
fcapi PUT /actions '{"action_type": "InstanceStart"}'

wait_guest P41_INIT_DONE 60
sleep 6                          # baseline
log "cycle 1: checkpoint-like pause, then rollback-like"
pause_resume 1 1
sleep 4
pause_resume 2 0.05
sleep 6
log "cycle 2: same pair again"
pause_resume 3 1
sleep 4
pause_resume 4 0.05
wait_guest 'P41_DONE s500' 90    # an over-sleep makes this late; 90 s headroom
echo OFF > "$OUT/fifo"
sleep 2

# --- analysis ----------------------------------------------------------------
python3 - "$OUT/guest.log" <<'PYEOF' | tee -a "$OUT/summary.txt"
import re, sys
logf = open(sys.argv[1], errors="replace").read()
marks = {}   # tag -> mono ms (guest uptime at the mark)
rows = {"s500": [], "s50": []}
for line in logf.splitlines():
    m = re.search(r"P41_MARK (\S+) up=([0-9.]+)", line)
    if m:
        marks[m.group(1)] = float(m.group(2)) * 1000
        continue
    m = re.search(r"P41_SLP (\S+) i=(\d+) req=(\d+) mono=(\d+) real=(\d+) at=(\d+)", line)
    if m:
        rows.setdefault(m.group(1), []).append(
            dict(i=int(m.group(2)), req=int(m.group(3)), mono=int(m.group(4)),
                 real=int(m.group(5)), at=int(m.group(6))))
pauses = []  # (tag, pause_ms, resume_ms)
for k in sorted({t[1:] for t in marks if t.startswith("P")}):
    if f"P{k}" in marks and f"R{k}" in marks:
        pauses.append((k, marks[f"P{k}"], marks[f"R{k}"]))
print("pauses: " + ", ".join(f"{t}={r-p:.0f}ms" for t, p, r in pauses))
anomalies, odd = [], []
for tag, rs in rows.items():
    if not rs:
        odd.append(f"{tag}: no sleep lines"); continue
    worst = max(rs, key=lambda r: r["mono"])
    print(f"{tag}: {len(rs)} sleeps, worst mono={worst['mono']} ms (req={worst['req']}) at i={worst['i']}")
    for r in rs:
        start = r["at"] - r["mono"]
        straddle = next(((t, p, q) for t, p, q in pauses if start < q and r["at"] > p), None)
        excess = r["mono"] - r["req"] - ((straddle[2] - straddle[1]) if straddle else 0)
        if excess >= 2000:
            where = f"straddles pause {straddle[0]}" if straddle else "post-resume start"
            anomalies.append(
                f"{tag} i={r['i']} ({where}): mono={r['mono']} real={r['real']} req={r['req']}"
                f" excess={excess:.0f} ms"
                + ("" if abs(r["mono"] - r["real"]) < 500 else f" REALTIME-divergent={r['real']-r['mono']} ms"))
print("P41_VERDICT: " + ("REPRODUCED — " + "; ".join(anomalies) if anomalies
      else "CLEAN (only straddle extensions, none anomalous)" if not odd
      else "ODD — " + "; ".join(odd)))
# informational spike: the verdict rides the report, not the exit code
PYEOF
