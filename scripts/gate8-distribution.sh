#!/usr/bin/env bash
# Gate 8: distribution — Dragonfly base path + cross-host fork (spec:
# docs/superpowers/specs/2026-07-31-agentvfs-phase8-dragonfly-design.md).
#
# Arms (one invocation = one pass; the gate stamp is 3 passes + 1 verification):
#   D0  anchor: localfs backend, boot + tree-hash workload (same-run anchor)
#   D1  cold pull: fresh dfdaemon fabric, first boot through peer A's proxy
#   D2  warm same-host: second fresh nydusd through peer A (B2: origin ≤1% blob)
#   D3  cross-peer: first nydusd through peer B (B1: origin ≤2% blob)
#   D4  cross-host fork: parent on "host A" (proxy→peer A), capture → pack copy
#       IN THE STOP WINDOW → cont → transfer bundle → 2 children on "host B"
#       (own packs + parent_store=bundle, proxy→peer B). B3/B4/B6/B7 here.
#
# Failure matrix (each a check): origin down warm/cold, dfdaemon down with
# fallback=true, scheduler down warm, torn bundle (truncated meta.log).
#
# Hosts are SIMULATED (spec, "declared narrowing"): one machine, docker
# network gate8-dfnet, loopback proxy ports. Byte counts and hit rates are
# topology-faithful; latencies are loopback latencies and are stamped as such.
#
# Infra owned by this script (idempotent): docker containers gate8-registry,
# gate8-scheduler, gate8-peer-a, gate8-peer-b + network gate8-dfnet, configs
# under $OUT/gate8-infra/. Bring-up knowledge (firewall, prefetch, rules) is
# recorded in .gate8/dragonfly/BRINGUP.md — key facts: range-only clients need
# proxy.prefetch=true for whole-task P2P sharing; the origin must live ON the
# docker network (container→host traffic is firewalled); the dfdaemon rule
# 'blobs/sha256.*' already routes nydus blob GETs via P2P.
#
# Budgets (fixed in the spec, 2026-07-31; BLOB=blob size in bytes):
#   B1 D3 origin bytes ≤ 2%·BLOB      B2 D2 origin bytes ≤ 1%·BLOB
#   B3 D4 consistency = Gate 6 verbatim + distinct post-divergence roots
#   B4 child pack ≤ 106 KB each; pack copy ≤ 1.1×du(parent); host-B origin
#      bytes ≤ BLOB; child pack < 1/10 parent store
#   B5 boot: D2 ≤ 1.5×D0; D1, D3 ≤ 4×D0 (same run)
#   B6 fork latency (stop→last child verified) ≤ 5250 ms (3× Gate 6 envelope)
#   B7 per-child resume-to-first-useful-work ≤ 1000 ms
#
# P142 mode: `P142_ONLY=1 OUT=/tmp/agentvfs-p142-gate8 bash ...` skips all VM
# arms and certifies immutable AVC artifact clone + thin cross-peer fetch on
# the same fabric. It writes origin body-byte and REMOTE_PEER evidence.
#
# Idempotent: store8*/cache8*/hostb/torn8 recreated per run; gate8-suffixed
# processes swept at start; docker infra left running between runs (bring-up
# is idempotent and self-healing). Logs: $OUT/gate8-guest-*.log,
# $OUT/gate8-nydusd-*.log; snapshot $OUT/hostb/bundle8/parent.vmstate.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
mkdir -p "$OUT"
KVER=$(uname -r)
INFRA=$OUT/gate8-infra
REG=http://127.0.0.1:5008
REG_NET=172.31.8.253:5000          # registry as seen on gate8-dfnet
REPO=workbench
VMSTATE=$OUT/parent8.vmstate
BUNDLE=$OUT/bundle8
HOSTB=$OUT/hostb
QMPY=$OUT/gate8-qmp.py
NCHILD=2
FORK_STR='FORK-BOUNDARY-G8-7c2e91a4'
BLOB_SIZE=0                        # filled from the blob file
SCHED_IMAGE=dragonflyoss/scheduler:v2.5.1
CLIENT_IMAGE=dragonflyoss/client:v1.4.5
REG_IMAGE=registry:2

log() { printf '\n=== %s\n' "$*" >&2; }

kill_pid() { # SIGTERM, 3 s, then SIGKILL (gate5/6 idiom)
  local p=$1
  [[ -n $p ]] || return 0
  kill "$p" 2>/dev/null || true
  for _ in $(seq 30); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  kill -9 "$p" 2>/dev/null || true
  wait "$p" 2>/dev/null || true
}

PIDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
  PIDS=()
  docker rm -f gate8-p142-origin >/dev/null 2>&1 || true
}
trap cleanup EXIT

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

# --- pass/fail machinery -----------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="d0_anchor d1_cold_pull d2_warm_same_host d3_cross_peer tree_sha_consistent d4_parent_snapshot d4_children_resume d4_consistency d4_branch_isolation d4_physical_bytes d4_fork_latency d4_resume fail_origin_down_warm fail_origin_down_cold fail_dfdaemon_down_fallback fail_scheduler_down_warm fail_torn_bundle"
if [[ ${P142_ONLY:-0} = 1 ]]; then
  CHECKS="p142_avc_cold_clone p142_avc_thin_cross_peer"
fi
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE8_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE8_FAIL $1${2:+ $2}"; }

# metrics (filled as arms run; summary prints them either way)
B_D0="?"; B_D1="?"; B_D2="?"; B_D3="?"; O_D1="?"; O_D2="?"; O_D3="?"
FORK_MS="?"; CAPTURE_MS="?"; BUNDLE_BYTES="?"

