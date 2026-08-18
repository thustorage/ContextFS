#!/usr/bin/env bash
# p31 — IN-PLACE LIVE ROLLBACK on the block arm (Gate-5-style; the §5
# ledger's deficit 1): rollback WITHOUT the VM restore envelope (no kill,
# no respawn, no snapshot/load). The daemon's CAS rollback moves the branch
# head and the control plane's served tree; the GUEST replays the
# tree_delta op list through its own overlay mount (cp -a / rm / ln -s —
# every write kernel-coherent, zero host-side ext4 surgery under a live
# guest, zero journal hazards). Sized by the delta, not by the image.
#
# Flow (all standalone, no harness): mini block-prepare (daemon + root0 +
# ensure_image) → ONE interactive boot on a probe-initrd driver → gen A
# (edit /etc/motd, new /p31-a1, new /p31-d1/f1, symlink /p31-l1, rm the
# base /hello.txt) → checkpoint R1 → gen B (motd v2, rm a1, f1 v2, rm l1,
# new a2, recreate hello.txt hijacked) → checkpoint R2 → THE ROLLBACK:
# tree_delta(R2->R1) + rollback verb (control plane now serves R1) + the
# op manifest down the serial fifo → guest apply → guest oracle (touched
# paths + file/symlink count parity with the control plane) → checkpoint
# R3 → HOST oracle: tree_delta(R1,R3) AND tree_delta(R3,R1) both empty
# (R3 presents exactly R1's effective tree). The rollback wall is timed
# against the recorded restore envelope (gate24 c46: ~271 ms block arm).
#
# Usage: OUT=<dir> bash scripts/spike/p31-inplace-rollback.sh
# Host must be otherwise idle; no leftover firecracker/nydusd.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
OUT="${OUT:-/mnt/disk/agentstate/p31-inplace-rollback}"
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
now_ns() { date +%s%N; }

# --- the sxattr helper (busybox has no setfattr; the apply's lossless
# xattr sync — set the given set, remove user.* leftovers — and the
# battery's xattr writes both ride it) -------------------------------------
cat > "$OUT/sxattr.c" <<'EOF'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/xattr.h>
static int hv(int c){if(c>='0'&&c<='9')return c-'0';if(c>='a'&&c<='f')return c-'a'+10;if(c>='A'&&c<='F')return c-'A'+10;return -1;}
static int unhex(const char*s,unsigned char*o,size_t cap){size_t n=strlen(s);if(n%2||n/2>cap)return -1;
 for(size_t i=0;i<n/2;i++){int h=hv(s[2*i]),l=hv(s[2*i+1]);if(h<0||l<0)return -1;o[i]=(h<<4)|l;}return (int)(n/2);}
static void tohex(const unsigned char*v,size_t n,char*o){const char*d="0123456789abcdef";
 for(size_t i=0;i<n;i++){o[2*i]=d[v[i]>>4];o[2*i+1]=d[v[i]&15];}o[2*n]=0;}
