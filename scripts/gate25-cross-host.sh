#!/usr/bin/env bash
# gate25: cross-host child-image gate (Phase 27; spec:
# docs/superpowers/specs/2026-08-17-agentvfs-phase27-redirect-and-crosshost.md §3).
#
# The fabric story's unexercised half, single-host proxy: a child holding
# only (a) a byte copy of the parent's CAS store and (b) the shared RAFS
# pack mints image@R for the parent's last checkpoint root R and boots a
# guest whose filesystem must BE R.
#
#   cell 1 (parent/donor): one block-arm fsdig8 linear harness run
#     (KEEP=1). R = main head at run end (the fabric fork point).
#   cell 2 (child): fetch = cp of the store (timed, du'd); fresh daemon on
#     the copy; ensure_image(R, fresh_upper) (timed — the cold mint price);
#     checkpoint verb must return R byte-exact (store-reconstruction
#     oracle); boot on image@R + the child-probe initrd emitting TWO
#     guest-side /testbed manifests — overlay-served (the image) vs
#     control-plane-served (the CAS store at R). PASS bar: identical.
#
# Usage: OUT=<dir> bash scripts/gate25-cross-host.sh
# Host must be otherwise idle; no leftover firecracker/nydusd/memsnap.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
FIX=/mnt/disk/agentstate/fc-fixture
IID=fsdig8__pytest-5631
OUT="${OUT:-/mnt/disk/agentstate/gate25-crosshost}"
rm -rf "$OUT"; mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
SUM="$OUT/summary.txt"
: > "$SUM"

NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
STORE_DUMP=$ROOT/target/release/store_dump
for b in "$NYDUSD" "$FC" "$STORE_DUMP"; do
  [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }
done
# 2026-08-30 (p80): the resident AgentENV server's warm FC pool/sandboxes
# (…/aenv/…) are not ours — only agentstate-cell daemons block.
if pgrep -af 'firecracker|nydusd|memsnap' | grep -v '/aenv/' | grep -q .; then
  echo "leftover agentstate firecracker/nydusd/memsnap processes — kill them first" >&2
  exit 1
fi
log() { echo "[$(date +%H:%M:%S)] $*" | tee -a "$SUM"; }

# the child-probe initrd derives from the production block-overlay tree —
# rebuild it so the pair can never drift (cheap, idempotent).
bash "$ROOT/benchmarks/agent-state/block-overlay-initrd.sh" > "$OUT/initrd.log" 2>&1

# ===========================================================================
log "== cell 1: parent donor run (block arm, fsdig8 linear)"
( cd "$ROOT/benchmarks/agent-state" && \
  env AGENTVFS_FC_KEEP=1 AGENTVFS_FC_BLOCK=1 AGENTVFS_FC_CENSUS=1 \
      python3 harness.py --adapter agentvfs-fc --instance "$IID" --shape linear \
      --out-dir "$OUT/c1-parent" > "$OUT/c1-parent.log" 2>&1 ) \
  || { echo "parent run failed — see $OUT/c1-parent.log" | tee -a "$SUM"; exit 1; }
PRUN="$OUT/c1-parent/$IID.agentvfs-fc.linear"
python3 - "$PRUN" <<'PYEOF' | tee -a "$SUM"
import json, sys
s = json.load(open(sys.argv[1] + "/summary.json"))
assert s.get("rc_validation", {}).get("unexpected", 1) == 0, "parent rc_validation"
assert s.get("completeness", {}).get("ok"), "parent completeness"
print(f"cell1 parent: probes ok, wall {s['wall_s']}s")
PYEOF
PSTORE=$(python3 -c "import json; print(json.load(open('$PRUN/run/cfg.json'))['agentvfs']['store'])")
[ -d "$PSTORE" ] || { echo "parent store $PSTORE missing" >&2; exit 1; }
R=$("$STORE_DUMP" "$PSTORE" --list | sed -n '1s/^branch=main root=//p')
[ -n "$R" ] || { echo "no main root in parent store" >&2; exit 1; }
log "cell1 parent: store=$PSTORE R=$R"

# ===========================================================================
log "== cell 2: the child — fetched store, cold mint, boot-oracle"
CH="$OUT/c2-child"
mkdir -p "$CH/images/uppers"

