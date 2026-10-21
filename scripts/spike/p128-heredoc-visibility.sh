#!/usr/bin/env bash
# p128 heredoc-visibility repro — "a heredoc-created file in /tmp is
# invisible to the next command in the same shell". Crime scene: the
# tb-bun-sourcemap-leak trajectory (v2), step orig=32468:
#   cd /tmp && cat > apitest.ts <<'EOF' ... EOF
#   rm -rf /tmp/apitest-out && bun apitest.ts
#     -> bun: "Module not found '/tmp/apitest.ts'" (rc=1; null arm rc=0).
# The fs arm serves /tmp from the agentvfs virtio-fs root; the null arm
# (docker, local ext4) never diverges here.
#
# One guest, four legs (busybox initramfs, console-fifo orchestration, the
# p123 spike's scaffold):
#   HD    the exact failing shape, once with /bin/bash (the heredoc
#         temp-file implementation) and once with busybox sh (pipes).
#         Read-back via a fresh process: stat + sha256sum of the payload.
#   LOOP  the bash shape 50x with unique names — the flake-rate question.
#   NEG   negative-dentry prime: stat a name (ENOENT) BEFORE the heredoc
#         creates it, then read back — the neg-entry-cache class.
#   DROP  drop_caches heal test (guest-side caches vs daemon-side state).
#
# Verdict reading (parses guest.log):
#   HD_READBACK ok=<sha match> or FAIL=... per shell leg;
#   LOOP result fails=N/50; NEG result; DROP heals? —
#   P128_HEREDOC: REPRODUCED  -> any bash-leg readback failure
#   P128_HEREDOC: CLEAN       -> everything matches
#
# Usage: OUT=<dir> bash scripts/spike/p128-heredoc-visibility.sh
#   Arms: KERNEL=<vmlinuz variant> (default vmlinuz-notify2lazyprobe, the
#   posture the bug was seen on) and EXTRA_NYDUSD_ENV="AGENTVFS_NOTIFY=0 ..."
#   (unquoted word-splitting, same contract as p123).
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p128-heredoc-visibility}"
FIX=${FIX:-/mnt/disk/agentstate/fc-fixture}
KERNEL="${KERNEL:-$FIX/vmlinuz-notify2lazyprobe}"
IID=tb-bun-sourcemap-leak
NYDUSD=$ROOT/target/release/nydusd
FC=$ROOT/thirdparty/firecracker/build/cargo_target/debug/firecracker
EXTRA_NYDUSD_ENV="${EXTRA_NYDUSD_ENV:-}"

if pgrep -x firecracker >/dev/null || pgrep -x nydusd >/dev/null; then
  echo "leftover firecracker/nydusd processes — kill them first" >&2; exit 1
fi
for b in "$NYDUSD" "$FC"; do [ -x "$b" ] || { echo "missing $b" >&2; exit 1; }; done
[ -f "$FIX/$IID/boot-dax.rafs" ] || { echo "fixture $IID missing" >&2; exit 1; }
[ -f "$KERNEL" ] || { echo "kernel $KERNEL missing" >&2; exit 1; }

rm -rf "$OUT"; mkdir -p "$OUT"
PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n $p ]] && kill "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
log() { echo "[$(date +%H:%M:%S)] $*"; }

# --- probe initrd -------------------------------------------------------------
PROBE=$OUT/irfs-hdprobe
rm -rf "$PROBE"; cp -a "$FIX/irfs" "$PROBE"
mkdir -p "$PROBE/bin"
cat > "$PROBE/bin/hdprobe.sh" <<'PROBEOF'
#!/bin/bash
# Runs INSIDE the chroot on the served root. $1 = leg.
set -u
cd /tmp || exit 1
case "$1" in
  hd)
    # the exact failing shape: heredoc-create, rm -rf of a sibling, read back
    cat > hd-bash.ts <<'PAYLOAD'