summary() {
  echo
  echo "guest logs:  $OUT/gate8-guest-*.log"
  echo "nydusd logs: $OUT/gate8-nydusd-*.log"
  echo "infra:       $INFRA (docker: gate8-registry/-scheduler/-peer-a/-peer-b)"
  if [[ ${P142_ONLY:-0} = 1 && $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE8_PASS ($pass checks; P142 AVC artifact distribution)"
    return 0
  fi
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE8_PASS ($pass checks; boots D0=${B_D0}ms D1=${B_D1}ms D2=${B_D2}ms D3=${B_D3}ms; origin bytes D1=${O_D1} D2=${O_D2} D3=${O_D3}; fork=${FORK_MS}ms)"
    return 0
  fi
  echo "GATE8_FAIL ($pass passed, $fail failed)"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE8_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

wait_grep() { # <file> <pattern> <timeout-s>
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

# --- API client (curl over apisock, gate5/6 idiom) ---------------------------
api() { # api <sock> <METHOD> <path> [body]
  local sock=$1 method=$2 path=$3 body=${4:-}
  local args=( -s --max-time 30 --unix-socket "$sock" -X "$method" -w $'\n%{http_code}' )
  [[ -n $body ]] && args+=( -H 'Content-Type: application/json' -d "$body" )
  curl "${args[@]}" "http://localhost$path"
}
RESP_CODE=""; RESP_BODY=""
api_call() { out=$(api "$@") || out=$'\n000'; RESP_CODE=${out##*$'\n'}; RESP_BODY=${out%$'\n'*}; }
jget() { python3 -c 'import sys, json
try:
    d = json.loads(sys.argv[1])
except Exception:
    print(""); sys.exit()
v = d.get(sys.argv[2])
print("" if v is None else v)' "$1" "$2" 2>/dev/null || true; }

# --- origin byte accounting: registry access log, line-count snapshots --------
reg_lines() { docker logs gate8-registry 2>&1 | wc -l; }
origin_bytes_since() { # <line-count snapshot> -> blob-GET response bytes after it
  docker logs gate8-registry 2>&1 | tail -n +$(($1 + 1)) \
    | { grep 'GET /v2/'"$REPO"'/blobs' || true; } | awk '{s+=$10} END {print s+0}'
}
origin_clients_since() { # diagnostic: per-client-IP byte sums after snapshot
  docker logs gate8-registry 2>&1 | tail -n +$(($1 + 1)) \
    | { grep 'GET /v2/'"$REPO"'/blobs' || true; } | awk '{b[$1]+=$10} END {for (k in b) printf "  %s %d\n", k, b[k]}'
}
peer_metric() { # <metrics-port> <TYPE> -> counter value
  curl -s --max-time 5 "http://127.0.0.1:$1/metrics" 2>/dev/null \
    | awk -v t="$2" '$0 ~ "download_traffic{type=\""t"\"}" {print $2}' || echo 0
}

# --- infra: registry -----------------------------------------------------------
ensure_registry() {
  docker image inspect "$REG_IMAGE" >/dev/null 2>&1 || docker pull "$REG_IMAGE" >/dev/null
  if ! docker ps -a --format '{{.Names}}' | grep -qx gate8-registry; then
    log "infra: creating gate8-registry (127.0.0.1:5008)"
    mkdir -p "$OUT/gate8-registry-data"
    docker run -d --name gate8-registry -p 127.0.0.1:5008:5000 \
      -v "$OUT/gate8-registry-data:/var/lib/registry" \
      --restart unless-stopped "$REG_IMAGE" >/dev/null
  elif ! docker ps --format '{{.Names}}' | grep -qx gate8-registry; then
    docker start gate8-registry >/dev/null
  fi
  for _ in $(seq 30); do
    curl -s -o /dev/null --max-time 3 "$REG/v2/_catalog" && break; sleep 1
  done
  docker network inspect gate8-dfnet >/dev/null 2>&1 \
    || docker network create --subnet 172.31.8.0/24 gate8-dfnet >/dev/null
  docker network connect --ip 172.31.8.253 gate8-dfnet gate8-registry 2>/dev/null || true

  # populate the workbench blob if the catalog lacks the repo
  if ! curl -s "$REG/v2/_catalog" | grep -q "$REPO"; then
    log "infra: uploading workbench blob to the registry (one-time)"
    local nimage=$ROOT/thirdparty/nydus/target/debug/nydus-image
    [[ -x $nimage ]] || { "$ROOT/scripts/build-workbench-fixture.sh" >/dev/null; }
    local blob_id
    blob_id=$("$nimage" check "$G8_BOOTSTRAP" 2>/dev/null | grep -oE '[0-9a-f]{64}' | head -1)
    [[ -f $OUT/blobs/$blob_id ]] || abort_run "cannot derive workbench blob id (got '$blob_id')"
    local digest=sha256:$blob_id
    local loc url
    loc=$(curl -sS -D - -o /dev/null -X POST "$REG/v2/$REPO/blobs/uploads/" | grep -i '^location:' | tr -d '\r' | awk '{print $2}')
    case "$loc" in http*) url="$loc" ;; *) url="$REG$loc" ;; esac
    [[ $(curl -sS -o /dev/null -w '%{http_code}' -X PUT -H 'Content-Type: application/octet-stream' \
        --data-binary "@$OUT/blobs/$blob_id" "$url&digest=$digest") = 201 ]] \
      || abort_run "registry blob upload failed"
    local cfg cfgd cfgsz man
    cfg=$(mktemp); man=$(mktemp)
    printf '{"architecture":"amd64","os":"linux","config":{},"rootfs":{"type":"layers","diff_ids":["%s"]}}' "$digest" > "$cfg"
    cfgd=sha256:$(sha256sum "$cfg" | awk '{print $1}'); cfgsz=$(stat -c%s "$cfg")
    loc=$(curl -sS -D - -o /dev/null -X POST "$REG/v2/$REPO/blobs/uploads/" | grep -i '^location:' | tr -d '\r' | awk '{print $2}')
    case "$loc" in http*) url="$loc" ;; *) url="$REG$loc" ;; esac
    curl -sS -o /dev/null -X PUT -H 'Content-Type: application/octet-stream' --data-binary "@$cfg" "$url&digest=$cfgd"
    printf '{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"%s","size":%s},"layers":[{"mediaType":"application/vnd.oci.image.layer.nydus.blob.v1","digest":"%s","size":%s,"annotations":{"containerd.io/snapshot/nydus-blob":"true"}}]}' \
      "$cfgd" "$cfgsz" "$digest" "$BLOB_SIZE" > "$man"
    curl -sS -o /dev/null -X PUT -H 'Content-Type: application/vnd.oci.image.manifest.v1+json' \
      --data-binary "@$man" "$REG/v2/$REPO/manifests/latest"
    rm -f "$cfg" "$man"
  fi
  curl -s "$REG/v2/_catalog" | grep -q "$REPO" || abort_run "registry catalog lacks $REPO after ensure"
}

# --- infra: dragonfly fabric ----------------------------------------------------
write_peer_yaml() { # <file> <advertise-ip>
  cat > "$1" <<YAML
console: true
log: { level: info }
host:
  idc: ''
  location: ''
  ip: $2        # MUST be reachable by the other peer on gate8-dfnet
server:
  pluginDir: /var/lib/dragonfly/plugins/dfdaemon/
  cacheDir: /var/cache/dragonfly/dfdaemon/
download:
  protocol: tcp
  server: { socketPath: /var/run/dragonfly/dfdaemon.sock }
  bandwidthLimit: 50GB
  backToSourceBandwidthLimit: 50GB
  pieceTimeout: 40s
  concurrentPieceCount: 10
upload:
  server: { port: 4000 }
  disableShared: false
  bandwidthLimit: 50GB
scheduler:
  announceInterval: 10s
  scheduleTimeout: 3h
  maxScheduleCount: 5
  enableBackToSource: true
dynconfig: { refreshInterval: 1m }
storage:
  server: { tcpPort: 4005, quicPort: 4006 }
  dir: /var/lib/dragonfly/
  keep: true
  writeBufferSize: 131072
  readBufferSize: 131072
gc:
  interval: 900s
  policy: { taskTTL: 21600s, distHighThresholdPercent: 80, distLowThresholdPercent: 60 }
proxy:
  server: { port: 4001 }
  rules:
    - regex: 'blobs/sha256.*'       # nydus blob GETs route via P2P
    - regex: '/v1/artifacts/.*'     # P142 immutable AVC artifacts route via P2P
  registryMirror: { addr: 'http://172.31.8.253:5000' }
  disableBackToSource: false
  prefetch: true                    # range-only clients (nydusd) need whole-task P2P sharing
  readBufferSize: 32768
metrics: { server: { port: 4002 } }
YAML
}

fabric_reset() { # cold fabric: fresh scheduler + both peers (cold caches)
  log "infra: fabric reset (cold peers)"
  docker image inspect "$SCHED_IMAGE" >/dev/null 2>&1 || docker pull "$SCHED_IMAGE" >/dev/null
  docker image inspect "$CLIENT_IMAGE" >/dev/null 2>&1 || docker pull "$CLIENT_IMAGE" >/dev/null
  mkdir -p "$INFRA/config" "$INFRA/log/scheduler" "$INFRA/log/peer-a" "$INFRA/log/peer-b"
  cat > "$INFRA/config/scheduler.yaml" <<'YAML'
server:
  advertiseIP: 172.31.8.2
  advertisePort: 8002
  listenIP: 0.0.0.0
  port: 8002
scheduler:
  algorithm: default
  backToSourceCount: 200
  retryBackToSourceLimit: 3
  retryLimit: 5
  retryInterval: 1s
  gc:
    pieceDownloadTimeout: 30m
    peerGCInterval: 10s
    peerTTL: 24h
    taskGCInterval: 30m
    hostGCInterval: 5m
    hostTTL: 1h
dynConfig: { refreshInterval: 1m }
YAML
  cat > "$INFRA/config/scheduler-dynconfig.yaml" <<'YAML'
applications: []
seedPeerClusterConfig: { loadLimit: 2000 }
schedulerClusterConfig: { candidateParentLimit: 3, filterParentLimit: 15 }
schedulerClusterClientConfig: { loadLimit: 200 }
YAML
  printf "scheduler:\n  addrs: ['172.31.8.2:8002']\n" > "$INFRA/config/client-dynconfig.yaml"
  write_peer_yaml "$INFRA/config/peer-a.yaml" 172.31.8.11
  write_peer_yaml "$INFRA/config/peer-b.yaml" 172.31.8.12
  for c in gate8-scheduler gate8-peer-a gate8-peer-b; do docker rm -f "$c" >/dev/null 2>&1 || true; done
  docker run -d --name gate8-scheduler --network gate8-dfnet --ip 172.31.8.2 \
    -p 127.0.0.1:8002:8002 -p 127.0.0.1:8100:8000 \
    -v "$INFRA/config/scheduler.yaml:/etc/dragonfly/scheduler.yaml:ro" \
    -v "$INFRA/config/scheduler-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
    -v "$INFRA/log/scheduler:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=:8002 || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$SCHED_IMAGE" >/dev/null
  for p in a b; do
    local ip port mport
    if [[ $p = a ]]; then ip=172.31.8.11; port=4101; mport=4102; else ip=172.31.8.12; port=4201; mport=4202; fi
    docker run -d --name "gate8-peer-$p" --network gate8-dfnet --ip "$ip" \
      -p 127.0.0.1:$port:4001 -p 127.0.0.1:$mport:4002 \
      -v "$INFRA/config/peer-$p.yaml:/etc/dragonfly/dfdaemon.yaml:ro" \
      -v "$INFRA/config/client-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
      -v "$INFRA/log/peer-$p:/var/log/dragonfly" \
      --health-cmd "/bin/grpc_health_probe -addr=unix:///var/run/dragonfly/dfdaemon.sock || exit 1" \
      --health-interval 2s --health-timeout 2s --health-retries 30 \
      "$CLIENT_IMAGE" >/dev/null
  done
  fabric_wait "$@"
}

fabric_wait() { # healthy containers + proxy answering a plain-forward request
  local probe_url=${1:-http://$REG_NET/v2/_catalog}
  local probe_token=${2:-}
  local i h
  for i in $(seq 45); do
    h=0
    for c in gate8-scheduler gate8-peer-a gate8-peer-b; do
      [[ $(docker inspect -f '{{.State.Health.Status}}' "$c" 2>/dev/null) = healthy ]] && h=$((h+1))
    done
    [[ $h = 3 ]] && break
    sleep 2
  done
  [[ $h = 3 ]] || abort_run "dragonfly fabric never became healthy"
  local auth=()
  [[ -n $probe_token ]] && auth=( -H "X-AgentVFS-Token: $probe_token" )
  for i in $(seq 30); do
    curl -s -o /dev/null --max-time 5 -x http://127.0.0.1:4101 "${auth[@]}" "$probe_url" && \
    curl -s -o /dev/null --max-time 5 -x http://127.0.0.1:4201 "${auth[@]}" "$probe_url" && return 0
    sleep 2
  done
  abort_run "dfdaemon proxies never answered plain-forward requests"
}

# --- QMP driver (gate6 idiom + capture_hold/cont split for the stop-window copy)
# capture_hold: stop -> migrate file: -> wait completed -> print, NO cont (the
#   parent pack is quiescent here; bash copies data.pack+meta.log+version into
#   the bundle, then calls cont). cont: cont + GO line. resume: gate6's verbatim.
cat > "$QMPY" <<'PY'
import socket, json, sys, time

def connect_qmp(path, timeout=30.0, retry_s=15.0):
    deadline = time.time() + retry_s
    while True:
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.settimeout(timeout)
            s.connect(path)
            return s, s.makefile('rwb', buffering=0)
        except OSError:
            if time.time() > deadline:
                raise
            time.sleep(0.1)

def read_msg(f):
    line = f.readline()
    if not line:
        raise RuntimeError('QMP closed the connection')
    return json.loads(line.decode())

def execute(f, cmd, args=None):
    f.write((json.dumps({'execute': cmd, 'arguments': args or {}}) + '\n').encode())
    while True:
        msg = read_msg(f)
        if 'return' in msg:
            return msg['return']
        if 'error' in msg:
            raise RuntimeError('QMP error: %s' % json.dumps(msg['error']))

def handshake(f):
    read_msg(f)
    execute(f, 'qmp_capabilities')

def now_ms():
    return int(time.time() * 1000)

def send_go(tty_path, line):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(tty_path)
    s.sendall(line.encode() + b'\n')
    s.close()

def wait_completed(f, timeout_s):
    deadline = time.time() + float(timeout_s)
    st = ''
    last = {}
    while time.time() < deadline:
        r = execute(f, 'query-migrate')
        last = r
        st = r.get('status', '')
        if st in ('completed', 'failed', 'cancelled'):
            break
        time.sleep(0.05)
    return st, last

def cmd_capture_hold(qsock, uri, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'stop')
    print('STOP_T=%d' % now_ms())
    execute(f, 'migrate', {'uri': uri})
    st, last = wait_completed(f, timeout_s)
    print('MIGRATE_STATUS=%s' % st)
    print('MIGRATE_JSON=%s' % json.dumps(last))
    print('END_T=%d' % now_ms())
    # intentionally NOT cont'ed: bash copies the pack in the stop window
    return 0 if st == 'completed' else 1

def cmd_cont(qsock, tty, goline):
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'cont')
    print('CONT_T=%d' % now_ms())
    if goline:
        send_go(tty, goline)
        print('GO_SENT=1')
    return 0

def cmd_resume(qsock, tty, goline, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
    st, last = wait_completed(f, timeout_s)
    print('MIGRATE_STATUS=%s' % st)
    print('MIGRATE_JSON=%s' % json.dumps(last))
    print('END_T=%d' % now_ms())
    if st != 'completed':
        return 1
    execute(f, 'cont')
    print('CONT_T=%d' % now_ms())
    send_go(tty, goline)
    print('GO_SENT=1')
    return 0

if __name__ == '__main__':
    try:
        if sys.argv[1] == 'capture_hold':
            rc = cmd_capture_hold(sys.argv[2], sys.argv[3], sys.argv[4])
        elif sys.argv[1] == 'cont':
            rc = cmd_cont(sys.argv[2], sys.argv[3], sys.argv[4] if len(sys.argv) > 4 else '')
        elif sys.argv[1] == 'resume':
            rc = cmd_resume(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5])
        else:
            sys.stderr.write('usage: qmp.py capture_hold|cont|resume ...\n')
            rc = 2
    except Exception as e:
        print('DRIVER_ERROR=%s' % e)
        rc = 1
    sys.exit(rc)
PY

# --- guest initramfs images ------------------------------------------------------
# irfs8: D-arm guests. Mount the layer at /newroot (no switch_root — Gate 3 owns
# the root-switch claim; the D-arms measure base reads), run the first command
# through the layer's loader, then a full-tree hash sweep (the read workload —
# forces every blob chunk through the backend and doubles as a cross-arm
# correctness oracle: all arms must print the same G8_TREE_SHA).
build_irfs8() {
  rm -rf "$OUT/irfs8"; mkdir -p "$OUT/irfs8"/{bin,proc,sys,dev,lib/modules}
  cat > "$OUT/irfs8/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /newroot
mount -t virtiofs agentvfs /newroot || { echo G8_MOUNT_FAILED; exec /bin/sh; }
echo G8_MOUNT_OK
# the first command must run through the layer's loader: chroot (gate3 idiom —
# the initramfs carries no dynamic loader, so exec'ing /newroot/bin/bash
# directly would fail ENOENT on the interpreter)
chroot /newroot /bin/bash -c 'echo G8_FIRST_COMMAND; uname -m' || echo G8_FIRSTCMD_FAILED
G8_SHA=$(find /newroot -xdev -type f | sort | xargs sha256sum | sha256sum | cut -d' ' -f1)
echo G8_TREE_SHA=$G8_SHA
echo G8_WORKLOAD_DONE
echo G8_DONE
exec /bin/sh
INIT
  cp "$(command -v busybox)" "$OUT/irfs8/bin/busybox"
  ( cd "$OUT/irfs8/bin" && for f in $(./busybox --list); do
      [[ $f = busybox ]] && continue; ln -sf busybox "$f"; done )
  ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
  case "$ko" in
    *.zst) zstd -dq -c "$ko" > "$OUT/irfs8/lib/modules/virtiofs.ko" ;;
    *.xz)  xz -dc "$ko" > "$OUT/irfs8/lib/modules/virtiofs.ko" ;;
    *.gz)  gzip -dc "$ko" > "$OUT/irfs8/lib/modules/virtiofs.ko" ;;
    *)     cp "$ko" "$OUT/irfs8/lib/modules/virtiofs.ko" ;;
  esac
  chmod +x "$OUT/irfs8/init"
  ( cd "$OUT/irfs8" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs8.cpio.gz" )
}