struct pair{char name[256];char hex[131072];};
static int paircmp(const void*a,const void*b){return strcmp(((const struct pair*)a)->name,((const struct pair*)b)->name);}
int main(int argc,char**argv){
 if(argc==5&&!strcmp(argv[1],"set")){
  unsigned char buf[65536];int n=unhex(argv[4],buf,sizeof buf);
  if(n<0){fprintf(stderr,"sxattr: bad hex value\n");return 64;}
  if(lsetxattr(argv[2],argv[3],buf,n,0)){perror("lsetxattr");return 1;}
  return 0;}
 if(argc==3&&!strcmp(argv[1],"list")){
  static char names[65536];ssize_t nn=llistxattr(argv[2],names,sizeof names);
  if(nn<0){perror("llistxattr");return 1;}
  static struct pair ps[256];int np=0;
  for(ssize_t i=0;i<nn&&np<256;){const char*nm=names+i;size_t l=strlen(nm);
   static unsigned char val[65536];ssize_t vn=lgetxattr(argv[2],nm,val,sizeof val);
   if(vn<0){perror("lgetxattr");return 1;}
   snprintf(ps[np].name,sizeof ps[np].name,"%s",nm);
   if(vn>(ssize_t)(sizeof ps[np].hex)/2){fprintf(stderr,"sxattr: value too big\n");return 65;}
   tohex(val,vn,ps[np].hex);np++;i+=l+1;}
  qsort(ps,np,sizeof ps[0],paircmp);
  for(int i=0;i<np;i++)printf("%s=%s\n",ps[i].name,ps[i].hex);
  return 0;}
 if(argc>=3&&!strcmp(argv[1],"sync")){
  static char names[65536];ssize_t nn=llistxattr(argv[2],names,sizeof names);
  if(nn<0){perror("llistxattr");return 1;}
  for(ssize_t i=0;i<nn;){const char*nm=names+i;size_t l=strlen(nm);i+=l+1;
   if(strncmp(nm,"user.",5))continue;                 /* only the user.* namespace is synced */
   int keep=0;
   for(int a=3;a<argc;a++)if(!strncmp(argv[a],nm,strlen(nm))&&argv[a][strlen(nm)]=='='){keep=1;break;}
   if(!keep&&lremovexattr(argv[2],nm)){perror("lremovexattr");return 1;}}
  for(int a=3;a<argc;a++){char*eq=strchr(argv[a],'=');
   if(!eq){fprintf(stderr,"sxattr: bad pair %s\n",argv[a]);return 64;}
   *eq=0;unsigned char buf[65536];int n=unhex(eq+1,buf,sizeof buf);
   if(n<0){fprintf(stderr,"sxattr: bad hex value\n");return 64;}
   if(lsetxattr(argv[2],argv[a],buf,n,0)){perror("lsetxattr");return 1;}}
  return 0;}
 fprintf(stderr,"usage: sxattr set <path> <name> <hex> | sxattr sync <path> [name=hex ...] | sxattr list <path>\n");
 return 64;}
EOF
gcc -static -O2 -o "$OUT/sxattr" "$OUT/sxattr.c"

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

