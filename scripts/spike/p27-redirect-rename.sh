#!/usr/bin/env bash
# p27 — CONFIG_OVERLAY_FS_REDIRECT_DIR verification (Phase 27; spec:
# docs/superpowers/specs/2026-08-17-agentvfs-phase27-redirect-and-crosshost.md §1).
#
# Question: on the 6.17.13-dax guest kernel (REDIRECT_DIR=y, the kbuild
# overlay.ko now carried by irfs-block-overlay), can the block arm's overlay
# root rename a LOWER dir? The stock kernel answers EXDEV (the recorded
# block-arm deficit). busybox mv cannot answer this — it silently falls back
# to copy+unlink on EXDEV — so the probe is a static rename(2) helper.
#
# Boot A (this script, daemonless — pure overlay semantics): probe initrd =
# the block-overlay layout + a rename probe BEFORE any switch_root, on a
# freshly minted upper (so /etc/alternatives is guaranteed lower). PASS bar:
# RDPROBE_OK. The boot powers off right after the probe — no workload, no
# checkpoint: the redirect residue never meets the harvest (the harvest-side
# loud guard is unit-tested in upper_harvest.rs).
#
# Boot B (regression): one full block-arm fsdig8 linear harness cell on the
# new kernel+initrd — boot, workload, checkpoints, in-run probes must all
# pass, and the daemon log must show no harvest redirect error (the workload
# performs no lower-dir renames; one firing would be loud and reported).
#
# Usage: OUT=<dir> bash scripts/spike/p27-redirect-rename.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p27-rename}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
FC=${AGENTVFS_FC_BIN:-$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker}

# 2026-08-30 (p80): the resident AgentENV server's warm FC pool/sandboxes
# (…/aenv/…) are not ours — only agentstate-cell daemons block.
if pgrep -af 'firecracker|nydusd' | grep -v '/aenv/' | grep -q .; then
  echo "leftover agentstate firecracker/nydusd processes — kill them first" >&2; exit 1
fi

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

# --- rebuild the production block-overlay initrd (pairs overlay.ko with
# vmlinuz-dax; fails loudly if the kbuild module is missing) ---------------
bash "$ROOT/benchmarks/agent-state/block-overlay-initrd.sh" > "$OUT/initrd.log" 2>&1

# --- the rename(2) probe helper (static; busybox mv masks EXDEV) ----------
cat > "$OUT/rdrename.c" <<'EOF'
#include <stdio.h>
#include <errno.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc != 3) { fprintf(stderr, "usage: rdrename OLD NEW\n"); return 64; }
    if (rename(argv[1], argv[2]) == 0) { printf("RDRENAME_OK\n"); return 0; }
    printf("RDRENAME_ERR errno=%d (%s)\n", errno, strerror(errno));
    return errno == EXDEV ? 2 : 3;
}
EOF
gcc -static -O2 -o "$OUT/rdrename" "$OUT/rdrename.c"

# --- probe initrd: block-overlay tree + probe init (no switch_root) -------
SPIKE=$OUT/irfs-rdprobe
rm -rf "$SPIKE"; cp -a "$FIX/irfs-block-overlay" "$SPIKE"
cp "$OUT/rdrename" "$SPIKE/bin/rdrename"
cat > "$SPIKE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
ip link set lo up 2>/dev/null || true
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
[ -e /lib/modules/overlay.ko ] && insmod /lib/modules/overlay.ko || echo "ASRUN_FATAL: no overlay.ko"
i=0; while [ ! -e /dev/vdb ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
[ -e /dev/vda ] && [ -e /dev/vdb ] || echo "ASRUN_FATAL: missing drive pair (vda/vdb)"
mkdir -p /robase /rwupper /newroot
mount -t ext4 -o ro /dev/vda /robase || echo "ASRUN_FATAL: base mount failed"
mount -t ext4 -o rw /dev/vdb /rwupper || echo "ASRUN_FATAL: upper mount failed"
mount -t overlay overlay -o lowerdir=/robase,upperdir=/rwupper/upper,workdir=/rwupper/work /newroot \
  || echo "ASRUN_FATAL: overlay mount failed"
# THE PROBE: rename a LOWER dir (the upper is freshly minted — everything is
# lower). rename(2) directly: busybox mv would mask EXDEV with copy+unlink.
if [ ! -d /newroot/etc/alternatives ]; then
  echo "RDPROBE_SKIP: no /etc/alternatives in the base image"
else
  out=$(rdrename /newroot/etc/alternatives /newroot/etc/alternatives.rdp)
  echo "RDPROBE forward: $out"
  case "$out" in
    RDRENAME_OK)
      out2=$(rdrename /newroot/etc/alternatives.rdp /newroot/etc/alternatives)
      echo "RDPROBE back: $out2"
      if [ "$out2" = "RDRENAME_OK" ]; then
        n=$(ls /newroot/etc/alternatives 2>/dev/null | wc -l)
        [ "$n" -gt 0 ] && echo "RDPROBE_OK: lower-dir rename + rename-back, content served (entries=$n)" \
                       || echo "RDPROBE_BAD: renamed-back dir serves no content"
      else
        echo "RDPROBE_BAD: forward ok, rename-back failed"
      fi
      ;;
    *EXDEV*|*"errno=18"*) echo "RDPROBE_EXDEV: lower-dir rename refused (redirect_dir absent)";;
    *) echo "RDPROBE_BAD: unexpected $out";;
  esac