# irfs8fork: D4 parent + children. Gate 6's init verbatim (boundary mechanism,
# held-fd verify, 40-file divergence), markers renamed G8_*.
build_irfs8fork() {
  rm -rf "$OUT/irfs8fork"; mkdir -p "$OUT/irfs8fork"/{bin,proc,sys,dev,mnt,bench,lib/modules}
  cat > "$OUT/irfs8fork/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G8_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs
mkdir -p $V/setup
echo setup-a > $V/setup/a
echo setup-b > $V/setup/b
head -c 64 /dev/zero | tr '\0' 'S' > $V/setup/c
mkdir -p $V/shared
tar -C $V/shared -xf /bench/bench.tar
EXPECT='FORK-BOUNDARY-G8-7c2e91a4'
echo "$EXPECT" > $V/F
exec 8< $V/F
sync
echo G8_BOUNDARY_READY
read GO < /dev/ttyS1
set -- $GO
INST=${2:-x}
got_fd=$(dd bs=4096 count=1 <&8 2>/dev/null | tr -d '\r\n')
got_new=$(cat $V/F 2>/dev/null | tr -d '\r\n')
if [ "$got_fd" = "$EXPECT" ] && [ "$got_new" = "$EXPECT" ]; then
  echo G8_VERIFY_OK
else
  echo "G8_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi
i=1
while [ $i -le 40 ]; do
  echo "tick-inst$INST-$(date +%s)-$i" > $V/load-$i
  i=$((i+1))
done
echo G8_WORKLOAD_DONE
exec /bin/sh
INIT
  cp "$(command -v busybox)" "$OUT/irfs8fork/bin/busybox"
  cp "$WORK/bench.tar" "$OUT/irfs8fork/bench/"
  ( cd "$OUT/irfs8fork/bin" && for f in $(./busybox --list); do
      [[ $f = busybox ]] && continue; ln -sf busybox "$f"; done )
  ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
  case "$ko" in
    *.zst) zstd -dq -c "$ko" > "$OUT/irfs8fork/lib/modules/virtiofs.ko" ;;
    *.xz)  xz -dc "$ko" > "$OUT/irfs8fork/lib/modules/virtiofs.ko" ;;
    *.gz)  gzip -dc "$ko" > "$OUT/irfs8fork/lib/modules/virtiofs.ko" ;;
    *)     cp "$ko" "$OUT/irfs8fork/lib/modules/virtiofs.ko" ;;
  esac
  chmod +x "$OUT/irfs8fork/init"
  ( cd "$OUT/irfs8fork" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs8fork.cpio.gz" )
}

