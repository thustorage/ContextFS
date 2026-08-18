#!/usr/bin/env bash
# p30 — SINGLE-FILE RESTORE end-to-end (the wired Phase-28 inverse harvest):
# POST /api/v2/agentvfs/block/restore_path through the REAL daemon must
# regenerate one path as committed at an OLD root inside an OFFLINE copy of
# the current checkpoint's upper — the adapter's rollback/fork rebind shape —
# with every other path of the current generation left untouched.
#
# Flow (all standalone, no harness): mini block-prepare (daemon + root0 +
# ensure_image) → probe boot A writes /etc/p30-marker="p30 v1" → checkpoint
# R1 → probe boot B (same live upper, the in-generation continuation)
# overwrites the marker with "p30 v2" and adds /etc/p30-only-v2 → checkpoint
# R2 → ensure_image(R2) for a cold proof boot → the REBIND: sparse-copy
# upper-R2.img -> upper-live.img (the triple artifact stays immutable) and
# POST restore_path {root: R1, path: /etc/p30-marker, upper: upper-live.img}
# → a COLD proof VM (empty page cache — the upper_restore coherence
# contract: never restore into an upper a warm VM may hold) boots
# vda=image@R2 + vdb=upper-live.img and reads the marker back as "p30 v1"
# (restored) while /etc/p30-only-v2 (R2 content) is untouched. A dir-path
# call must be rejected non-2xx.
#
# Usage: OUT=<dir> bash scripts/spike/p30-file-restore.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p30-file-restore}"
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
STORE_DUMP=$ROOT/target/debug/store_dump

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC" "$STORE_DUMP"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done

rm -rf "$OUT"; mkdir -p "$OUT/images/uppers"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

# --- mini block-prepare ----------------------------------------------------
python3 - "$OUT" "$FIX/$IID" <<'PYEOF'
import json, sys
out, fix = sys.argv[1], sys.argv[2]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/blobs"}},
    "cache": {"type": "blobcache", "compressed": False, "validate": False,
              "filecache": {"work_dir": out + "/cache"}},
    "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
    "agentvfs": {"store": out + "/store", "branch": "main", "dax": False,
                 "dax_prefixes": ["/opt/miniconda3", "/usr"],
                 "dax_exclude_prefixes": ["/opt/miniconda3/conda-meta"],
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0,
                 "block": {"images_dir": out + "/images", "upper_mb": 512}},
}
open(out + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF
"$NYDUSD" virtiofs --sock "$OUT/vhost.sock" --rlimit-nofile 0 \
  --apisock "$OUT/api.sock" --log-file "$OUT/nydusd.log" \
  --config "$OUT/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$OUT/api.sock" ] && break; sleep 0.2; done
[ -S "$OUT/api.sock" ] || { tail -n 30 "$OUT/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }
api() { # <method> <path> [json]
  curl -sS --unix-socket "$OUT/api.sock" -X "$1" \
    ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"
}

truncate -s 512M "$OUT/images/upper-fresh.img"
mke2fs -q -t ext4 -F "$OUT/images/upper-fresh.img" > /dev/null
printf 'mkdir /upper\nmkdir /work\n' > "$OUT/mk.cmds"
debugfs -w -f "$OUT/mk.cmds" "$OUT/images/upper-fresh.img" > /dev/null 2>&1
rm -f "$OUT/mk.cmds"
ln -sfn "$OUT/images/upper-fresh.img" "$OUT/images/upper.img"
ROOT0=$(api POST /api/v2/agentvfs/checkpoint | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
[ -n "$ROOT0" ] || { echo "root0 checkpoint failed" >&2; exit 1; }
rep=$(api POST /api/v2/agentvfs/block/ensure_image "{\"root\": \"$ROOT0\", \"fresh_upper\": false}")
IMG0=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin)['image'])")
[ -f "$IMG0" ] || { echo "ensure_image(root0) failed: $rep" >&2; exit 1; }
ln -sfn "$IMG0" "$OUT/images/base.ext4"