fi
echo RDPROBE_DONE
poweroff -f
EOF
chmod +x "$SPIKE/init"
( cd "$SPIKE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-rdprobe.cpio.gz"

# --- drives: the fixture block image (RO) + a fresh upper -----------------
truncate -s 512M "$OUT/upper.img"
mke2fs -q -t ext4 -F "$OUT/upper.img" > /dev/null
printf 'mkdir /upper\nmkdir /work\n' > "$OUT/mk.cmds"
debugfs -w -f "$OUT/mk.cmds" "$OUT/upper.img" > /dev/null 2>&1
rm -f "$OUT/mk.cmds"

# --- boot A: the rename probe ---------------------------------------------
log "boot A: rename probe on vmlinuz-dax + kbuild overlay.ko"
rm -f "$OUT/fc.sock" "$OUT/fifo"; : > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p27-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [[ -S $OUT/fc.sock ]] && break; sleep 0.1; done
[[ -S $OUT/fc.sock ]] || { tail -n 20 "$OUT/fc.log" >&2; echo "FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$OUT/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code" >&2; exit 1; }
}
fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz-dax\",
  \"initrd_path\": \"$OUT/irfs-rdprobe.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
}"
fcapi PUT /drives/vda "{\"drive_id\": \"vda\", \"path_on_host\": \"$FIX/$IID/rootfs.ext4\", \"is_root_device\": false, \"is_read_only\": true}"
fcapi PUT /drives/vdb "{\"drive_id\": \"vdb\", \"path_on_host\": \"$OUT/upper.img\", \"is_root_device\": false, \"is_read_only\": false}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'
t0=$SECONDS
until grep -q RDPROBE_DONE "$OUT/guest.log" 2>/dev/null; do
  (( SECONDS - t0 > 120 )) && { tail -n 30 "$OUT/guest.log" >&2; echo "probe timeout" >&2; exit 1; }
  grep -q 'ASRUN_FATAL' "$OUT/guest.log" && { tail -n 30 "$OUT/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
  sleep 1
done
grep -E 'RDPROBE' "$OUT/guest.log"
grep -q 'RDPROBE_OK' "$OUT/guest.log" && A=ok || A=fail
kill "${PIDS[-1]}" 2>/dev/null || true; PIDS=("${PIDS[@]:0:$((${#PIDS[@]}-1))}")
sleep 0.5
[ "$A" = ok ] || { echo "P27_VERDICT: FAIL (rename probe — see above)"; exit 1; }

# --- boot B: regression — one full block-arm fsdig8 linear cell -----------
log "boot B: block-arm fsdig8 linear regression cell (new kernel + initrd + refreshed fixture)"
( cd "$ROOT/benchmarks/agent-state" && \
  env AGENTVFS_FC_BLOCK=1 AGENTVFS_FC_CENSUS=1 \
      python3 harness.py --adapter agentvfs-fc --instance "$IID" --shape linear \
      --out-dir "$OUT/regression" > "$OUT/regression.log" 2>&1 ) \
  || { echo "regression cell failed — see $OUT/regression.log"; exit 1; }
RUN="$OUT/regression/$IID.agentvfs-fc.linear"
python3 - "$RUN" <<'PYEOF'
import csv, json, sys
run = sys.argv[1]
s = json.load(open(run + "/summary.json"))
assert s.get("rc_validation", {}).get("unexpected", 1) == 0, "rc_validation"
assert s.get("completeness", {}).get("ok"), "completeness"
rows = list(csv.DictReader(open(run + "/run/steps-log.csv")))
pt = [float(r["dur_s"]) for r in rows if r["kind"] == "exec"
      and "python -m pytest testing/" in r["detail"] and "--co" not in r["detail"]]
print(f"boot B: probes ok; pytest step {pt[0] if pt else '?'}s; wall {s['wall_s']}s")
PYEOF
hits=$(grep -c 'trusted.overlay.redirect' "$RUN/run/nydusd.log" 2>/dev/null || true)
echo "boot B: harvest redirect-guard hits: $hits"

echo
echo "P27_VERDICT: PASS (RDPROBE_OK + block-arm regression cell green on vmlinuz-dax/REDIRECT_DIR)"