# --- daemon + guest starters ----------------------------------------------------
LAST_DAEMON_PID=""
start_daemon8() { # <tag> <store> <mode: localfs|proxyA|proxyB> [parent_store]
  local tag=$1 store=$2 mode=$3 parent=${4:-}
  local nlog=$OUT/gate8-nydusd-$tag.log backend extra=""
  case "$mode" in
    localfs)
      backend='{ "type": "localfs", "localfs": { "dir": "'"$OUT"'/blobs" } }' ;;
    proxyA|proxyB)
      local port=4101; [[ $mode = proxyB ]] && port=4201
      backend='{ "type": "registry", "registry": { "scheme": "http", "host": "'"$REG_NET"'", "repo": "'"$REPO"'", "skip_verify": true, "proxy": { "url": "http://127.0.0.1:'"$port"'", "fallback": true } } }' ;;
    *) abort_run "start_daemon8: unknown mode $mode" ;;
  esac
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$OUT/nydusd-gate8-$tag.json" <<JSON
{
  "version": 2,
  "backend": $backend,
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache8-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
  rm -f "$OUT/vhost8-$tag.sock" "$OUT/api8-$tag.sock"
  rm -rf "$OUT/cache8-$tag"
  : > "$nlog"
  ( umask 077; exec "$nydusd" virtiofs --sock "$OUT/vhost8-$tag.sock" --rlimit-nofile 0 \
      --apisock "$OUT/api8-$tag.sock" --log-file "$nlog" \
      --config "$OUT/nydusd-gate8-$tag.json" --bootstrap "$G8_BOOTSTRAP" ) &
  LAST_DAEMON_PID=$!; PIDS+=("$LAST_DAEMON_PID")
  for _ in $(seq 100); do [[ -S $OUT/vhost8-$tag.sock && -S $OUT/api8-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost8-$tag.sock || ! -S $OUT/api8-$tag.sock ]]; then
    tail -20 "$nlog" >&2 || true
    abort_run "nydusd ($tag) never created its sockets; see $nlog"
  fi
}

# boot_arm <tag>: boot an irfs8 guest, record BOOT_MS / TREE_SHA / markers.
# Expect failure with EXPECT_FAIL=1 (F2): returns rc 1 when no FIRST_COMMAND.
BOOT_MS=0; TREE_SHA=""
boot_arm() {
  local tag=$1
  local glog=$OUT/gate8-guest-$tag.log
  : > "$glog"
  local t0 t1
  t0=$(date +%s%N)
  qemu-system-x86_64 -m 1024 -smp 2 -nographic -no-reboot \
    -enable-kvm -cpu host \
    -object memory-backend-memfd,id=mem,size=1024M,share=on \
    -numa node,memdev=mem \
    -chardev socket,id=vfs,path="$OUT/vhost8-$tag.sock" \
    -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs \
    -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs8.cpio.gz" \
    -append "console=ttyS0 rdinit=/init" > "$glog" 2>&1 &
  local qpid=$!; PIDS+=("$qpid")
  BOOT_MS=0; TREE_SHA=""
  local i ok=0
  for i in $(seq 600); do
    if grep -q G8_FIRST_COMMAND "$glog" 2>/dev/null; then
      t1=$(date +%s%N); BOOT_MS=$(( (t1 - t0) / 1000000 )); ok=1; break
    fi
    kill -0 "$qpid" 2>/dev/null || break
    sleep 0.1
  done
  if [[ ${EXPECT_FAIL:-0} != 1 && $ok = 1 ]]; then
    for i in $(seq 150); do
      grep -q G8_DONE "$glog" 2>/dev/null && break
      kill -0 "$qpid" 2>/dev/null || break
      sleep 0.2
    done
    TREE_SHA=$(sed -n 's/^G8_TREE_SHA=//p' "$glog" | head -1)
  fi
  kill_pid "$qpid"
  [[ $ok = 1 ]]
}

p142_result_field() { # <json> <field>
  python3 -c 'import json,sys
v=json.loads(sys.argv[1])["result"]
print(v[sys.argv[2]] if v.get(sys.argv[2]) is not None else "")' "$1" "$2"
}

p142_origin_bytes_since() { # <line-count snapshot>
  docker logs gate8-p142-origin 2>&1 | tail -n +$(($1 + 1)) \
    | awk '/AVC_ARTIFACT_SERVE/ {for (i=1;i<=NF;i++) if ($i ~ /^body_bytes=/) {split($i,a,"="); s+=a[2]}} END {print s+0}'
}

p142_dragonfly() {
  log "P142: immutable AVC artifact through the real Dragonfly fabric"
  command -v docker >/dev/null && docker ps >/dev/null 2>&1 \
    || abort_run "docker unusable (P142 needs scheduler + two dfdaemon peers)"
  cargo build -p agentvfs --locked --bin agentvfs-repo
  local repo=$ROOT/target/debug/agentvfs-repo
  local token=agentvfs-p142-gate8-token
  local origin_url=http://172.31.8.20:9000
  local work=$OUT/p142-dragonfly
  docker run --rm -v "$work:/work" --entrypoint /bin/bash ubuntu:24.04 \
    -c 'rm -rf /work/source /work/peer-a /work/peer-b' >/dev/null 2>&1 || true
  rm -rf "$work"
  mkdir -p "$work"/{source,peer-a,peer-b}
  docker network inspect gate8-dfnet >/dev/null 2>&1 \
    || docker network create --subnet 172.31.8.0/24 gate8-dfnet >/dev/null

  "$repo" serve --store "$work/source/store" --socket "$work/source/repo.sock" \
    >"$work/source/serve.out" 2>"$work/source/serve.err" &
  local source_pid=$!; PIDS+=("$source_pid")
  local ready=0
  for _ in $(seq 100); do
    if "$repo" --socket "$work/source/repo.sock" ping >/dev/null 2>&1; then ready=1; break; fi
    sleep 0.1
  done
  [[ $ready = 1 ]] || abort_run "P142 seed authority did not start"
  "$repo" --socket "$work/source/repo.sock" workspace-create \
    --workspace main --branch main --root "$work/source/root" >/dev/null \
    || abort_run "P142 workspace-create failed"
  python3 -c 'import pathlib,sys
root=pathlib.Path(sys.argv[1])
(root/"base.txt").write_text("base")' "$work/source/root"
  local c1 c2 c1_json c2_json
  c1_json=$("$repo" --socket "$work/source/repo.sock" commit --workspace main \
    --agent gate8 --task p142-base)
  c1=$(p142_result_field "$c1_json" commit)
  [[ -n $c1 ]] || abort_run "P142 base commit did not return an id"
  "$repo" --socket "$work/source/repo.sock" workspace-create \
    --workspace base --branch base --from "$c1" >/dev/null \
    || abort_run "P142 base branch creation failed"
  python3 -c 'import pathlib,sys
root=pathlib.Path(sys.argv[1])
with (root/"big.bin").open("wb") as f:
    import random
    f.write(random.Random(142).randbytes(12*1024*1024))' "$work/source/root"
  c2_json=$("$repo" --socket "$work/source/repo.sock" commit --workspace main \
    --agent gate8 --task p142-big)
  c2=$(p142_result_field "$c2_json" commit)
  [[ -n $c2 && $c2 != "$c1" ]] || abort_run "P142 big commit did not return a new id"
  "$repo" --socket "$work/source/repo.sock" shutdown >/dev/null \
    || abort_run "P142 seed authority did not shut down"
  wait "$source_pid" 2>/dev/null || true

  docker rm -f gate8-p142-origin >/dev/null 2>&1 || true
  docker run -d --name gate8-p142-origin --network gate8-dfnet --ip 172.31.8.20 \
    --user "$(id -u):$(id -g)" \
    -e AGENTVFS_REMOTE_TOKEN="$token" \
    -v "$repo:/usr/local/bin/agentvfs-repo:ro" \
    -v "$work/source:/work" \
    --entrypoint /usr/local/bin/agentvfs-repo ubuntu:24.04 \
    serve --store /work/store --socket /work/repo.sock --listen 0.0.0.0:9000 >/dev/null \
    || abort_run "P142 origin container failed to start"
  fabric_reset "$origin_url/v1/refs/main" "$token"

  AGENTVFS_REMOTE_TOKEN="$token" "$repo" serve --store "$work/peer-a/store" --socket "$work/peer-a/repo.sock" \
    >"$work/peer-a/serve.out" 2>"$work/peer-a/serve.err" &
  local pa_pid=$!; PIDS+=("$pa_pid")
  AGENTVFS_REMOTE_TOKEN="$token" "$repo" serve --store "$work/peer-b/store" --socket "$work/peer-b/repo.sock" \
    >"$work/peer-b/serve.out" 2>"$work/peer-b/serve.err" &
  local pb_pid=$!; PIDS+=("$pb_pid")
  for peer in peer-a peer-b; do
    ready=0
    for _ in $(seq 100); do
      if "$repo" --socket "$work/$peer/repo.sock" ping >/dev/null 2>&1; then ready=1; break; fi
      sleep 0.1
    done
    [[ $ready = 1 ]] || abort_run "P142 $peer authority did not start"
  done
  local a_mark a_json a_commit
  a_mark=$(docker logs gate8-p142-origin 2>&1 | wc -l)
  a_json=$(AGENTVFS_REMOTE_TOKEN="$token" "$repo" --socket "$work/peer-a/repo.sock" clone \
    --url "$origin_url" --source-ref main --proxy http://127.0.0.1:4101 \
    --min-run-bytes 5242880) || abort_run "P142 peer A clone transport failed"
  a_commit=$(p142_result_field "$a_json" commit)
  [[ $a_commit = "$c2" ]] || abort_run "P142 peer A cloned $a_commit instead of $c2"
  ok p142_avc_cold_clone "(peer A cloned exact $c2 through dfdaemon; origin body bytes $(p142_origin_bytes_since "$a_mark"))"

  # Let the old client's peer-availability announce window elapse before B.
  sleep 12
  local b_base b_mark b_remote_before b_json b_commit b_origin b_p2p b_remote_after artifact_bytes
  b_base=$(AGENTVFS_REMOTE_TOKEN="$token" "$repo" --socket "$work/peer-b/repo.sock" clone \
    --url "$origin_url" --source-ref base --proxy http://127.0.0.1:4201 \
    --min-run-bytes 5242880) || abort_run "P142 peer B base clone failed"
  [[ $(p142_result_field "$b_base" commit) = "$c1" ]] \
    || abort_run "P142 peer B cloned the wrong base"
  b_mark=$(docker logs gate8-p142-origin 2>&1 | wc -l)
  b_remote_before=$(peer_metric 4202 REMOTE_PEER); b_remote_before=${b_remote_before:-0}
  b_json=$(AGENTVFS_REMOTE_TOKEN="$token" "$repo" --socket "$work/peer-b/repo.sock" fetch-remote \
    --url "$origin_url" --source-ref main --proxy http://127.0.0.1:4201 \
    --min-run-bytes 5242880) || abort_run "P142 peer B thin fetch failed"
  b_commit=$(p142_result_field "$b_json" commit)
  [[ $b_commit = "$c2" ]] || abort_run "P142 peer B fetched $b_commit instead of $c2"
  [[ $(p142_result_field "$b_json" objects_present) -gt 0 ]] \
    || abort_run "P142 peer B did not reuse its existing base objects"
  b_origin=$(p142_origin_bytes_since "$b_mark")
  b_remote_after=$(peer_metric 4202 REMOTE_PEER); b_remote_after=${b_remote_after:-0}
  b_p2p=$((b_remote_after - b_remote_before))
  artifact_bytes=$(stat -c %s "$work/source/store/artifacts/$c2.avpa")
  if (( b_origin * 2 <= artifact_bytes && b_p2p >= 4194304 )); then
    ok p142_avc_thin_cross_peer "(peer B reused base; origin body $b_origin ≤ 50% artifact $artifact_bytes; REMOTE_PEER delta $b_p2p ≥ 4 MiB)"
  else
    bad p142_avc_thin_cross_peer "(origin body $b_origin vs artifact $artifact_bytes; REMOTE_PEER delta $b_p2p; expected origin ≤ 50% and P2P ≥ 4 MiB)"
  fi
}