# --- one probe initrd, three modes (kernel arg p30mode=) --------------------
PROBE=$OUT/irfs-p30
rm -rf "$PROBE"; cp -a "$FIX/irfs-block-overlay" "$PROBE"
cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
[ -e /lib/modules/overlay.ko ] && insmod /lib/modules/overlay.ko || echo "ASRUN_FATAL: no overlay.ko"
i=0; while [ ! -e /dev/vdb ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
[ -e /dev/vda ] && [ -e /dev/vdb ] || echo "ASRUN_FATAL: missing drive pair (vda/vdb)"
mkdir -p /robase /rwupper /newroot
mount -t ext4 -o ro /dev/vda /robase || echo "ASRUN_FATAL: base mount failed"
mount -t ext4 -o rw /dev/vdb /rwupper || echo "ASRUN_FATAL: upper mount failed"
mount -t overlay overlay -o lowerdir=/robase,upperdir=/rwupper/upper,workdir=/rwupper/work /newroot \
  || echo "ASRUN_FATAL: overlay mount failed"
mode=$(sed -n 's/.*p30mode=\([a-z0-9]*\).*/\1/p' /proc/cmdline)
case "$mode" in
  write1)
    echo "p30 v1" > /newroot/etc/p30-marker
    sync
    echo "P30_BOOT_DONE mode=$mode"
    ;;
  write2)
    echo "p30 v2" > /newroot/etc/p30-marker
    echo "p30 only at v2" > /newroot/etc/p30-only-v2
    sync
    echo "P30_BOOT_DONE mode=$mode"
    ;;
  prove)
    m=$(cat /newroot/etc/p30-marker 2>/dev/null)
    o=$(cat /newroot/etc/p30-only-v2 2>/dev/null)
    echo "P30_PROOF marker='$m' onlyv2='$o'"
    echo "P30_BOOT_DONE mode=$mode"
    ;;
  *) echo "ASRUN_FATAL: unknown p30mode '$mode'" ;;
esac
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p30.cpio.gz"

# --- boot helper: one cold FC per mode, reaped at its DONE marker ----------
boot_mode() { # <mode> <vda> <vdb>
  local tag=$1 vda=$2 vdb=$3
  : > "$OUT/guest-$tag.log"
  mkfifo "$OUT/fifo-$tag"; exec {FD}<>"$OUT/fifo-$tag"
  ( cd "$OUT" && exec "$FC" --api-sock "fc-$tag.sock" --id "p30-$tag-$$" ) \
    <&"$FD" > "$OUT/guest-$tag.log" 2> "$OUT/fc-$tag.log" &
  local fcpid=$!
  PIDS+=($fcpid)
  for _ in $(seq 100); do [ -S "$OUT/fc-$tag.sock" ] && break; sleep 0.1; done
  [ -S "$OUT/fc-$tag.sock" ] || { tail -n 20 "$OUT/fc-$tag.log" >&2; echo "FC socket never appeared ($tag)" >&2; exit 1; }
  local code
  fc() {
    code=$(curl -sS --unix-socket "$OUT/fc-$tag.sock" -X "$1" -H 'Content-Type: application/json' \
             ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
    [[ $code == 2* ]] || { echo "fc($tag) $1 $2 -> $code" >&2; exit 1; }
  }
  fc PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
  fc PUT /boot-source "{
    \"kernel_image_path\": \"$FIX/vmlinuz-dax\",
    \"initrd_path\": \"$OUT/irfs-p30.cpio.gz\",
    \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3 p30mode=$tag\"
  }"
  fc PUT /drives/vda "{\"drive_id\": \"vda\", \"path_on_host\": \"$vda\", \"is_root_device\": false, \"is_read_only\": true}"
  fc PUT /drives/vdb "{\"drive_id\": \"vdb\", \"path_on_host\": \"$vdb\", \"is_root_device\": false, \"is_read_only\": false}"
  fc PUT /actions '{"action_type": "InstanceStart"}'
  local t0=$SECONDS
  until grep -q P30_BOOT_DONE "$OUT/guest-$tag.log" 2>/dev/null; do
    (( SECONDS - t0 > 120 )) && { tail -n 30 "$OUT/guest-$tag.log" >&2; echo "probe timeout ($tag)" >&2; exit 1; }
    grep -q 'ASRUN_FATAL' "$OUT/guest-$tag.log" && { tail -n 30 "$OUT/guest-$tag.log" >&2; echo "fatal in guest ($tag)" >&2; exit 1; }
    sleep 1
  done
  kill "$fcpid" 2>/dev/null || true; wait "$fcpid" 2>/dev/null || true
}