const b = 1;
console.log('hello from the heredoc probe');
PAYLOAD
    rm -rf /tmp/hd-sibling && mkdir -p /tmp/hd-sibling
    if [ -f /tmp/hd-bash.ts ]; then
      echo "HD_READBACK name=hd-bash.ts out=$(wc -c < /tmp/hd-bash.ts)"
    else
      echo "HD_READBACK name=hd-bash.ts out=MISSING"
    fi
    ;;
  env)
    # the failing command under the replay driver's EXACT envelope
    # (bash -c, stdin=DEVNULL, stdout=PIPE, stderr=STDOUT, start_new_session,
    # cwd=/app), with a forensics ladder appended on failure.
    /usr/bin/python3 - <<'PYEOF'
import subprocess, os, select, time
cmd = ("cd /tmp && cat > apitest.ts <<'EOF'\n"
       "const b = await Bun.build({\n  entrypoints: [\"/app/src/client-entry.ts\"]\n});\n"
       "EOF\n"
       "rm -rf /tmp/apitest-out && bun apitest.ts\n"
       "echo \"ENV_BUN_RC=$?\"\n"
       "echo \"ENV_FOLLOW stat: $(stat -c %s /tmp/apitest.ts 2>&1)\"\n"
       "echo \"ENV_FOLLOW ls: $(ls /tmp/apitest.ts 2>&1)\"\n"
       "sleep 1\n"
       "echo \"ENV_FOLLOW stat+1s: $(stat -c %s /tmp/apitest.ts 2>&1)\"\n")
p = subprocess.Popen(["bash", "-c", cmd], cwd="/app",
                     stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                     stderr=subprocess.STDOUT, start_new_session=True)
out = bytearray()
fd = p.stdout.fileno()
deadline = time.monotonic() + 60
while True:
    r, _, _ = select.select([fd], [], [], 0.2)
    if r:
        c = os.read(fd, 65536)
        if c:
            out += c
    if p.poll() is not None:
        break
    if time.monotonic() > deadline:
        p.kill(); break
drain_end = time.monotonic() + 0.5
while time.monotonic() < drain_end:
    r, _, _ = select.select([fd], [], [], 0.05)
    if not r:
        continue
    c = os.read(fd, 65536)
    if not c:
        break
    out += c
print("ENV_RESULT rc=", p.wait())
print(out.decode("utf-8", "replace"))
PYEOF
    ;;
  loop)
    # the exact failing shape: heredoc-create, rm -rf of a sibling, read back
    cat > hd-bash.ts <<'PAYLOAD'
const b = 1;
console.log('hello from the heredoc probe');
PAYLOAD
    rm -rf /tmp/hd-sibling && mkdir -p /tmp/hd-sibling
    if [ -f /tmp/hd-bash.ts ]; then
      echo "HD_READBACK name=hd-bash.ts out=$(wc -c < /tmp/hd-bash.ts)"
    else
      echo "HD_READBACK name=hd-bash.ts out=MISSING"
    fi
    ;;
  loop)
    fails=0
    for i in $(seq 50); do
      cat > "loop-$i.ts" <<PAYLOAD
iteration $i
PAYLOAD
      [ -s "/tmp/loop-$i.ts" ] || fails=$((fails+1))
      rm -f "/tmp/loop-$i.ts"
    done
    echo "LOOP_RESULT fails=$fails/50"
    ;;
  neg)
    stat /tmp/neg-prime.ts 2>/dev/null || echo "prime: ENOENT as expected"
    cat > neg-prime.ts <<'PAYLOAD'
now it exists
PAYLOAD
    if [ -s /tmp/neg-prime.ts ]; then echo "NEG_RESULT visible"; else echo "NEG_RESULT MISSING"; fi
    ;;
  ls)
    # THE minimal repro: the consumer that reads the parent's LISTING after
    # a local create. Cache the listing, heredoc-create, re-list at once.
    # With the armed p120 suppression the guest's readdir cache never sees
    # the new entry until TTL expiry; unarmed, the local create bumps the
    # dir's iversion and the re-list re-reads.
    ls /tmp >/dev/null
    cat > /tmp/listprobe.ts <<'PAYLOAD'