if [[ ${P142_ONLY:-0} = 1 ]]; then
  p142_dragonfly
  summary
  exit $?
fi

# --- 1. builds + fixture + kernel + sweep ----------------------------------------
log "building vendored nydusd + store_dump"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
cargo build --bin store_dump --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd
store_dump=$ROOT/target/debug/store_dump
G8_BOOTSTRAP=${G8_BOOTSTRAP:-$OUT/boot-workbench.rafs}
"$ROOT/scripts/build-workbench-fixture.sh"
[[ -f $G8_BOOTSTRAP ]] || abort_run "bootstrap $G8_BOOTSTRAP missing"

if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

command -v docker >/dev/null && docker ps >/dev/null 2>&1 \
  || abort_run "docker unusable (gate 8 owns dockerized infra: registry, scheduler, 2 dfdaemon peers)"

BLOB_SIZE=$(stat -c %s "$OUT/blobs/$("$ROOT/thirdparty/nydus/target/debug/nydus-image" check "$G8_BOOTSTRAP" 2>/dev/null | grep -oE '[0-9a-f]{64}' | head -1)" 2>/dev/null || echo 0)
[[ $BLOB_SIZE -gt 0 ]] || abort_run "cannot size the workbench blob"
B1_BUDGET=$(( BLOB_SIZE * 2 / 100 ))
B2_BUDGET=$(( BLOB_SIZE * 1 / 100 ))
echo "workbench blob: $BLOB_SIZE bytes (B1 budget $B1_BUDGET, B2 budget $B2_BUDGET)"

pkill -f 'nydusd-gate8-|vhost8-|api8-|qmp8-|tty8-' 2>/dev/null || true
sleep 0.5
pkill -9 -f 'nydusd-gate8-|vhost8-|api8-|qmp8-|tty8-' 2>/dev/null || true
rm -rf "$OUT"/store8-* "$OUT"/hostb "$OUT"/torn8 "$OUT"/dump8-* "$BUNDLE" \
       "$OUT"/cache8-*
rm -f "$OUT"/vhost8-*.sock "$OUT"/api8-*.sock "$OUT"/qmp8-*.sock "$OUT"/tty8-*.sock \
      "$OUT"/gate8-guest-*.log "$OUT"/gate8-nydusd-*.log "$OUT"/gate8-qemu-*.err \
      "$OUT"/gate8-resume-*.log "$VMSTATE"

build_irfs8
build_irfs8fork
ensure_registry

# --- 2. D0: anchor (localfs) ------------------------------------------------------
log "D0: anchor boot (localfs backend)"
R0_REG=$(reg_lines)
start_daemon8 d0 "$OUT/store8-d0" localfs
boot_arm d0 || abort_run "D0: no G8_FIRST_COMMAND; $OUT/gate8-guest-d0.log"
B_D0=$BOOT_MS; S_D0=$TREE_SHA; O_D0=0
echo "D0 boot-to-first-command ${B_D0} ms; tree sha ${S_D0:0:16}…"

# --- 3. D1: cold pull -------------------------------------------------------------
log "D1: cold fabric, first boot through peer A proxy"
fabric_reset
R1_REG=$(reg_lines)
start_daemon8 d1 "$OUT/store8-d1" proxyA
boot_arm d1 || abort_run "D1: no G8_FIRST_COMMAND (cold pull failed); $OUT/gate8-guest-d1.log"
B_D1=$BOOT_MS; S_D1=$TREE_SHA; O_D1=$(origin_bytes_since "$R1_REG")
echo "D1 boot ${B_D1} ms; origin bytes $O_D1 (blob $BLOB_SIZE); tree sha ${S_D1:0:16}…"

# --- 4. D2: warm same host ---------------------------------------------------------
log "D2: second fresh nydusd on host A (peer A warm)"
R2_REG=$(reg_lines)
start_daemon8 d2 "$OUT/store8-d2" proxyA
boot_arm d2 || abort_run "D2: no G8_FIRST_COMMAND; $OUT/gate8-guest-d2.log"
B_D2=$BOOT_MS; S_D2=$TREE_SHA; O_D2=$(origin_bytes_since "$R2_REG")
echo "D2 boot ${B_D2} ms; origin bytes $O_D2 (budget ≤ $B2_BUDGET); tree sha ${S_D2:0:16}…"

# --- 5. D3: cross-peer ---------------------------------------------------------------
log "D3: first nydusd on host B (peer B cold, peer A warm)"
R3_REG=$(reg_lines)
PA_B2S_0=$(peer_metric 4102 BACK_TO_SOURCE); PA_B2S_0=${PA_B2S_0:-0}
PB_RMT_0=$(peer_metric 4202 REMOTE_PEER); PB_RMT_0=${PB_RMT_0:-0}
start_daemon8 d3 "$OUT/store8-d3" proxyB
boot_arm d3 || abort_run "D3: no G8_FIRST_COMMAND; $OUT/gate8-guest-d3.log"
B_D3=$BOOT_MS; S_D3=$TREE_SHA; O_D3=$(origin_bytes_since "$R3_REG")
PA_B2S_1=$(peer_metric 4102 BACK_TO_SOURCE); PA_B2S_1=${PA_B2S_1:-0}
PB_RMT_1=$(peer_metric 4202 REMOTE_PEER); PB_RMT_1=${PB_RMT_1:-0}
P2P_D3=$((PB_RMT_1 - PB_RMT_0))
echo "D3 boot ${B_D3} ms; origin bytes $O_D3 (budget ≤ $B1_BUDGET); P2P B←peers $P2P_D3 B; tree sha ${S_D3:0:16}…"

