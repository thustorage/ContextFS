#!/usr/bin/env bash
# p123 write-visibility repro — "pip install httpbin says rc=0, but the
# package is invisible". In a guest booted on the agentvfs virtio-fs root,
# the driver's staging step (offline pip install of pytest-httpbin + httpbin,
# 17 wheels) exits 0, yet seconds-to-minutes later `ls <site-packages>` shows
# no httpbin entries and `import httpbin` raises ModuleNotFoundError — while
# the COMMITTED CAS content is correct (proved host-side below: apisock
# checkpoint + store_dump over the checkpoint root print CAS_CONTENT proof
# lines). Correct CAS content + blind guest = a visibility bug, not data loss.
#
# Mechanism hypothesis (DISCRIMINATED, not assumed): the guest kernel's FUSE
# readdir cache serves a stale listing because the daemon never restamps the
# parent dir's mtime on child mutations — the readdir cache keys on mtime,
# and the daemon's 1.0 s entry/attr timeouts only gate metadata refresh, not
# a cache the kernel still believes is valid.
#
# One guest, three legs (busybox init, console fifo orchestration):
#   VIS   pre-probe -> the driver's exact pip staging flow -> probe ladder
#         post0 / post3 (+3 s) / post35 (+32 s) / post75 (+40 s), each a
#         fresh python process. A pure TTL effect would heal by post3 (the
#         timeouts are 1.0 s); still broken at post35 (~30x TTL) is the
#         bug's signature.
#   DROP  sync; echo 2 > /proc/sys/vm/drop_caches in the INIT namespace
#         (same mount ns as the served root, NOT chroot) -> postdrop probe.
#         Healing here implicates guest-side caches (readdir/page cache);
#         not healing points back at the daemon side.
#   OFF   poweroff.
#
# Verdict reading (parses guest.log):
#   one PROBE line per tag (tag, listing, direct_stat, import) in order
#   RED                                              -> import broken at
#                                                       post0 AND post35
#   HEALED_BY_DROPCACHES: yes|no                     -> postdrop probe
#   P123_WRITE_VISIBILITY: REPRODUCED                -> import broken at
#                                                       post0 AND post35
#                                                       (persists past any
#                                                       TTL)
#   P123_WRITE_VISIBILITY: NOT REPRODUCED (import ok at post0)
#   P123_WRITE_VISIBILITY: TRANSIENT ONLY (healed before post35)
#
# Usage: OUT=<dir> bash scripts/spike/p123-write-visibility.sh
#        Knob arms: EXTRA_NYDUSD_ENV="AGENTVFS_NOTIFY=0" bash scripts/spike/
#        p123-write-visibility.sh — EXTRA_NYDUSD_ENV is injected into the
#        nydusd launch env UNQUOTED (word-splitting intended: space-separated
#        K=V pairs, no spaces inside values; empty default -> plain `env`).
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p123-write-visibility}"
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
KERNEL="${KERNEL:-$FIX/vmlinuz-notify2probe}"
IID=psf__requests-1921
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
STORE_DUMP=$ROOT/target/release/store_dump
EXTRA_NYDUSD_ENV="${EXTRA_NYDUSD_ENV:-}"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC" "$STORE_DUMP"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/boot-dax.rafs" ] || { echo "fixture $IID missing" >&2; exit 1; }
[ -f "$KERNEL" ] || { echo "kernel $KERNEL missing" >&2; exit 1; }

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

# --- probe initrd ------------------------------------------------------------
PROBE=$OUT/irfs-visprobe
rm -rf "$PROBE"; cp -a "$FIX/irfs" "$PROBE"
mkdir -p "$PROBE/bin"
cat > "$PROBE/bin/visprobe.py" <<'PYEOF'
# One-shot visibility probe: every invocation is a fresh python process, so
# "import" tests the interpreter's real sys.path resolution against whatever
# the mount currently returns for the listing. Prints PROBE <json> to the
# console (guest.log).
import os, sys, json
SP = "/opt/miniconda3/envs/testbed/lib/python3.9/site-packages"
out = {"tag": sys.argv[1]}
try: out["sp_mtime_ns"] = os.stat(SP).st_mtime_ns
except Exception as e: out["sp_stat_err"] = repr(e)
try: out["listing"] = sorted(e for e in os.listdir(SP) if "httpbin" in e.lower())
except Exception as e: out["listdir_err"] = repr(e)
try:
    os.stat(os.path.join(SP, "httpbin", "__init__.py")); out["direct_stat"] = "OK"