# --- probe initrd: interactive driver (phases + delta apply + oracle) ------
PROBE=$OUT/irfs-p31
rm -rf "$PROBE"; cp -a "$FIX/irfs-block-overlay" "$PROBE"
cp "$OUT/sxattr" "$PROBE/bin/sxattr"
cat > "$PROBE/init" <<'EOF'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mkdir -p /proc /sys /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev || echo "ASRUN_FATAL: initrd devtmpfs mount failed"
[ -e /lib/modules/virtiofs.ko ] && insmod /lib/modules/virtiofs.ko || true
[ -e /lib/modules/overlay.ko ] && insmod /lib/modules/overlay.ko || echo "ASRUN_FATAL: no overlay.ko"
i=0; while [ ! -e /dev/vdb ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done
[ -e /dev/vda ] && [ -e /dev/vdb ] || echo "ASRUN_FATAL: missing drive pair (vda/vdb)"
mkdir -p /robase /rwupper /newroot
mount -t ext4 -o ro /dev/vda /robase || echo "ASRUN_FATAL: base mount failed"
mount -t ext4 -o rw /dev/vdb /rwupper || echo "ASRUN_FATAL: upper mount failed"
mount -t overlay overlay -o lowerdir=/robase,upperdir=/rwupper/upper,workdir=/rwupper/work /newroot \
  || echo "ASRUN_FATAL: overlay mount failed"
# the control plane (the CAS tree the rollback moves; READ-ONLY)
mkdir -p /newroot/mnt/agentvfs
mount -t virtiofs -o ro agentvfs /newroot/mnt/agentvfs || echo "ASRUN_FATAL: side virtiofs mount failed"
M=/newroot/mnt/agentvfs

phase_a() {
  echo "p31 motd v1" > /newroot/etc/motd          # base-file edit
  sxattr set /newroot/etc/motd user.p31m 7631     # + xattr (hex "v1")
  echo "p31 a1" > /newroot/p31-a1                 # new file
  mkdir /newroot/p31-d1
  echo "p31 f1 v1" > /newroot/p31-d1/f1           # new dir + file
  ln -s /etc/motd /newroot/p31-l1                 # new symlink
  rm -f /newroot/hello.txt                        # base-file delete (whiteout)
  sync
  echo "P31_READY_A"
}
phase_b() {
  echo "p31 motd v2" > /newroot/etc/motd          # modified
  sxattr set /newroot/etc/motd user.p31m 7632     # xattr rewritten (hex "v2")
  sxattr set /newroot/etc/motd user.p31x 99       # + a second attr (must GO at rollback)
  rm -f /newroot/p31-a1                           # deleted (upper-internal)
  echo "p31 f1 v2" > /newroot/p31-d1/f1           # modified
  rm -f /newroot/p31-l1                           # deleted
  echo "p31 a2" > /newroot/p31-a2                 # new (must go at rollback)
  echo "p31 hijacked" > /newroot/hello.txt        # recreated over the whiteout
  sync
  echo "P31_READY_B"
}
apply_rb() {
  local n=0 l op p m u g t x
  while IFS= read -r l; do
    [ "$l" = "RB_END" ] && break
    case "$l" in RB*) : ;; *) continue ;; esac
    op=$(echo "$l" | cut -f2); p=$(echo "$l" | cut -f3)
    case "$op" in
      delete)  rm -rf "/newroot$p" ;;
      mkdir)   m=$(echo "$l" | cut -f4); u=$(echo "$l" | cut -f5); g=$(echo "$l" | cut -f6); x=$(echo "$l" | cut -f7)
               mkdir -p "/newroot$p"; chmod "$m" "/newroot$p"; chown "$u:$g" "/newroot$p"
               sync_x "/newroot$p" "$x" ;;
      file)    x=$(echo "$l" | cut -f4)
               cp -a "$M$p" "/newroot$p"; sync_x "/newroot$p" "$x" ;;
      symlink) t=$(readlink "$M$p"); u=$(echo "$l" | cut -f4); g=$(echo "$l" | cut -f5); x=$(echo "$l" | cut -f6)
               rm -f "/newroot$p"; ln -s "$t" "/newroot$p"; chown -h "$u:$g" "/newroot$p"
               sync_x "/newroot$p" "$x" ;;
    esac
    n=$((n+1))
  done
  sync
  echo "P31_APPLIED ops=$n"
}
# the lossless xattr stamp: sxattr sync sets exactly the op's set and
# removes user.* leftovers a bare cp would leave behind.
sync_x() { # <path> <name:hex,name:hex,...>
  [ -z "$2" ] && return 0
  local args="" kv
  local oldifs=$IFS; IFS=','
  for kv in $2; do args="$args $kv"; done
  IFS=$oldifs
  sxattr sync "$1" $args
}
prove() {
  local bad=0 a b
  [ "$(cat /newroot/etc/motd 2>/dev/null)" = "p31 motd v1" ] || { echo "P31_BAD motd=$(cat /newroot/etc/motd 2>/dev/null)"; bad=1; }
  [ "$(sxattr list /newroot/etc/motd 2>/dev/null)" = "user.p31m=7631" ] || { echo "P31_BAD motd-xattrs: $(sxattr list /newroot/etc/motd 2>/dev/null)"; bad=1; }
  [ -f /newroot/p31-a1 ] || { echo "P31_BAD a1-missing"; bad=1; }
  [ ! -e /newroot/p31-a2 ] || { echo "P31_BAD a2-present"; bad=1; }
  [ "$(cat /newroot/p31-d1/f1 2>/dev/null)" = "p31 f1 v1" ] || { echo "P31_BAD f1"; bad=1; }
  [ "$(readlink /newroot/p31-l1 2>/dev/null)" = "/etc/motd" ] || { echo "P31_BAD l1"; bad=1; }
  [ ! -e /newroot/hello.txt ] || { echo "P31_BAD hello-present"; bad=1; }
  # count parity vs the control plane — the SAME prune set on both walks
  # (mountpoints on the merged side, static-device/image artifacts on both).
  a=$(cd "$M" && find . \( -path ./proc -o -path ./sys -o -path ./dev -o -path ./mnt -o -path ./lost+found \) -prune -o \( -type f -o -type l \) -print | wc -l)
  b=$(cd /newroot && find . \( -path ./proc -o -path ./sys -o -path ./dev -o -path ./mnt -o -path ./lost+found \) -prune -o \( -type f -o -type l \) -print | wc -l)
  [ "$a" = "$b" ] || { echo "P31_BAD count cp=$a merged=$b"; bad=1; }
  echo "P31_ORACLE bad=$bad cp_files=$a merged_files=$b"
}

