#!/usr/bin/env bash
# p28 — redirect reconstruction end-to-end (Phase 28; the REDIRECT_DIR
# follow-through): a REAL guest lower-dir rename (kernel-produced
# trusted.overlay.redirect, not a planted fixture) through the REAL daemon's
# checkpoint harvest must commit as a CAS rename — the origin's entries keep
# their content hashes under the new path, the origin name is gone, and a
# post-rename write into the moved dir lands on top.
#
# Flow (all standalone, no harness): a mini block-prepare (daemon + root0 +
# ensure_image), a probe-initrd boot that renames /etc/alternatives ->
# /etc/alternatives.moved via rename(2), writes a file into the moved dir,
# syncs and powers off; then the host posts the checkpoint verb (the harvest
# parses the final upper image) and store_dump asserts the rename against
# root0's tree (hash-equality per moved entry — no content rewrite).
#
# Usage: OUT=<dir> bash scripts/spike/p28-rename-harvest.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p28-rename-harvest}"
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

# --- the rename(2) helper (busybox mv masks EXDEV with copy+unlink) -------
cat > "$OUT/rdrename.c" <<'EOF'
#include <stdio.h>
#include <errno.h>
#include <string.h>
int main(int argc, char **argv) {
    if (argc != 3) { fprintf(stderr, "usage: rdrename OLD NEW\n"); return 64; }
    if (rename(argv[1], argv[2]) == 0) { printf("RDRENAME_OK\n"); return 0; }
    printf("RDRENAME_ERR errno=%d (%s)\n", errno, strerror(errno));
    return errno == EXDEV ? 2 : 3;
}
EOF
gcc -static -O2 -o "$OUT/rdrename" "$OUT/rdrename.c"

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
IMG=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin)['image'])")
[ -f "$IMG" ] || { echo "ensure_image failed: $rep" >&2; exit 1; }
ln -sfn "$IMG" "$OUT/images/base.ext4"

# --- probe initrd: overlay boot + the rename + a post-rename write --------
PROBE=$OUT/irfs-p28
rm -rf "$PROBE"; cp -a "$FIX/irfs-block-overlay" "$PROBE"
cp "$OUT/rdrename" "$PROBE/bin/rdrename"
cat > "$PROBE/init" <<'EOF'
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
# THE RENAME: a lower dir, rename(2) directly (busybox mv masks EXDEV).
out=$(rdrename /newroot/etc/alternatives /newroot/etc/alternatives.moved)
echo "P28RENAME: $out"
[ "$out" = "RDRENAME_OK" ] || echo "ASRUN_FATAL: rename failed ($out)"
# a post-rename write into the moved dir + a delete inside it (the merge-over-
# origin case), then prove the moved content reads back through the overlay.
echo "p28 post-rename write" > /newroot/etc/alternatives.moved/p28-newfile
rm -f /newroot/etc/alternatives.moved/README
n=$(ls /newroot/etc/alternatives.moved 2>/dev/null | wc -l)
echo "P28MOVED entries=$n"
sync
echo P28_PROBE_DONE
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p28.cpio.gz"