except Exception as e: out["direct_stat"] = repr(e)
try:
    import httpbin; out["import"] = "OK:" + httpbin.__file__
except Exception as e: out["import"] = repr(e)
print("PROBE " + json.dumps(out, sort_keys=True), flush=True)
PYEOF
cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /dev 2>/dev/null; mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
mkdir -p /newroot
mount -t virtiofs -o dax=inode agentvfs /newroot || echo "ASRUN_FATAL: virtiofs mount failed"
mkdir -p /newroot/tmp/p123/ctl
mount -t tmpfs tmpfs /newroot/tmp/p123/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"
# procfs must exist INSIDE the chroot too (the served rootfs's /proc is an
# inert directory)
mount -t proc proc /newroot/proc 2>/dev/null || true
R=/newroot
PY=/opt/miniconda3/envs/testbed/bin/python
PIPFX="/opt/miniconda3/envs/testbed/bin/pip"
# visprobe.py lives on the ctl tmpfs so the chroot'd python sees the same
# file at /tmp/p123/ctl/visprobe.py regardless of fs rollbacks
cp /bin/visprobe.py $R/tmp/p123/ctl/visprobe.py
probe() { chroot $R env PATH=/opt/miniconda3/envs/testbed/bin:/usr/bin:/bin \
  $PY /tmp/p123/ctl/visprobe.py "$1"; }

echo "P123_VIS_BOOTED"
while :; do
  read l < /dev/console
  case "$l" in
    VIS)    # the driver's exact staging flow wrapped in a visibility ladder:
            # pre-install probe -> pip (both packages, the PIP_* env split) ->
            # probes at +0/+3/+35/+75 s. A pure 1.0 s entry/attr TTL effect
            # heals by post3; still broken at post35 = the bug's signature.
      probe pre
      chroot $R env PIP_NO_INDEX=1 PIP_FIND_LINKS="/mirror/wheels/py3 /mirror/wheels/py36" \
        $PIPFX install --no-cache-dir pytest-httpbin httpbin
      echo "pip rc=$?"
      sync   # drain pip's writes to the daemon so the host-side CAS proof can't
             # miss tail writeback (touches no guest cache the probes read)
      probe post0
      sleep 3
      probe post3
      sleep 32
      probe post35
      sleep 40
      probe post75
      echo "VIS_LADDER_DONE" ;;
    DROP)   # heal test: invalidate the guest kernel's caches (page cache,
            # dentries, the FUSE readdir cache hanging off the inode) in the
            # INIT namespace (same mount ns as the served root, NOT chroot),
            # then re-probe with a fresh python process.
      sync
      echo 2 > /proc/sys/vm/drop_caches 2>/dev/null || echo "drop_caches write FAILED"
      probe postdrop
      echo "DROP_DONE" ;;
    OFF)    break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs.cpio.gz"

# --- boot (one cell, single daemon) -------------------------------------------
A=$OUT/cell
mkdir -p "$A/census"
python3 - "$A" "$FIX/$IID" <<'PYEOF'
import json, sys
out, fix = sys.argv[1], sys.argv[2]
cfg = {
    "version": 2,
    "backend": {"type": "localfs", "localfs": {"dir": fix + "/blobs-dax"}},
    "cache": {"type": "blobcache", "compressed": False, "validate": False,
              "filecache": {"work_dir": out + "/cache"}},
    "rafs": {"mode": "direct", "validate": False, "enable_xattr": True},
    "agentvfs": {"store": out + "/store", "branch": "main", "dax": True,
                 "dax_prefixes": ["/opt/miniconda3", "/usr"],
                 "dax_exclude_prefixes": ["/opt/miniconda3/conda-meta"],
                 "entry_timeout_secs": 1.0, "attr_timeout_secs": 1.0},
}
open(out + "/cfg.json", "w").write(json.dumps(cfg))
PYEOF