# --- D0-D3 checks --------------------------------------------------------------------
B5_D1=$(( B_D1 <= 4 * B_D0 )); B5_D2=$(( B_D2 * 2 <= 3 * B_D0 )); B5_D3=$(( B_D3 <= 4 * B_D0 ))
ok d0_anchor "(boot ${B_D0}ms, tree sha ${S_D0:0:16}… — same-run anchor)"
if [[ $O_D1 -gt 0 && $B5_D1 = 1 ]]; then
  ok d1_cold_pull "(boot ${B_D1}ms ≤ 4×D0(${B_D0}ms); origin bytes $O_D1 (cold: whole blob via peer A, prefetch whole-task)"
else
  bad d1_cold_pull "(boot ${B_D1}ms vs 4×D0=$((4*B_D0))ms; origin $O_D1)"
fi
if [[ $O_D2 -le $B2_BUDGET && $B5_D2 = 1 ]]; then
  ok d2_warm_same_host "(B2: origin $O_D2 ≤ $B2_BUDGET (1% blob); boot ${B_D2}ms ≤ 1.5×D0)"
else
  bad d2_warm_same_host "(B2/B5: origin $O_D2 vs budget $B2_BUDGET; boot ${B_D2}ms vs 1.5×D0=$((B_D0*3/2))ms)"
fi
if [[ $O_D3 -le $B1_BUDGET && $B5_D3 = 1 ]]; then
  ok d3_cross_peer "(B1: origin $O_D3 ≤ $B1_BUDGET (2% blob); P2P served $P2P_D3 B to peer B; boot ${B_D3}ms ≤ 4×D0)"
else
  bad d3_cross_peer "(B1/B5: origin $O_D3 vs budget $B1_BUDGET; boot ${B_D3}ms vs 4×D0=$((4*B_D0))ms; P2P $P2P_D3)"
fi
if [[ -n $S_D0 && $S_D0 = "$S_D1" && $S_D0 = "$S_D2" && $S_D0 = "$S_D3" ]]; then
  ok tree_sha_consistent "(identical tree hash on all four arms — the layer serves byte-identical content through localfs, cold P2P, warm peer, and cross-peer paths)"
else
  bad tree_sha_consistent "(D0=${S_D0:0:12} D1=${S_D1:0:12} D2=${S_D2:0:12} D3=${S_D3:0:12})"
fi

# --- 6. D4: cross-host fork -------------------------------------------------------
log "D4: parent on host A (proxy→peer A), fork 2 children onto host B"
QEMU_BASE8=( -m 512 -smp 2 -display none -monitor none -no-reboot
  -enable-kvm -cpu host
  -object memory-backend-memfd,id=mem,size=512M,share=on
  -numa node,memdev=mem
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs8fork.cpio.gz"
  -append "console=ttyS0 rdinit=/init" )

boot_parent8() {
  local glog=$OUT/gate8-guest-parent.log
  : > "$glog"
  qemu-system-x86_64 "${QEMU_BASE8[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost8-parent.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty8-parent.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp8-parent.sock,server=on,wait=off" \
    > "$OUT/gate8-qemu-parent.err" 2>&1 &
  P_Q=$!; PIDS+=("$P_Q")
  wait_grep "$glog" G8_BOUNDARY_READY 60 && return 0
  tail -30 "$glog" >&2 || true
  return 1
}

boot_child8() { # <k> <tag-prefix c|torn>
  local k=$1 pre=${2:-c}
  local glog=$OUT/gate8-guest-$pre$k.log
  : > "$glog"
  qemu-system-x86_64 "${QEMU_BASE8[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost8-$pre$k.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty8-$pre$k.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp8-$pre$k.sock,server=on,wait=off" \
    -incoming "file:$HOSTB/bundle8/parent.vmstate" -S \
    > "$OUT/gate8-qemu-$pre$k.err" 2>&1 &
  C_Q[$k]=$!; PIDS+=("${C_Q[$k]}")
}

declare -a C_NY C_Q TQ TV RMS CROOTS
P_NY=""; P_Q=""
FORK_MS="?"; CAPTURE_MS="?"; SNAP_BYTES=0; R0=""
RMS_TXT="?,?"

start_daemon8 parent "$OUT/store8-parent" proxyA; P_NY=$LAST_DAEMON_PID
boot_parent8 || abort_run "D4: parent never reached G8_BOUNDARY_READY"

cap_out=$(python3 "$QMPY" capture_hold "$OUT/qmp8-parent.sock" "file:$VMSTATE" 120) || cap_rc=1
cap_rc=${cap_rc:-0}
echo "$cap_out" | sed 's/^/G8_CAPTURE /'
STOP_T=$(echo "$cap_out" | sed -n 's/^STOP_T=//p')
END_T=$(echo "$cap_out" | sed -n 's/^END_T=//p')
MIG_ST=$(echo "$cap_out" | sed -n 's/^MIGRATE_STATUS=//p')
if [[ $cap_rc != 0 || $MIG_ST != completed ]]; then
  python3 "$QMPY" cont "$OUT/qmp8-parent.sock" "$OUT/tty8-parent.sock" "GO 0" >/dev/null 2>&1 || true
  abort_run "D4: parent migrate failed (rc=$cap_rc status=$MIG_ST)"
fi
CAPTURE_MS=$((END_T - STOP_T))
SNAP_BYTES=$(stat -c %s "$VMSTATE" 2>/dev/null || echo 0)
[[ $SNAP_BYTES -gt 0 ]] || { python3 "$QMPY" cont "$OUT/qmp8-parent.sock" "$OUT/tty8-parent.sock" "GO 0" >/dev/null 2>&1 || true; abort_run "D4: snapshot empty after completed migrate"; }

# --- the stop window: boundary root + bundle assembly (pack quiescent) ------------
api_call "$OUT/api8-parent.sock" GET /api/v2/agentvfs/status
R0=$(jget "$RESP_BODY" head)
[[ $RESP_CODE = 200 && -n $R0 ]] || { python3 "$QMPY" cont "$OUT/qmp8-parent.sock" "$OUT/tty8-parent.sock" "GO 0" >/dev/null 2>&1 || true; abort_run "D4: parent status unusable in stop window (code=$RESP_CODE)"; }
PACK_AT_COPY=$(du -sb "$OUT/store8-parent" | cut -f1)
rm -rf "$BUNDLE"; mkdir -p "$BUNDLE/pack"
cp "$VMSTATE" "$BUNDLE/parent.vmstate"
# the pack layout is THREE files (pack_store.rs:5): open_read_only requires
# the "version" marker (pack_store.rs:552), not just data.pack + meta.log
cp "$OUT/store8-parent/data.pack" "$OUT/store8-parent/meta.log" "$OUT/store8-parent/version" "$BUNDLE/pack/"
cp "$G8_BOOTSTRAP" "$BUNDLE/bootstrap.rafs"
printf '{"root":"%s","snapshot_bytes":%s,"pack_bytes":%s,"created":"%s"}\n' \
  "$R0" "$SNAP_BYTES" "$PACK_AT_COPY" "$(date -u +%FT%TZ)" > "$BUNDLE/manifest.json"
BUNDLE_BYTES=$(du -sb "$BUNDLE" | cut -f1)

# cont + transfer + children (transfer AFTER resume: the window holds only the local copy)
python3 "$QMPY" cont "$OUT/qmp8-parent.sock" "$OUT/tty8-parent.sock" "GO 0" >/dev/null \
  || abort_run "D4: parent cont failed after capture"
wait_grep "$OUT/gate8-guest-parent.log" G8_VERIFY_OK 30 \
  || abort_run "D4: parent never printed G8_VERIFY_OK after capture+cont"

tr0=$(now_ms)
mkdir -p "$HOSTB"
cp -a "$BUNDLE" "$HOSTB/bundle8"
tr1=$(now_ms)
echo "G8_TRANSFER bytes=$BUNDLE_BYTES ms=$((tr1 - tr0)) (loopback cp; vmstate $SNAP_BYTES + pack $PACK_AT_COPY + bootstrap)"

for k in 1 2; do
  start_daemon8 "c$k" "$HOSTB/store8-c$k" proxyB "$HOSTB/bundle8/pack"
  C_NY[$k]=$LAST_DAEMON_PID
done
for k in 1 2; do
  TQ[$k]=$(now_ms)
  boot_child8 "$k"