created after the listing was cached
PAYLOAD
    hits0=$(ls /tmp | grep -c "^listprobe.ts$")
    sleep 0.2; hits1=$(ls /tmp | grep -c "^listprobe.ts$")
    sleep 2;  hits2=$(ls /tmp | grep -c "^listprobe.ts$")
    echo "LS_RESULT hits_now=$hits0 hits_+0.2s=$hits1 hits_+2s=$hits2"
    ;;
  storm)
    # ANOTHER file in /tmp (the harness ticker pattern — a steady stream of
    # parent-dir ATTR_UPDATE pushes), while the failing shape loops.
    ( while :; do echo tick >> /tmp/ticker.log; done ) &
    stormpid=$!
    fails=0
    for i in $(seq 30); do
      rm -f /tmp/storm-$i.ts
      cat > /tmp/storm-$i.ts <<PAYLOAD
storm iteration $i
PAYLOAD
      # consume in a SEPARATE process right away (the cat/bun split)
      if ! bash -c "test -s /tmp/storm-$i.ts"; then fails=$((fails+1)); fi
    done
    echo "STORM_RESULT fails=$fails/30"
    kill $stormpid 2>/dev/null
    ;;
  drop)
    # called after the init namespace dropped caches
    if [ -f /tmp/hd-bash.ts ]; then
      echo "HD_READBACK name=hd-postdrop out=$(wc -c < /tmp/hd-bash.ts)"
    else
      echo "HD_READBACK name=hd-postdrop out=MISSING"
    fi
    ;;
esac
PROBEOF
chmod +x "$PROBE/bin/hdprobe.sh"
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
mount -t proc proc /newroot/proc 2>/dev/null || true
R=/newroot
# the served rootfs's /dev is inert; the driver-envelope leg needs /dev/null
mount -t devtmpfs devtmpfs $R/dev 2>/dev/null || true
# the probe script rides a ctl tmpfs (same shape as p123) so the chroot'd
# bash sees it at /tmp/p128/ctl/hdprobe.sh regardless of served-fs state
mkdir -p $R/tmp/p128/ctl
mount -t tmpfs tmpfs $R/tmp/p128/ctl || echo "ASRUN_FATAL: ctl tmpfs failed"
cp /bin/hdprobe.sh $R/tmp/p128/ctl/hdprobe.sh
chmod +x $R/tmp/p128/ctl/hdprobe.sh
probe() { chroot $R env PATH=/usr/local/bin:/usr/bin:/bin /bin/bash /tmp/p128/ctl/hdprobe.sh "$1"; }

echo "P128_BOOTED"
while :; do
  read l < /dev/console
  case "$l" in
    HD)
      probe hd
      # busybox-sh contrast leg, same call shape, directly on the mount
      ( cd $R/tmp && cat > hd-sh.ts <<'PAYLOAD'
hello from busybox sh
PAYLOAD
        rm -rf $R/tmp/hd-sibling2 && mkdir -p $R/tmp/hd-sibling2
        if [ -f $R/tmp/hd-sh.ts ]; then wc -c < $R/tmp/hd-sh.ts; else echo MISSING; fi
      ) | awk '{print "HD_READBACK name=hd-sh.ts out=" $0}'
      echo "HD_DONE" ;;
    ENV)  probe env;  echo "ENV_DONE" ;;
    LOOP) probe loop; echo "LOOP_DONE" ;;
    NEG)  probe neg;  echo "NEG_DONE" ;;
    STORM) probe storm; echo "STORM_DONE" ;;
    LS)   probe ls;   echo "LS_DONE" ;;
    DROP)
      sync
      echo 2 > /proc/sys/vm/drop_caches 2>/dev/null || echo "drop_caches write FAILED"
      probe drop
      echo "DROP_DONE" ;;
    OFF)  break ;;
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