checkpoint() { # -> the new root on stdout
  local rep r
  rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "checkpoint verb failed: $rep" >&2; exit 1; }
  r=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
  [ -n "$r" ] || { echo "no root in checkpoint response: $rep" >&2; exit 1; }
  echo "$rep" | python3 -c "
import json, sys
h = json.load(sys.stdin).get('harvest') or {}
print(f'  harvest: dirs={h.get(\"dirs\")} files={h.get(\"files\")} whiteouts={h.get(\"whiteouts\")}')" >&2
  echo "$r"
}

# --- generation A: the marker at v1 -----------------------------------------
log "boot A: write /etc/p30-marker = 'p30 v1'"
boot_mode write1 "$OUT/images/base.ext4" "$OUT/images/upper.img"
R1=$(checkpoint)
log "R1=$R1"

# --- generation B: marker at v2 + an only-v2 file (same live upper) ---------
log "boot B: marker -> 'p30 v2', add /etc/p30-only-v2"
boot_mode write2 "$OUT/images/base.ext4" "$OUT/images/upper.img"
R2=$(checkpoint)
log "R2=$R2"
[ -f "$OUT/images/uppers/upper-$R2.img" ] || { echo "triple upper leg missing: upper-$R2.img" >&2; exit 1; }

rep=$(api POST /api/v2/agentvfs/block/ensure_image "{\"root\": \"$R2\", \"fresh_upper\": false}")
IMG2=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin)['image'])")
[ -f "$IMG2" ] || { echo "ensure_image(R2) failed: $rep" >&2; exit 1; }

# --- the rebind: fresh offline copy of the R2 upper + the restore verb ------
log "restore_path: /etc/p30-marker as of R1 into an offline copy of the R2 upper"
cp --sparse=always "$OUT/images/uppers/upper-$R2.img" "$OUT/images/uppers/upper-live.img"
rep=$(api POST /api/v2/agentvfs/block/restore_path \
  "{\"root\": \"$R1\", \"path\": \"/etc/p30-marker\", \"upper\": \"$OUT/images/uppers/upper-live.img\"}")
echo "$rep" | python3 -c "
import json, sys
rep = json.load(sys.stdin)
assert rep.get('path') == '/etc/p30-marker' and rep.get('kind') == 'file', f'bad RestoreReport: {rep}'
assert rep.get('whiteout_removed') is False, f'unexpected whiteout removal: {rep}'
print(f\"  RestoreReport: kind={rep['kind']} bytes={rep['bytes']} dirs_minted={rep['dirs_minted']}\")"

# the negative: a DIRECTORY target is refused (a dir restore is a subtree
# restore — unfunded), and the refusal is a non-2xx control error.
code=$(curl -sS --unix-socket "$OUT/api.sock" -X POST -H 'Content-Type: application/json' \
  -d "{\"root\": \"$R1\", \"path\": \"/etc\", \"upper\": \"$OUT/images/uppers/upper-live.img\"}" \
  -o "$OUT/dir-restore-resp.json" -w '%{http_code}' "http://localhost/api/v2/agentvfs/block/restore_path")
[[ $code != 2* ]] || { echo "dir restore_path unexpectedly succeeded: $(cat "$OUT/dir-restore-resp.json")" >&2; exit 1; }
echo "  dir target refused: HTTP $code"

# --- the cold proof boot: marker reads v1, the v2-only file untouched -------
log "proof boot: vda=image@R2, vdb=the restored upper copy (cold VM — the coherence contract)"
boot_mode prove "$IMG2" "$OUT/images/uppers/upper-live.img"
proof=$(grep P30_PROOF "$OUT/guest-prove.log")
echo "$proof"
m=$(echo "$proof" | sed -n "s/.*marker='\([^']*\)'.*/\1/p")
o=$(echo "$proof" | sed -n "s/.*onlyv2='\([^']*\)'.*/\1/p")
[ "$m" = "p30 v1" ] || { echo "marker is '$m', want 'p30 v1' (the R1 content, restored)" >&2; exit 1; }
[ "$o" = "p30 only at v2" ] || { echo "only-v2 is '$o', want 'p30 only at v2' (R2 untouched)" >&2; exit 1; }

echo
echo "P30_VERDICT: PASS (single-file restore through the wired verb: marker back to v1 in the R2 upper, v2-only file untouched, cold-boot proven)"