phase_a
while :; do
  read l < /dev/console
  case "$l" in
    GO_B)     phase_b ;;
    RB_APPLY) apply_rb ;;
    PROVE)    prove; echo "P31_DONE" ;;
    OFF)      break ;;
  esac
done
poweroff -f
EOF
chmod +x "$PROBE/init"
( cd "$PROBE" && find . | cpio -o -H newc --quiet | gzip ) > "$OUT/irfs-p31.cpio.gz"

# --- boot ------------------------------------------------------------------
log "booting the interactive rollback probe"
: > "$OUT/guest.log"
mkfifo "$OUT/fifo"; exec {FCFD}<>"$OUT/fifo"
( cd "$OUT" && exec "$FC" --api-sock fc.sock --id "p31-$$" ) <&"$FCFD" > "$OUT/guest.log" 2> "$OUT/fc.log" &
PIDS+=($!)
for _ in $(seq 100); do [ -S "$OUT/fc.sock" ] && break; sleep 0.1; done
[ -S "$OUT/fc.sock" ] || { tail -n 20 "$OUT/fc.log" >&2; echo "FC socket never appeared" >&2; exit 1; }
fcapi() {
  local code
  code=$(curl -sS --unix-socket "$OUT/fc.sock" -X "$1" -H 'Content-Type: application/json' \
           ${3:+--data-raw "$3"} -o /dev/null -w '%{http_code}' "http://localhost$2")
  [[ $code == 2* ]] || { echo "fc $1 $2 -> $code" >&2; exit 1; }
}
wait_guest() { # <marker> <timeout-s>
  local t0=$SECONDS
  until grep -q "$1" "$OUT/guest.log" 2>/dev/null; do
    (( SECONDS - t0 > $2 )) && { tail -n 30 "$OUT/guest.log" >&2; echo "timeout waiting for $1" >&2; exit 1; }
    grep -q 'ASRUN_FATAL\|P31_BAD' "$OUT/guest.log" && { tail -n 30 "$OUT/guest.log" >&2; echo "fatal/bad in guest" >&2; exit 1; }
    sleep 0.1
  done
}
checkpoint() { # pauses, commits, resumes; prints the root
  fcapi PATCH /vm '{"state": "Paused"}'
  local rep r
  rep=$(api POST /api/v2/agentvfs/checkpoint) || { echo "checkpoint verb failed: $rep" >&2; exit 1; }
  r=$(echo "$rep" | python3 -c "import json,sys; print(json.load(sys.stdin).get('root',''))")
  [ -n "$r" ] || { echo "no root in checkpoint response: $rep" >&2; exit 1; }
  echo "$rep" | python3 -c "
import json, sys
h = json.load(sys.stdin).get('harvest') or {}
print(f'  harvest: dirs={h.get(\"dirs\")} files={h.get(\"files\")} whiteouts={h.get(\"whiteouts\")}')" >&2
  fcapi PATCH /vm '{"state": "Resumed"}'
  echo "$r"
}

fcapi PUT /machine-config '{"vcpu_count": 2, "mem_size_mib": 2048}'
fcapi PUT /boot-source "{
  \"kernel_image_path\": \"$FIX/vmlinuz-dax\",
  \"initrd_path\": \"$OUT/irfs-p31.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off quiet loglevel=3\"
}"
fcapi PUT /fs/agentvfs "{\"fs_id\": \"agentvfs\", \"socket\": \"$OUT/vhost.sock\", \"tag\": \"agentvfs\"}"
fcapi PUT /drives/vda "{\"drive_id\": \"vda\", \"path_on_host\": \"$OUT/images/base.ext4\", \"is_root_device\": false, \"is_read_only\": true}"
fcapi PUT /drives/vdb "{\"drive_id\": \"vdb\", \"path_on_host\": \"$OUT/images/upper.img\", \"is_root_device\": false, \"is_read_only\": false}"
fcapi PUT /actions '{"action_type": "InstanceStart"}'

# --- gen A + checkpoint R1 --------------------------------------------------
wait_guest P31_READY_A 120
R1=$(checkpoint)
log "R1=$R1"
echo "GO_B" > "$OUT/fifo"