done
declare -a RPIDS
for k in 1 2; do
  ( python3 "$QMPY" resume "$OUT/qmp8-c$k.sock" "$OUT/tty8-c$k.sock" "GO $k" 120 \
      > "$OUT/gate8-resume-c$k.log" 2>&1 ) &
  RPIDS[$k]=$!
done
deadline=$(( $(now_ms) + 90000 ))
vfails=""
while :; do
  alldone=1
  for k in 1 2; do
    [[ -n ${TV[$k]:-} ]] && continue
    glog=$OUT/gate8-guest-c$k.log
    if grep -q G8_VERIFY_OK "$glog" 2>/dev/null; then
      TV[$k]=$(now_ms)
    elif grep -q G8_VERIFY_FAIL "$glog" 2>/dev/null; then
      TV[$k]=-1
      vfails="$vfails c$k:$(grep G8_VERIFY_FAIL "$glog" | head -1)"
    else
      alldone=0
    fi
  done
  [[ $alldone = 1 ]] && break
  [[ $(now_ms) -lt $deadline ]] || break
  sleep 0.02
done
for p in "${RPIDS[@]}"; do wait "$p" || true; done
missing=""
for k in 1 2; do
  [[ -n ${TV[$k]:-} && ${TV[$k]} != -1 ]] || missing="$missing c$k"
done
if [[ -n $missing ]]; then
  for k in 1 2; do
    echo "--- gate8-resume-c$k.log" >&2; tail -5 "$OUT/gate8-resume-c$k.log" >&2 || true
    echo "--- gate8-nydusd-c$k.log (tail)" >&2; tail -10 "$OUT/gate8-nydusd-c$k.log" >&2 || true
  done
  abort_run "D4: children missing G8_VERIFY_OK:$missing;$vfails"
fi
LAST_TV=0
for k in 1 2; do
  RMS[$k]=$(( ${TV[$k]} - ${TQ[$k]} ))
  [[ ${TV[$k]} -gt $LAST_TV ]] && LAST_TV=${TV[$k]}
done
FORK_MS=$((LAST_TV - STOP_T))
RMS_TXT="${RMS[1]},${RMS[2]}"
echo "G8_CHILD_RESUME_MS c1=${RMS[1]} c2=${RMS[2]} (qemu start -> G8_VERIFY_OK)"
echo "G8_FORK_MS=$FORK_MS (parent stop -> last child's G8_VERIFY_OK; includes pack copy, cont, loopback transfer, restore)"

wait_grep "$OUT/gate8-guest-parent.log" G8_WORKLOAD_DONE 60 || abort_run "D4: parent never finished its workload"
for k in 1 2; do
  wait_grep "$OUT/gate8-guest-c$k.log" G8_WORKLOAD_DONE 60 || abort_run "D4: child c$k never finished its workload"
done

# d4 checks
if [[ $MIG_ST = completed && $SNAP_BYTES -gt 0 ]]; then
  ok d4_parent_snapshot "(migrate completed ${CAPTURE_MS}ms; snapshot ${SNAP_BYTES}B; pack copied in the stop window; parent cont'ed + verified)"
else
  bad d4_parent_snapshot "(status=$MIG_ST snap=$SNAP_BYTES)"
fi
if [[ -z $missing && -z $vfails ]]; then
  ok d4_children_resume "(2/2 restored on host B and printed G8_VERIFY_OK; resume ${RMS_TXT}ms)"
else
  bad d4_children_resume "(missing:$missing$vfails)"
fi
cons_ok=1; cons_why=""
for t in parent c1 c2; do
  g=$OUT/gate8-guest-$t.log
  grep -q G8_VERIFY_OK "$g" 2>/dev/null || { cons_ok=0; cons_why="$cons_why $t:no-VERIFY_OK"; }
  grep -q G8_VERIFY_FAIL "$g" 2>/dev/null && { cons_ok=0; cons_why="$cons_why $t:$(grep G8_VERIFY_FAIL "$g" | head -1)"; }
done
# post-divergence roots pairwise distinct (B3's second half)
ck_ok=1; ck_why=""
api_call "$OUT/api8-parent.sock" POST /api/v2/agentvfs/checkpoint
PROOT=$(jget "$RESP_BODY" root)
[[ $RESP_CODE = 200 && -n $PROOT ]] || { ck_ok=0; ck_why="parent checkpoint code=$RESP_CODE"; }
for k in 1 2; do
  api_call "$OUT/api8-c$k.sock" POST /api/v2/agentvfs/checkpoint
  CROOTS[$k]=$(jget "$RESP_BODY" root)
  [[ $RESP_CODE = 200 && -n ${CROOTS[$k]} ]] || { ck_ok=0; ck_why="$ck_why c$k:code=$RESP_CODE"; }
done
allroots="$PROOT ${CROOTS[1]:-} ${CROOTS[2]:-}"
nd=$(echo $allroots | tr ' ' '\n' | sort -u | wc -l)
distinct_ok=1
[[ $nd = 3 ]] || distinct_ok=0
for r in $allroots; do [[ $r != "$R0" ]] || distinct_ok=0; done
if [[ $cons_ok = 1 && $ck_ok = 1 && $distinct_ok = 1 ]]; then
  ok d4_consistency "(B3: held-fd == fresh-open == in-RAM \$EXPECT on all three instances (Gate 6 verbatim); post-divergence roots pairwise distinct)"
else
  bad d4_consistency "(cons:$cons_why ck:$ck_why distinct:$distinct_ok roots=$allroots R0=$R0)"
fi

# branch isolation: pre-checkpoint heads all == R0 (children branched by reference);
# store_dump on COPIES (never the live stores)
heads_ok=1; heads_why=""
for t in c1 c2; do
  api_call "$OUT/api8-$t.sock" GET /api/v2/agentvfs/status
  h=$(jget "$RESP_BODY" head)
  # heads moved past R0 after the checkpoints above; assert on the first ref line instead
  [[ $RESP_CODE = 200 ]] || { heads_ok=0; heads_why="$heads_why $t:code=$RESP_CODE"; }