# $EXTRA_NYDUSD_ENV is intentionally UNQUOTED: word-splitting turns
# "AGENTVFS_NOTIFY=0 FOO=1" into two env assignments (empty default -> none).
env $EXTRA_NYDUSD_ENV AGENTVFS_CENSUS_DIR="$A/census" \
  "$NYDUSD" virtiofs --sock "$A/vhost.sock" --rlimit-nofile 0 \
  --apisock "$A/api.sock" --log-file "$A/nydusd.log" --log-level debug \
  --config "$A/cfg.json" --bootstrap "$FIX/$IID/boot-dax.rafs" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$A/api.sock" ] && break; sleep 0.2; done
[ -S "$A/api.sock" ] || { tail -n 30 "$A/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }

api() { curl -sS --unix-socket "$A/api.sock" -X "$1" ${3:+-H 'Content-Type: application/json' -d "$3"} "http://localhost$2"; }

: > "$A/guest.log"
mkfifo "$A/fifo"; exec {FCFD}<>"$A/fifo"
( cd "$A" && exec "$FC" --api-sock fc.sock --id "p123-write-visibility-$$" ) <&"$FCFD" > "$A/guest.log" 2> "$A/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [ -S "$A/fc.sock" ] && break; sleep 0.1; done
[ -S "$A/fc.sock" ] || { tail -n 20 "$A/fc.log" >&2; echo "FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$A/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code"; exit 1; }
}
wait_guest() { # <marker> <timeout-s> [min-count]
  local t0=$SECONDS n=${3:-1}
  until [ "$(grep -c "$1" "$A/guest.log" 2>/dev/null || true)" -ge "$n" ]; do
    (( SECONDS - t0 > $2 )) && { tail -n 40 "$A/guest.log" >&2; echo "timeout waiting for $1 x$n" >&2; exit 1; }
    grep -q 'ASRUN_FATAL' "$A/guest.log" && { tail -n 40 "$A/guest.log" >&2; echo "fatal in guest" >&2; exit 1; }
    sleep 0.2
  done
}

fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 4096}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$KERNEL\",
  \"initrd_path\": \"$OUT/irfs.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$A/vhost.sock\", \"tag\": \"agentvfs\", \"dax_window_size_mib\": 512}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'

wait_guest P123_VIS_BOOTED 120

# --- leg 1: install + visibility ladder ---------------------------------------
log "VIS leg: pip install (17 wheels) + probe ladder (~75 s)"
echo "VIS" > "$A/fifo"
wait_guest VIS_LADDER_DONE 420   # pip install of 17 wheels + the 75 s ladder

# --- committed-content proof: checkpoint + store_dump -------------------------
log "checkpointing the store via the apisock"
api POST /api/v2/agentvfs/checkpoint > "$A/ckpt.json"
R=$(python3 -c "import json; print(json.load(open('$A/ckpt.json')).get('root',''))")
[ -n "$R" ] || { tail -n 5 "$A/ckpt.json" >&2; echo "checkpoint returned no root" >&2; exit 1; }
log "checkpoint root=$R"