# --- gen B + checkpoint R2 --------------------------------------------------
wait_guest P31_READY_B 120
R2=$(checkpoint)
log "R2=$R2"

# --- THE IN-PLACE ROLLBACK --------------------------------------------------
log "rollback: rollback verb (include_delta) + guest apply (no VM restore)"
t0=$(now_ns)
rep=$(api POST /api/v2/agentvfs/rollback "{\"root\": \"$R1\", \"include_delta\": true}")
[ -n "$rep" ] || { echo "rollback verb failed" >&2; exit 1; }
t_verb=$(now_ns)
echo "$rep" | python3 -c "
import json, sys
r = json.load(sys.stdin)
assert r.get('head') == '$R1', f'rollback head wrong: {r}'
ops = r['delta']['ops']
print(f'  rollback verb: head == R1; delta ops={len(ops)}: ' + ', '.join(f\"{o['op']}:{o['path']}\" for o in ops))" | tee -a "$OUT/summary.txt"
# the TSV manifest for the fifo (RB<tab>op<tab>path[<tab>mode/uid/gid]);
# modes as octal for chmod; file ops need none (cp -a carries everything).
python3 - "$rep" > "$OUT/rb.tsv" <<'PYEOF'
import json, sys
ops = json.loads(sys.argv[1])["delta"]["ops"]
def xcsv(o):
    # name=hex,name=hex,... (names can't contain '=' or ',' — the recorded
    # wire limit; empty = no sync work)
    return ",".join(f"{n}={v}" for n, v in o.get("xattrs", []))
print("RB_APPLY")
for o in ops:
    op, p = o["op"], o["path"]
    if op == "delete":
        print(f"RB\tdelete\t{p}")
    elif op == "mkdir":
        print(f"RB\tmkdir\t{p}\t{o['mode']:o}\t{o['uid']}\t{o['gid']}\t{xcsv(o)}")
    elif op == "file":
        print(f"RB\tfile\t{p}\t{xcsv(o)}")
    elif op == "symlink":
        print(f"RB\tsymlink\t{p}\t{o['uid']}\t{o['gid']}\t{xcsv(o)}")
print("RB_END")
PYEOF
cat "$OUT/rb.tsv" > "$OUT/fifo"
wait_guest P31_APPLIED 120
t1=$(now_ns)
VERB_MS=$(( (t_verb - t0) / 1000000 ))
RB_MS=$(( (t1 - t0) / 1000000 ))
APPLY_MS=$(( (t1 - t_verb) / 1000000 ))
grep P31_APPLIED "$OUT/guest.log" | tee -a "$OUT/summary.txt"
echo "  rollback wall: total=${RB_MS} ms (verb=${VERB_MS} ms incl. swap+delta, manifest+guest apply=${APPLY_MS} ms)" | tee -a "$OUT/summary.txt"
echo "  reference — gate24 c46 block-arm VM-restore envelope: ~271 ms" | tee -a "$OUT/summary.txt"

# --- guest oracle + checkpoint R3 + host oracles ----------------------------
echo "PROVE" > "$OUT/fifo"
wait_guest P31_DONE 180
grep P31_ORACLE "$OUT/guest.log" | tee -a "$OUT/summary.txt"
grep -q 'P31_ORACLE bad=0' "$OUT/guest.log" || { echo "guest oracle failed" >&2; exit 1; }

R3=$(checkpoint)
log "R3=$R3"
for dir in "$R1 $R3" "$R3 $R1"; do
  set -- $dir
  n=$(api POST /api/v2/agentvfs/tree_delta "{\"from\": \"$1\", \"to\": \"$2\"}" | python3 -c "import json,sys; print(len(json.load(sys.stdin)['ops']))")
  [ "$n" = "0" ] || { echo "tree_delta($1 -> $2) = $n ops, want 0 (R3 must present R1's effective tree)" >&2; exit 1; }
done
echo "  host oracle: tree_delta(R1,R3) and tree_delta(R3,R1) both empty — R3 == R1's effective tree" | tee -a "$OUT/summary.txt"

echo "OFF" > "$OUT/fifo"   # release the guest (it powers off; the trap reaps FC)
log "guest released"

echo
echo "P31_VERDICT: PASS (in-place live rollback on the block arm: guest-replayed delta, no VM restore; R3 == R1)"