# --- boot ------------------------------------------------------------------
log "booting the rename probe on image@root0"
: > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p28-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [ -S "$OUT/fc.sock" ] && break; sleep 0.1; done
[ -S "$OUT/fc.sock" ] || { tail -n 20 "$OUT/fc.log" >&2; echo "FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$OUT/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code" >&2; exit 1; }
}
fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz-dax\",
  \"initrd_path\": \"$OUT/irfs-p28.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi PUT /drives/vda "{\"drive_id\": \"vda\", \"path_on_host\": \"$OUT/images/base.ext4\", \"is_root_device\": false, \"is_read_only\": true}"
fcapi PUT /drives/vdb "{\"drive_id\": \"vdb\", \"path_on_host\": \"$OUT/images/upper.img\", \"is_root_device\": false, \"is_read_only\": false}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'
t0=$SECONDS
until grep -q P28_PROBE_DONE "$OUT/guest.log" 2>/dev/null; do
  (( SECONDS - t0 > 120 )) && { tail -n 30 "$OUT/guest.log" >&2; echo "probe timeout" >&2; exit 1; }
  grep -q 'ASRUN_FATAL' "$OUT/guest.log" && { tail -n 30 "$OUT/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
  sleep 1
done
grep -E 'P28RENAME|P28MOVED' "$OUT/guest.log"

# --- the harvest: checkpoint the final upper, assert the CAS rename --------
log "harvesting the paused upper (checkpoint verb)"
rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "checkpoint verb failed: $rep" >&2; exit 1; }
R1=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
[ -n "$R1" ] || { echo "no root in checkpoint response: $rep" >&2; exit 1; }
echo "$rep" | python3 -c "
import json, sys
h = json.load(sys.stdin).get('harvest') or {}
print(f\"harvest: dirs={h.get('dirs')} files={h.get('files')} whiteouts={h.get('whiteouts')}\")"
hits=$(grep -c 'trusted.overlay.redirect' "$OUT/nydusd.log" 2>/dev/null || true)
echo "daemon redirect-error lines: $hits"

# Oracle A (the cheap-rename proof): committed CAS trees are DELTA-only (the
# pack overlays at serve/build time — root0's tree is entries=0), so the
# rename must land as the anchor + the new file ONLY: no content re-ingest
# of the 26 moved entries into CAS.
"$STORE_DUMP" "$OUT/store" --list > "$OUT/r1-tree.txt"
python3 - "$OUT/r1-tree.txt" <<'PYEOF'
import sys
moved_children = 0
tombstones = 0
anchor = newfile = origin_gone = False
for line in open(sys.argv[1]):
    if line.startswith(("branch=", "entries=")):
        continue
    f = dict(kv.split("=", 1) for kv in line.split(" ") if "=" in kv)
    p = f["path"]
    if p == "/etc/alternatives" and f["kind"] == "deleted":
        origin_gone = True  # the kernel's origin whiteout, harvested
    elif p == "/etc/alternatives.moved":
        anchor = f["kind"] == "tree"
    elif p == "/etc/alternatives.moved/p28-newfile":
        newfile = f["kind"] == "blob"
    elif p.startswith("/etc/alternatives.moved/"):
        if f["kind"] == "deleted":
            tombstones += 1  # the post-rename delete marker (not content)
        else:
            moved_children += 1
    assert not p.startswith("/etc/alternatives/"), f"origin child committed: {p}"
assert origin_gone, "the origin tombstone is missing"
assert anchor, "the /etc/alternatives.moved anchor tree is missing"
assert newfile, "the post-rename write is missing"
assert tombstones == 1, f"want exactly the README tombstone, got {tombstones}"
print(f"P28_ORACLE_A_OK: anchor + newfile + 1 tombstone in the delta; {moved_children} moved children re-ingested")
assert moved_children == 0, f"{moved_children} moved children re-ingested into CAS — the rename was not cheap"
PYEOF

# Oracle B (full fidelity): image@R1 materializes the reconstructed tree;
# host-side extract both images' /etc and compare the moved tree against the
# origin — same paths/modes/owners/content, minus the delete, plus the
# write; the origin name gone from R1.
rep=$(api POST /api/v2/agentvfs/block/ensure_image "{\"root\": \"$R1\", \"fresh_upper\": false}")
IMG1=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin)['image'])")
[ -f "$IMG1" ] || { echo "ensure_image(R1) failed: $rep" >&2; exit 1; }
rm -rf "$OUT/x0" "$OUT/x1"; mkdir -p "$OUT/x0" "$OUT/x1"
debugfs -R "rdump /etc $OUT/x0" "$IMG"  > /dev/null 2>&1
debugfs -R "rdump /etc $OUT/x1" "$IMG1" > /dev/null 2>&1
[ -d "$OUT/x0/etc/alternatives" ] || { echo "origin missing in image@root0" >&2; exit 1; }
[ ! -e "$OUT/x1/etc/alternatives" ] || { echo "origin still live in image@R1" >&2; exit 1; }
[ -d "$OUT/x1/etc/alternatives.moved" ] || { echo "moved dir missing in image@R1" >&2; exit 1; }
python3 - "$OUT" <<'PYEOF'
import os, sys, stat as ST, hashlib
out = sys.argv[1]
def walk(root):
    m = {}
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames.sort()
        for n in sorted(dirnames + filenames):
            p = os.path.join(dirpath, n)
            rel = os.path.relpath(p, root)
            st = os.lstat(p)
            kind = "dir" if ST.S_ISDIR(st.st_mode) else "link" if ST.S_ISLNK(st.st_mode) else "file"
            if kind == "file":
                h = hashlib.sha256(open(p, "rb").read()).hexdigest()[:16]
            elif kind == "link":
                h = os.readlink(p)
            else:
                h = "-"
            m[rel] = (kind, ST.S_IMODE(st.st_mode), st.st_uid, st.st_gid, h)
    return m
a = walk(out + "/x0/etc/alternatives")
b = walk(out + "/x1/etc/alternatives.moved")
# the post-rename delete: README gone on the moved side
assert "README" in a, "fixture /etc/alternatives/README assumption broken"
a.pop("README")
# the post-rename write: only on the moved side
assert b.pop("p28-newfile", None) is not None, "p28-newfile missing from image@R1"
assert a == b, f"moved tree diverges:\nonly-origin {sorted(set(a)-set(b))[:5]}\nonly-moved {sorted(set(b)-set(a))[:5]}\nchanged {[p for p in set(a)&set(b) if a[p]!=b[p]][:5]}"
print(f"P28_ORACLE_B_OK: {len(a)} moved entries identical (path/mode/owner/content) in image@R1; delete + write merged; origin gone")
PYEOF

echo
echo "P28_VERDICT: PASS (kernel-produced redirect reconstructed as a CAS rename: cheap in CAS, exact in the image)"