# store_dump opens the store READ-ONLY (2026-08-08 fix; regression test
# src/agentvfs/tests/pack_store.rs::store_dump_leaves_live_store_bytes_untouched)
# so the live store — nydusd still owns it — is safe to dump directly.
# --root pins the exact tree the checkpoint named (not the moving branch head).
SP=/opt/miniconda3/envs/testbed/lib/python3.9/site-packages
"$STORE_DUMP" "$A/store" --root "$R" --list > "$A/tree.txt" 2> "$A/tree.err" || true
echo "CAS_CONTENT proof: checkpoint root=$R"
nhits=$(grep -cE "^path=$SP/(httpbin|pytest_httpbin)" "$A/tree.txt" || true)
if [ "$nhits" -gt 0 ]; then
  echo "CAS_CONTENT proof: committed tree holds $nhits httpbin/pytest_httpbin entries under site-packages:"
  # || true: head closing the pipe early SIGPIPEs grep -> 141 under pipefail
  grep -E "^path=$SP/(httpbin|pytest_httpbin)" "$A/tree.txt" | head -30 \
    | sed 's/^/CAS_CONTENT proof:   /' || true
else
  echo "CAS_CONTENT proof: --list yielded no httpbin paths (tree.err: $(head -c 160 "$A/tree.err" || true))"
  echo "CAS_CONTENT proof: raw-dump fallback (default branch view, grep httpbin):"
  "$STORE_DUMP" "$A/store" 2>/dev/null | grep -ai httpbin | head -20 \
    | sed 's/^/CAS_CONTENT proof: RAW /' || true
fi
initpy=$("$STORE_DUMP" "$A/store" --root "$R" --stat "$SP/httpbin/__init__.py" 2>/dev/null || true)
if [ -n "$initpy" ]; then
  echo "CAS_CONTENT proof: $SP/httpbin/__init__.py -> $initpy"
else
  echo "CAS_CONTENT proof: $SP/httpbin/__init__.py NOT in committed tree root=$R"
fi

# --- leg 2: drop-caches heal test, then off -----------------------------------
log "DROP leg: guest drop_caches + postdrop probe"
echo "DROP" > "$A/fifo"; wait_guest DROP_DONE 60

echo "OFF" > "$A/fifo"
sleep 2
pkill -f "p123-write-visibility-$$" 2>/dev/null || true
pkill -f "nydusd virtiofs --sock $A/vhost.sock" 2>/dev/null || true
sleep 2

# --- verdict ------------------------------------------------------------------
{ tr -d '\r' < "$A/guest.log" | grep -E "^PROBE |pip rc=" | sed 's/^/  /'; } || true
python3 - "$A/guest.log" <<'EOF'
import json, re, sys
log = open(sys.argv[1], errors="replace").read().replace("\r", "")
probes = []
for m in re.finditer(r"^PROBE (\{.*\})$", log, re.M):
    try:
        probes.append(json.loads(m.group(1)))
    except Exception:
        pass
by = {}
for p in probes:
    by[p.get("tag", "?")] = p
order = ["pre", "post0", "post3", "post35", "post75", "postdrop"]
tags = order + [t for t in by if t not in order]
for tag in tags:
    p = by.get(tag)
    if p is None:
        print(f"  PROBE {tag}: MISSING")
        continue
    listing = p["listing"] if "listing" in p else f"<listdir_err {p.get('listdir_err')}>"
    mt = p.get("sp_mtime_ns", f"<sp_stat_err {p.get('sp_stat_err')}>")
    print(f"  PROBE {tag}: listing={listing} direct_stat={p.get('direct_stat')} "
          f"import={p.get('import')} sp_mtime_ns={mt}")
def imported(tag):
    p = by.get(tag)
    return bool(p) and str(p.get("import", "")).startswith("OK:")
healed = "yes" if imported("postdrop") else "no"
if "post0" not in by or "post35" not in by:
    red = False
    final = "INCOMPLETE (missing post0/post35 probe — see guest.log)"
elif imported("post0"):
    red = False
    final = "NOT REPRODUCED (import ok at post0)"
elif imported("post35"):
    red = False
    final = "TRANSIENT ONLY (healed before post35)"
else:
    red = True
    final = "REPRODUCED"
if red:
    print("RED: import broken at post0 AND post35 — stale listing persists past any TTL")
print(f"HEALED_BY_DROPCACHES: {healed}")
print("P123_WRITE_VISIBILITY: " + final)
sys.exit(0)
EOF