env $EXTRA_NYDUSD_ENV AGENTVFS_CENSUS_DIR="$A/census" \
  "$NYDUSD" virtiofs --sock "$A/vhost.sock" --rlimit-nofile 0 \
  --apisock "$A/api.sock" --log-file "$A/nydusd.log" --log-level debug \
  --config "$A/cfg.json" --bootstrap "$FIX/$IID/boot-dax.rafs" &
PIDS+=($!)
for _ in $(seq 150); do [ -S "$A/api.sock" ] && break; sleep 0.2; done
[ -S "$A/api.sock" ] || { tail -n 30 "$A/nydusd.log" >&2; echo "nydusd never came up" >&2; exit 1; }

: > "$A/guest.log"
mkfifo "$A/fifo"; exec {FCFD}<>"$A/fifo"
( cd "$A" && exec "$FC" --api-sock fc.sock --id "p128-heredoc-visibility-$$" ) <&"$FCFD" > "$A/guest.log" 2> "$A/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [ -S "$A/fc.sock" ] && break; sleep 0.1; done
[ -S "$A/fc.sock" ] || { tail -n 20 "$A/fc.log" >&2; echo "FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$A/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code"; exit 1; }
}
wait_guest() { # <marker> <timeout-s>
  local t0=$SECONDS
  until grep -q "$1" "$A/guest.log" 2>/dev/null; do
    (( SECONDS - t0 > $2 )) && { tail -n 40 "$A/guest.log" >&2; echo "timeout waiting for $1" >&2; exit 1; }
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

wait_guest P128_BOOTED 120

log "HD leg: the failing shape under bash and busybox sh"
echo "HD" > "$A/fifo"; wait_guest HD_DONE 120
log "ENV leg: the exact failing command under the driver's Popen envelope"
echo "ENV" > "$A/fifo"; wait_guest ENV_DONE 120
log "LOOP leg: 50 iterations of the bash shape"
echo "LOOP" > "$A/fifo"; wait_guest LOOP_DONE 180
log "NEG leg: negative-dentry prime then create"
echo "NEG" > "$A/fifo"; wait_guest NEG_DONE 60
log "LS leg: cache /tmp listing, heredoc-create, re-list immediately"
echo "LS" > "$A/fifo"; wait_guest LS_DONE 60
log "STORM leg: ticker writes in /tmp + the failing shape in a loop"
echo "STORM" > "$A/fifo"; wait_guest STORM_DONE 120
log "DROP leg: drop_caches then re-probe"
echo "DROP" > "$A/fifo"; wait_guest DROP_DONE 60
echo "OFF" > "$A/fifo" || true
sleep 1

# --- verdict ------------------------------------------------------------------
grep -E "HD_READBACK|LOOP_RESULT|NEG_RESULT|ENV_RESULT|ENV_FOLLOW|LS_RESULT|Module not found" "$A/guest.log" || true
if grep -q "ENV_FOLLOW stat: " "$A/guest.log" && ! grep -q "HD_READBACK name=hd-bash.ts" "$A/guest.log"; then
  echo "P128_HEREDOC: ERROR (the bash leg produced no readback line — probe broken, not clean)"
elif ! grep -q "HD_READBACK name=hd-bash.ts" "$A/guest.log"; then
  echo "P128_HEREDOC: ERROR (the bash leg produced no readback line — probe broken, not clean)"
elif grep -qE "HD_READBACK.*MISSING|HD_READBACK.*out=0$|LOOP_RESULT fails=[1-9]|NEG_RESULT MISSING|ENV_FOLLOW stat: stat.*cannot|Module not found|STORM_RESULT fails=[1-9]|LS_RESULT hits_now=0" "$A/guest.log"; then
  echo "P128_HEREDOC: REPRODUCED"
else
  echo "P128_HEREDOC: CLEAN"
fi