done
rm -rf "$OUT/dump8-parent"; cp -a "$OUT/store8-parent" "$OUT/dump8-parent"
p_line1=$("$store_dump" "$OUT/dump8-parent" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
nload=$("$store_dump" "$OUT/dump8-parent" --list 2>/dev/null | grep -c '^path=/load-' || true)
c_line1_ok=1
for k in 1 2; do
  rm -rf "$OUT/dump8-c$k"; cp -a "$HOSTB/store8-c$k" "$OUT/dump8-c$k"
  l1=$("$store_dump" "$OUT/dump8-c$k" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
  [[ $l1 = "${CROOTS[$k]:-}" && -n $l1 ]] || c_line1_ok=0
done
# the bundle pack is frozen at R0: its first ref line names the boundary root
# (dump a COPY — store_dump's open-time recovery could otherwise truncate the
# bundle the children have open read-only)
rm -rf "$OUT/dump8-bundle"; cp -a "$HOSTB/bundle8/pack" "$OUT/dump8-bundle"
b_line1=$("$store_dump" "$OUT/dump8-bundle" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
iso_ok=1; iso_why=""
[[ $heads_ok = 1 ]] || iso_ok=0
[[ $p_line1 = "$PROOT" && -n $p_line1 ]] || { iso_ok=0; iso_why="$iso_why parent_ref($p_line1 vs $PROOT)"; }
[[ $nload = 40 ]] || { iso_ok=0; iso_why="$iso_why parent_load_files=$nload"; }
[[ $c_line1_ok = 1 ]] || { iso_ok=0; iso_why="$iso_why child_refs"; }
[[ $b_line1 = "$R0" ]] || { iso_ok=0; iso_why="$iso_why bundle_ref($b_line1 vs R0=$R0)"; }
if [[ $iso_ok = 1 ]]; then
  ok d4_branch_isolation "(bundle pack frozen at boundary R0 ${R0:0:12}… (transferred by reference); parent pack heads at its own root + exactly its own 40 load files; each host-B child pack heads at its own root)"
else
  bad d4_branch_isolation "($iso_why )"
fi

# B4 physical bytes
PB=$PACK_AT_COPY
declare -a CB
CSUM=0; CBMAX=0; cb_txt=""
b4_ok=1; b4_why=""
for k in 1 2; do
  cb=$(du -sb "$HOSTB/store8-c$k" | cut -f1)
  CB[$k]=$cb; CSUM=$((CSUM+cb)); [[ $cb -gt $CBMAX ]] && CBMAX=$cb
  cb_txt="$cb_txt c$k=${cb}B"
  [[ $cb -le 106000 ]] || { b4_ok=0; b4_why="$b4_why c$k pack ${cb}B > 106KB"; }
  [[ $((10 * cb)) -lt $PB ]] || { b4_ok=0; b4_why="$b4_why c$k pack not <1/10 parent"; }
done
PACK_COPY=$(du -sb "$HOSTB/bundle8/pack" | cut -f1)
[[ $((PACK_COPY * 10)) -le $((PB * 11)) ]] || { b4_ok=0; b4_why="$b4_why pack copy ${PACK_COPY} > 1.1×parent ${PB}"; }
HOSTB_ORIGIN=$(origin_bytes_since "$R3_REG")
[[ $HOSTB_ORIGIN -le $BLOB_SIZE ]] || { b4_ok=0; b4_why="$b4_why host-B origin $HOSTB_ORIGIN > blob $BLOB_SIZE"; }
echo "G8_BYTES parent@fork=$PB pack_copy=$PACK_COPY bundle=$BUNDLE_BYTES$cb_txt hostB_origin_since_D3=$HOSTB_ORIGIN"
if [[ $b4_ok = 1 ]]; then
  ok d4_physical_bytes "(B4:$cb_txt (≤106KB each, <1/10 parent); pack copy ${PACK_COPY}B ≤ 1.1× fork-point parent ${PB}B; host-B origin bytes $HOSTB_ORIGIN ≤ blob $BLOB_SIZE; bundle ${BUNDLE_BYTES}B = snapshot + pack + bootstrap — no full-rootfs copy)"
else
  bad d4_physical_bytes "(B4:$b4_why)"
fi
if [[ $FORK_MS -le 5250 ]]; then
  ok d4_fork_latency "(B6: stop→last-child-verify ${FORK_MS}ms ≤ 5250ms (3× Gate 6 envelope, loopback transfer included; capture ${CAPTURE_MS}ms of it)"
else
  bad d4_fork_latency "(B6: ${FORK_MS}ms > 5250ms budget)"
fi
r7_ok=1; r7_why=""
for k in 1 2; do
  [[ ${RMS[$k]} -le 1000 ]] || { r7_ok=0; r7_why="$r7_why c$k=${RMS[$k]}ms"; }
done
if [[ $r7_ok = 1 ]]; then
  ok d4_resume "(B7: ${RMS_TXT}ms, each ≤ 1000ms)"
else
  bad d4_resume "(B7:$r7_why; all: ${RMS_TXT}ms)"
fi

# --- 7. failure matrix ---------------------------------------------------------------
log "failure matrix: F1 origin down warm; F3 dfdaemon down fallback; F4 scheduler down warm; F2 origin down cold; F5 torn bundle"

# F1: origin down, peer warm -> boots from peer cache, zero origin contact
docker stop gate8-registry >/dev/null
start_daemon8 f1 "$OUT/store8-f1" proxyA
if boot_arm f1; then
  ok fail_origin_down_warm "(origin stopped; guest booted through warm peer A; boot ${BOOT_MS}ms)"
else
  bad fail_origin_down_warm "(origin stopped; warm-fabric boot failed — $OUT/gate8-guest-f1.log)"
fi
docker start gate8-registry >/dev/null
for _ in $(seq 30); do curl -s -o /dev/null --max-time 3 "$REG/v2/_catalog" && break; sleep 1; done

# F3: dfdaemon A down, fallback=true -> direct origin fetch (host path)
docker stop gate8-peer-a >/dev/null
RF3=$(reg_lines)
start_daemon8 f3 "$OUT/store8-f3" proxyA
if boot_arm f3 && [[ $(origin_bytes_since "$RF3") -gt 0 ]]; then
  ok fail_dfdaemon_down_fallback "(peer A stopped; fallback=true booted direct from origin (${BOOT_MS}ms; origin served $(origin_bytes_since "$RF3")B on the direct path)"
else
  bad fail_dfdaemon_down_fallback "(boot rc or direct-origin evidence missing; origin delta $(origin_bytes_since "$RF3")B)"
fi
docker start gate8-peer-a >/dev/null
fabric_wait

# F4: scheduler down, warm peers -> local cache still serves
docker stop gate8-scheduler >/dev/null
start_daemon8 f4 "$OUT/store8-f4" proxyA
if boot_arm f4; then
  ok fail_scheduler_down_warm "(scheduler stopped; warm peer A served the boot (${BOOT_MS}ms); cold-pull behavior under a dead scheduler is recorded as out of scope)"
else
  bad fail_scheduler_down_warm "(scheduler stopped; warm-fabric boot failed)"
fi
docker start gate8-scheduler >/dev/null
fabric_wait

# F2: origin down + cold fabric -> bounded, clean failure; daemon stays responsive
fabric_reset
docker stop gate8-registry >/dev/null
start_daemon8 f2 "$OUT/store8-f2" proxyA
f2_ny=$LAST_DAEMON_PID
EXPECT_FAIL=1
if boot_arm f2; then
  bad fail_origin_down_cold "(origin down + cold peer yet the guest BOOTED — impossible unless something served the base; investigate)"
else
  api_call "$OUT/api8-f2.sock" GET /api/v2/agentvfs/status
  if [[ $RESP_CODE = 200 ]]; then
    ok fail_origin_down_cold "(no G8_FIRST_COMMAND within 60s; nydusd answers status 200 — bounded failure, no daemon hang; guest log: $OUT/gate8-guest-f2.log)"
  else
    bad fail_origin_down_cold "(boot failed but nydusd is hung (status $RESP_CODE) — failure is not clean)"
  fi
fi
unset EXPECT_FAIL
docker start gate8-registry >/dev/null
for _ in $(seq 30); do curl -s -o /dev/null --max-time 3 "$REG/v2/_catalog" && break; sleep 1; done

# F5: torn bundle — truncated meta.log; restore finds the boundary root or fails clean
rm -rf "$OUT/torn8" "$OUT/torn8-store"
mkdir -p "$OUT/torn8"
cp "$HOSTB/bundle8/pack/data.pack" "$OUT/torn8/data.pack"
cp "$HOSTB/bundle8/pack/version" "$OUT/torn8/version"
msz=$(stat -c %s "$HOSTB/bundle8/pack/meta.log")
head -c $((msz * 9 / 10)) "$HOSTB/bundle8/pack/meta.log" > "$OUT/torn8/meta.log"
start_daemon8 torn1 "$OUT/torn8-store" proxyB "$OUT/torn8"
boot_child8 1 torn
torn_out=$(python3 "$QMPY" resume "$OUT/qmp8-torn1.sock" "$OUT/tty8-torn1.sock" "GO torn" 60) || true
echo "$torn_out" | sed 's/^/G8_TORN /'
torn_st=$(echo "$torn_out" | sed -n 's/^MIGRATE_STATUS=//p')
if [[ $torn_st != completed ]]; then
  ok fail_torn_bundle "(torn meta.log (90%); migration failed clean — restore error visible, no silent wrong tree)"
else
  api_call "$OUT/api8-torn1.sock" GET /api/v2/agentvfs/status
  h=$(jget "$RESP_BODY" head)
  v=$(grep -o 'G8_VERIFY_[A-Z]*' "$OUT/gate8-guest-torn1.log" 2>/dev/null | head -1 || true)
  if [[ $RESP_CODE = 200 && $h = "$R0" ]]; then
    ok fail_torn_bundle "(torn meta.log (90%) recovered at the boundary root ${R0:0:12}… (recovery scan landed on the last complete record); guest marker ${v:-none})"
  else
    bad fail_torn_bundle "(restore completed but head=$h != bundle root $R0 — silent wrong tree; verify marker ${v:-none})"
  fi
fi

# --- 8. diagnostics (printed, not pass/fail) ------------------------------------------
echo
echo "G8_DIAG origin bytes by client since D1:"
origin_clients_since "$R1_REG"
echo "G8_DIAG peer A traffic: BACK_TO_SOURCE=$(peer_metric 4102 BACK_TO_SOURCE) REMOTE_PEER=$(peer_metric 4102 REMOTE_PEER)"
echo "G8_DIAG peer B traffic: BACK_TO_SOURCE=$(peer_metric 4202 BACK_TO_SOURCE) REMOTE_PEER=$(peer_metric 4202 REMOTE_PEER)"
echo "G8_DIAG nydus stream_prefetch stays OFF (dfdaemon proxy.prefetch=true carries whole-task P2P; bring-up record .gate8/dragonfly/BRINGUP.md)"
echo "G8_DIAG boots (loopback-stamped): D0=${B_D0} D1=${B_D1} D2=${B_D2} D3=${B_D3} ms; fork=${FORK_MS}ms capture=${CAPTURE_MS}ms transfer=${BUNDLE_BYTES}B"

# --- 9. teardown -----------------------------------------------------------------------
log "stopping guests + daemons (docker infra left running; idempotent)"
cleanup
sleep 0.5
leftover=$(pgrep -af 'nydusd-gate8-|vhost8-|api8-|qmp8-|tty8-' || true)
if [[ -n $leftover ]]; then
  echo "G8_LEFTOVER processes after teardown:" >&2
  echo "$leftover" >&2
  pkill -9 -f 'nydusd-gate8-|vhost8-|api8-|qmp8-|tty8-' 2>/dev/null || true
else
  echo "G8_LEFTOVER none"
fi

summary