# --- 1. the fabric fetch (byte copy; transport not under test) ------------
t0=$(date +%s%N)
mkdir -p "$CH/store"
cp -a --reflink=auto "$PSTORE/." "$CH/store/"
t1=$(date +%s%N)
{
  echo "child fetch wall_ms=$(( (t1 - t0) / 1000000 ))"
  echo "child fetch bytes=$(du -sb "$CH/store" | cut -f1)"
  du -sb "$CH/store"/* 2>/dev/null | sed 's/^/child fetch   /'
} | tee -a "$SUM"

# --- 2. the child daemon on the copied store ------------------------------
python3 - "$CH" "$FIX/$IID" <<'PYEOF'
import json, sys
ch, fix = sys.argv[1], sys.argv[2]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/blobs"}},
    "cache": {"type": "blobcache", "compressed": False, "validate": False,
              "filecache": {"work_dir": ch + "/cache"}},
    "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
    "agentvfs": {"store": ch + "/store", "branch": "main", "dax": False,
                 "dax_prefixes": ["/opt/miniconda3", "/usr"],
                 "dax_exclude_prefixes": ["/opt/miniconda3/conda-meta"],
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0,
                 "block": {"images_dir": ch + "/images", "upper_mb": 512}},
}
open(ch + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF
"$NYDUSD" virtiofs --sock "$CH/vhost.sock" --rlimit-nofile 0 \
  --apisock "$CH/api.sock" --log-file "$CH/nydusd.log" \
  --config "$CH/cfg.json" --bootstrap "$FIX/$IID/boot.rafs" &
NPID=$!
for _ in $(seq 150); do [ -S "$CH/api.sock" ] && break; sleep 0.2; done
[ -S "$CH/api.sock" ] || { tail -n 30 "$CH/nydusd.log" >&2; echo "child nydusd never came up" >&2; exit 1; }
api() { # <method> <path> [json]
  curl -sS --unix-socket "$CH/api.sock" -X "$1" \
    ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"
}

# --- 3. cold mint of image@R + the store-reconstruction oracle ------------
t0=$(date +%s%N)
rep=$(api POST /api/v2/agentvfs/block/ensure_image "{\"root\": \"$R\", \"fresh_upper\": true}")
t1=$(date +%s%N)
echo "$rep" | python3 -c "
import json, sys
r = json.load(sys.stdin)
assert r.get('built') is True, f'expected a fresh build: {r}'
assert r.get('image') and r.get('upper'), f'missing artifacts: {r}'
print(f\"child mint: built={r['built']} files={r['files']} bytes={r['bytes']} sif={r['sif_cmds']}\")
" | tee -a "$SUM"
IMG=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin)['image'])")
UP=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin)['upper'])")
[ -f "$IMG" ] && [ -f "$UP" ] || { echo "mint artifacts missing: $rep" >&2; exit 1; }
echo "child mint wall_ms=$(( (t1 - t0) / 1000000 )) (verb-reported: $(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin)['wall_ms'])"))" | tee -a "$SUM"
ln -sfn "$IMG" "$CH/images/base.ext4"
ln -sfn "$UP" "$CH/images/upper.img"
root0=$(api POST /api/v2/agentvfs/checkpoint | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
if [ "$root0" = "$R" ]; then
  echo "child reconstruction oracle: checkpoint root == R ($R) — OK" | tee -a "$SUM"
else
  echo "child reconstruction oracle: root $root0 != R $R" | tee -a "$SUM"
  kill "$NPID" 2>/dev/null || true
  exit 1
fi

# --- 4. the child-probe initrd: dual /testbed manifests -------------------
PROBE=$OUT/irfs-child-probe
rm -rf "$PROBE"; cp -a "$FIX/irfs-block-overlay" "$PROBE"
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
mkdir -p /newroot/mnt/agentvfs
mount -t virtiofs -o ro agentvfs /newroot/mnt/agentvfs || echo "ASRUN_FATAL: side virtiofs mount failed"
# the dual manifest: overlay-served (the child-minted image) vs
# control-plane-served (the CAS store at R). Same busybox, same hash, same
# walk — no tool skew. mtimes excluded by design (mke2fs is sec-exact);
# DIRECTORY i_size excluded (layout artifact: ext4 allocation blocks vs CAS
# entry-bytes — the spec's post-run2 amendment); file/symlink sizes exact.
manifest() {
  ( cd "$1" && find testbed \( -type f -o -type l -o -type d \) 2>/dev/null | LC_ALL=C sort | while read -r p; do
      if [ -d "$p" ]; then
        st=$(stat -c '%F,%a,%u,%g' "$p" 2>/dev/null || echo STATFAIL)
        echo "$p|$st|-"
      elif [ -L "$p" ]; then
        st=$(stat -c '%F,%a,%u,%g,%s' "$p" 2>/dev/null || echo STATFAIL)
        h=$(readlink "$p" | sha256sum | cut -d' ' -f1)
        echo "$p|$st|$h"
      else
        st=$(stat -c '%F,%a,%u,%g,%s' "$p" 2>/dev/null || echo STATFAIL)
        h=$(sha256sum < "$p" | cut -d' ' -f1)
        echo "$p|$st|$h"
      fi
    done )
}
echo CHILDMANIFEST_OVERLAY_BEGIN
manifest /newroot
echo CHILDMANIFEST_OVERLAY_END
echo CHILDMANIFEST_CAS_BEGIN
manifest /newroot/mnt/agentvfs
echo CHILDMANIFEST_CAS_END
sync
echo GATE25_CHILD_DONE
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-child-probe.cpio.gz"

# --- 5. boot the child on image@R ------------------------------------------
log "cell 2: booting child on image@R"
: > "$CH/guest.log"
mkfifo "$CH/fifo"; exec {FCFD}<>"$CH/fifo"
( cd "$CH" && exec "$FC" --api-sock fc.sock --id "gate25-$$" ) <&"$FCFD" > "$CH/guest.log" 2> "$CH/fc.log" &
FPID=$!
for _ in $(seq 100); do [ -S "$CH/fc.sock" ] && break; sleep 0.1; done
[ -S "$CH/fc.sock" ] || { tail -n 20 "$CH/fc.log" >&2; echo "child FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$CH/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code" >&2; kill "$FPID" "$NPID" 2>/dev/null; exit 1; }
}
t0=$(date +%s%N)
fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz-dax\",
  \"initrd_path\": \"$OUT/irfs-child-probe.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"vhost.sock\", \"tag\": \"agentvfs\"}"
fcapi PUT /drives/vda "{\"drive_id\": \"vda\", \"path_on_host\": \"$CH/images/base.ext4\", \"is_root_device\": false, \"is_read_only\": true}"
fcapi PUT /drives/vdb "{\"drive_id\": \"vdb\", \"path_on_host\": \"$CH/images/upper.img\", \"is_root_device\": false, \"is_read_only\": false}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'
t1=$SECONDS
until grep -q GATE25_CHILD_DONE "$CH/guest.log" 2>/dev/null; do
  (( SECONDS - t1 > 600 )) && { tail -n 40 "$CH/guest.log" >&2; echo "child probe timeout" >&2; kill "$FPID" "$NPID" 2>/dev/null; exit 1; }
  grep -q 'ASRUN_FATAL' "$CH/guest.log" && { tail -n 40 "$CH/guest.log" >&2; echo "fatal in child guest" >&2; kill "$FPID" "$NPID" 2>/dev/null; exit 1; }
  sleep 2
done
t2=$(date +%s%N)
echo "child boot-to-manifest wall_s=$(( (t2 - t0) / 1000000000 ))" | tee -a "$SUM"
kill "$FPID" "$NPID" 2>/dev/null || true

# --- 6. the oracle: the two manifests must be identical --------------------
# (the ^testbed filter drops kernel-printk interleave from the serial stream)
sed -n '/CHILDMANIFEST_OVERLAY_BEGIN/,/CHILDMANIFEST_OVERLAY_END/p' "$CH/guest.log" | sed '1d;$d;s/\r$//' | grep '^testbed' > "$OUT/overlay.manifest"
sed -n '/CHILDMANIFEST_CAS_BEGIN/,/CHILDMANIFEST_CAS_END/p' "$CH/guest.log" | sed '1d;$d;s/\r$//' | grep '^testbed' > "$OUT/cas.manifest"
n_overlay=$(wc -l < "$OUT/overlay.manifest"); n_cas=$(wc -l < "$OUT/cas.manifest")
echo "manifest entries: overlay=$n_overlay cas=$n_cas" | tee -a "$SUM"
if [ "$n_overlay" -gt 100 ] && [ "$n_overlay" = "$n_cas" ] && cmp -s "$OUT/overlay.manifest" "$OUT/cas.manifest"; then
  echo "GATE25_VERDICT: PASS (image@R serves exactly the CAS tree at R; fetch/mint/boot priced above)" | tee -a "$SUM"
else
  echo "GATE25_VERDICT: FAIL (manifest diff — first lines below)" | tee -a "$SUM"
  diff "$OUT/overlay.manifest" "$OUT/cas.manifest" | head -30 | tee -a "$SUM"
  exit 1
fi

# the parent's KEEP sandbox served the fetch — clean it on PASS
case "$PSTORE" in
  /mnt/disk/asfc/*) rm -rf "$(dirname "$PSTORE")"; echo "parent sandbox cleaned" | tee -a "$SUM";;
esac
