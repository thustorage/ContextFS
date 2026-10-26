#!/usr/bin/env bash
# Gate 9.7 cross-host serve (spec: docs/superpowers/specs/
# 2026-08-01-agentvfs-phase9-7-cross-host-serve-design.md): the 9b
# uffd-served lazy restore composed with the 9.5 fetch fabric — a child
# guest on a "remote host" (fresh empty store + its own dfdaemon proxy)
# starts running BEFORE its RAM has fully arrived anywhere on that host:
# every uffd fault that misses the local store fetches its chunk
# (coalesced, frame+checksum+re-hash verified) from the origin's immutable
# export artifact through the Dragonfly fabric, adopts it into the target
# store, and serves it. The target store warms exactly with the guest's
# working set; a warm re-serve on the same store fetches zero records; a
# second "host" serving the same snapshot rides the first host's cached
# pieces (9.5's P2P claim at fault granularity).
#
#   Topology: parent nydusd on $OUT/store97 (branch main), guest with a
#   64 MiB RAM marker + held-fd verify + cooperative GO boundary (gate9b's
#   shape, light-path only — heavy-through-fabric is deliberately not
#   gated: the cost model is linear in pages touched and every batch is
#   re-hash verified, covered hermetically). The memory origin is a
#   CONTAINER on the fetch network (container→host traffic is firewalled
#   on this host — Gate 8 ORIGIN.md): gate97-origin (nginx, sendfile)
#   serves the parent store dir over HTTP with native Range support.
#   Fabric (owned by this script; distinct from gate8's and gate95's):
#   network gate97-dfnet (172.31.10.0/24), gate97-scheduler
#   (172.31.10.2), gate97-peer-a (172.31.10.11, host proxy
#   127.0.0.1:4311), gate97-peer-b (172.31.10.12, host proxy
#   127.0.0.1:4312), gate97-origin (172.31.10.10). dfdaemon proxy rule
#   '/snap-' routes artifact GETs via P2P with prefetch: false — lazy
#   pieces; the page-less light stream (light-<manifest-hex>) travels as a
#   plain-forward whole-file GET (small, once per target; spec risk 6).
#   Hosts are simulated (one machine, docker network): byte counts and
#   hit rates are topology-faithful; latencies are loopback-stamped.
#
#   Flow: parent to boundary -> capture -> split (M1) -> export artifact +
#   join --light (both into the served store dir) -> origin up ->
#   COLD arm (target A store empty, peer A proxy): curl light stream;
#   memsnap serve --fetch ... --proxy ... (pre-warm mman+mtail, then
#   fetch-on-fault) -> cont -> G97_LIGHT_OK -> measurements -> kill A1 ->
#   WARM arm (same target A store, child A2): zero fetches ->
#   CROSS-PEER arm (fresh target B store, peer B proxy, after a 12 s
#   scheduler-announce window): correct + pieces-bounded AND measurably
#   back-to-source (dfdaemon v1.4.5 skips the scheduler for sub-piece
#   ranges — the run-3 finding, recorded in the spec) ->
#   failure arms: proxy-kill under B1's late touch (bounded retry, then
#   the serve dies and the guest STALLS — never fabricated), kill -9 of
#   A2's serve (stall, as gate9b).
#
#   Checks (GATE97_PASS/GATE97_FAIL each + summary):
#     1 parent_snapshot          capture completed, snapshot non-empty,
#                                parent verify+light+workload
#     2 uffd_prereq              /dev/userfaultfd probe
#     3 split_export             split <= 2000 ms; artifact + light stream
#                                non-empty; export recorded
#     4 cold_serve_start         B1': spawn -> ready <= 60000 ms (pre-warm
#                                + inject + load + clawback through the
#                                fabric)
#     5 cold_child_resume        B2': cont -> G97_LIGHT_OK <= 60000 ms;
#                                1 MiB marker-prefix sha == parent's
#     6 cold_fetch_economy       fetched records > 0; fetched bytes
#                                0 < x <= 64 MiB (vs ~170 MB image);
#                                origin /snap- requests <= 24 (vs 41
#                                pieces for the whole artifact in 9.5)
#     7 warm_serve_adoption      A2: fetched records <= 5% of cold's
#                                (guest page touches are not bit-exact
#                                deterministic — run 3: 10/7114; bar
#                                re-budgeted 2% -> 5% 2026-08-16), pre-warm
#                                all-present, cont -> LIGHT_OK <= 10000 ms
#     8 cross_peer_back_to_source_finding
#                                B1 via peer B: correct + pieces-bounded
#                                (origin /snap- delta <= 24) AND > 2 —
#                                dfdaemon v1.4.5 skips the scheduler for
#                                range.length <= MIN_PIECE_LENGTH (4 MiB),
#                                so 129 KiB fault batches go back-to-source
#                                (run 3: 22/22; client task.rs). P2P for
#                                fault-granular fetch needs
#                                scheduler-engaging windows: future work.
#     9 fork_fs_memory_consistency  held-fd == fresh-open == $EXPECT on
#                                parent + A1 + A2 + B1
#    10 parent_unaffected        parent markers complete; parent mem.pack
#                                byte-frozen since split (serves write to
#                                target stores only)
#    11 serve_death_stalls       kill -9 A2's serve -> late touch stalls,
#                                no G97_LATE_DONE, QEMU alive
#    12 fetch_failure_bounded    peer B proxy stopped under B1's late
#                                touch -> serve retries then fails loud
#                                ("serve loop failed" <= 20 s), guest
#                                stalls, never fabricated
#    13 leftover_processes       none after teardown
#
# Idempotent: store97*/cache97-*/target97-*/gate97 docker containers are
# recreated per run; the EXIT trap kills what this run started. Logs:
# $OUT/gate97-guest-{parent,c1,c2,c3}.log, $OUT/gate97-nydusd-*.log,
# $OUT/gate97-serve-c*.log, snapshot $OUT/parent97.vmstate, artifact
# $STORE/snap-<manifest>, light stream $STORE/light-<manifest>.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p0}
WORK=$OUT/workbench
KVER=$(uname -r)
STORE=$OUT/store97
VMSTATE=$OUT/parent97.vmstate
QMPY=$OUT/gate97-qmp.py
G97_BOOTSTRAP=${G97_BOOTSTRAP:-$OUT/boot-workbench.rafs}
FORK_STR='FORK-BOUNDARY-G97-8d4e21a7'

# --- fetch fabric (owned by this script; distinct from gate8's/gate95's) ---
INFRA=$OUT/gate97-infra
DFNET=gate97-dfnet
SUBNET=172.31.10.0/24
SCHED_IP=172.31.10.2
ORIGIN_IP=172.31.10.10
PEERA_IP=172.31.10.11
PEERB_IP=172.31.10.12
PROXY_A=127.0.0.1:4311
PROXY_B=127.0.0.1:4312
ORIGIN_PORT=8000
SCHED_IMAGE=dragonflyoss/scheduler:v2.5.1
CLIENT_IMAGE=dragonflyoss/client:v1.4.5
ORIGIN_IMAGE=nginx:1.27-alpine
TARGET_A=$OUT/target97-a
TARGET_B=$OUT/target97-b
LIGHT_A=$OUT/light97-a.vmstate
LIGHT_B=$OUT/light97-b.vmstate

log() { printf '\n=== %s\n' "$*" >&2; }

# kill_pid <pid>: SIGTERM, wait up to 3 s, escalate to SIGKILL (gate5 idiom)
kill_pid() {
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

P_NY=""; P_Q=""
declare -a C_NY C_Q C_SRV TQ TV
cleanup() {
  for p in "${C_Q[@]:-}"; do kill_pid "$p"; done
  for p in "${C_SRV[@]:-}"; do kill_pid "$p"; done
  kill_pid "$P_Q"
  for p in "${C_NY[@]:-}"; do kill_pid "$p"; done
  kill_pid "$P_NY"
  for c in gate97-scheduler gate97-peer-a gate97-peer-b gate97-origin; do
    docker rm -f "$c" >/dev/null 2>&1 || true
  done
  P_NY=""; P_Q=""; C_NY=(); C_Q=(); C_SRV=()
}
trap cleanup EXIT

now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

# --- 1. builds + fixture + kernel + stray sweep --------------------------------
log "building vendored nydusd + store_dump + memsnap"
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml"
cargo build --bin store_dump --bin memsnap --manifest-path "$ROOT/Cargo.toml"
nydusd=$ROOT/target/debug/nydusd
store_dump=$ROOT/target/debug/store_dump
memsnap=$ROOT/target/debug/memsnap
"$ROOT/scripts/build-workbench-fixture.sh"

if [[ ! -f $OUT/vmlinuz ]]; then
  log "fetching linux-image-$KVER"
  mkdir -p "$OUT/deb/x"
  ( cd "$OUT/deb" && apt-get download "linux-image-$KVER" )
  dpkg-deb -x "$OUT"/deb/linux-image-"$KVER"_*.deb "$OUT/deb/x"
  cp "$OUT/deb/x/boot/vmlinuz-$KVER" "$OUT/vmlinuz"
fi

# sweep leftovers from previous gate97 runs (patterns are gate97-specific)
pkill -f 'nydusd-gate97-|vhost97-|api97-|qmp97-|tty97-' 2>/dev/null || true
pkill -f 'memsnap serve .*target97-' 2>/dev/null || true
sleep 0.5
pkill -9 -f 'nydusd-gate97-|vhost97-|api97-|qmp97-|tty97-' 2>/dev/null || true
pkill -9 -f 'memsnap serve .*target97-' 2>/dev/null || true
for c in gate97-scheduler gate97-peer-a gate97-peer-b gate97-origin; do
  docker rm -f "$c" >/dev/null 2>&1 || true
done

rm -rf "$STORE" "$OUT"/store97-c1 "$OUT"/store97-c2 "$OUT"/store97-c3 \
       "$OUT"/cache97-parent "$OUT"/cache97-c1 "$OUT"/cache97-c2 "$OUT"/cache97-c3 \
       "$TARGET_A" "$TARGET_B"
rm -f "$OUT"/vhost97-*.sock "$OUT"/api97-*.sock "$OUT"/qmp97-*.sock "$OUT"/tty97-*.sock \
      "$OUT"/gate97-guest-*.log "$OUT"/gate97-nydusd-*.log "$OUT"/gate97-qemu-*.err \
      "$OUT"/gate97-resume-*.log "$OUT"/gate97-serve-*.log \
      "$OUT"/nydusd-gate97-*.json "$OUT"/ready97-* "$VMSTATE" "$LIGHT_A" "$LIGHT_B"

# --- 2. pass/fail machinery ------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="parent_snapshot uffd_prereq split_export cold_serve_start cold_child_resume cold_fetch_economy warm_serve_adoption cross_peer_back_to_source_finding fork_fs_memory_consistency parent_unaffected serve_death_stalls fetch_failure_bounded leftover_processes"
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE97_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE97_FAIL $1${2:+ $2}"; }

CAPTURE_MS="?"; SNAP_BYTES="?"; SPLIT_MS="?"; EXPORT_MS="?"
COLD_B1="?"; COLD_B2="?"; COLD_FR="?"; COLD_FB="?"; COLD_ORIG="?"; COLD_SERVED="?"
WARM_B1="?"; WARM_B2="?"; XP_B1="?"; XP_B2="?"; XP_ORIG="?"

summary() {
  echo
  echo "guest logs:  $OUT/gate97-guest-{parent,c1,c2,c3}.log"
  echo "nydusd logs: $OUT/gate97-nydusd-{parent,c1,c2,c3}.log"
  echo "serve logs:  $OUT/gate97-serve-c{1,2,3}.log"
  echo "snapshot:    $VMSTATE (artifact/light in $STORE)"
  echo "infra:       $INFRA (docker: gate97-scheduler/-peer-a/-peer-b/-origin)"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE97_PASS (13 checks; capture=${CAPTURE_MS}ms; split=${SPLIT_MS}ms; cold B1=${COLD_B1}ms B2=${COLD_B2}ms fetched=${COLD_FR}rec/${COLD_FB}B origin=${COLD_ORIG} served=${COLD_SERVED}B; warm B1=${WARM_B1}ms B2=${WARM_B2}ms; xpeer origin=${XP_ORIG})"
    return 0
  fi
  echo "GATE97_FAIL ($pass passed, $fail failed; capture=${CAPTURE_MS}ms; split=${SPLIT_MS}ms; cold B1=${COLD_B1}ms B2=${COLD_B2}ms fetched=${COLD_FR}rec/${COLD_FB}B origin=${COLD_ORIG} served=${COLD_SERVED}B; warm B1=${WARM_B1}ms B2=${WARM_B2}ms; xpeer origin=${XP_ORIG})"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE97_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

# --- 3. helpers --------------------------------------------------------------------
wait_grep() { # <file> <pattern> <timeout-s> -> rc 0 when the pattern appears
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

# --- fetch fabric (gate9.5's mechanism, gate97's topology) -------------------------
write_peer_yaml() { # <path> <advertiseIP> — dfdaemon with the memsnap P2P rule
  cat > "$1" <<YAML
aliveTime: 0s
gcInterval: 1m0s
keepAlive: true
verbose: true
console: true
hostname: ""
ip: $2        # MUST be reachable by the other peer on gate97-dfnet
logDir: /var/log/dragonfly
workHome: /var/lib/dragonfly
cacheDir: /var/lib/dragonfly/cache
pluginDir: /var/lib/dragonfly/plugins
dataDir: /var/lib/dragonfly
security:
  insecure: true
  cacerts: []
  certs: []
  tlsVerify: false
tls: { enabled: false }
download:
  server: { socketPath: /var/run/dragonfly/dfdaemon.sock }
  rateLimit: 5000MB
  pieceLength: 4194304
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
    - regex: '/snap-'   # immutable export artifacts route via P2P
  disableBackToSource: false
  prefetch: false                   # lazy pieces — a ranged GET pulls only
                                  # its own pieces (whole-task prefetch would
                                  # defeat fault-driven fetch)
  readBufferSize: 32768
metrics: { server: { port: 4002 } }
YAML
}

fabric_reset() { # cold fabric: fresh scheduler + both peers + origin (cold caches)
  log "infra: fabric reset (cold peers)"
  docker image inspect "$SCHED_IMAGE" >/dev/null 2>&1 || docker pull "$SCHED_IMAGE" >/dev/null
  docker image inspect "$CLIENT_IMAGE" >/dev/null 2>&1 || docker pull "$CLIENT_IMAGE" >/dev/null
  docker image inspect "$ORIGIN_IMAGE" >/dev/null 2>&1 || docker pull "$ORIGIN_IMAGE" >/dev/null
  docker network inspect "$DFNET" >/dev/null 2>&1 \
    || docker network create --subnet "$SUBNET" "$DFNET" >/dev/null
  mkdir -p "$INFRA/config" "$INFRA/log/scheduler" "$INFRA/log/peer-a" "$INFRA/log/peer-b"
  cat > "$INFRA/config/scheduler.yaml" <<'YAML'
server:
  advertiseIP: 172.31.10.2
  advertisePort: 8002
  listenIP: 0.0.0.0
  port: 8002
scheduler:
  algorithm: default
  backToSourceCount: 200
  # 12 x 1s of scheduling attempts before the client latches a task
  # back-to-source (gate9.5 run-4 finding: the candidate-parent filter can
  # return empty for >= 2.1 s even with a Succeeded parent)
  retryBackToSourceLimit: 12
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
  printf "scheduler:\n  addrs: ['172.31.10.2:8002']\n" > "$INFRA/config/client-dynconfig.yaml"
  write_peer_yaml "$INFRA/config/peer-a.yaml" "$PEERA_IP"
  write_peer_yaml "$INFRA/config/peer-b.yaml" "$PEERB_IP"
  for c in gate97-scheduler gate97-peer-a gate97-peer-b; do docker rm -f "$c" >/dev/null 2>&1 || true; done
  docker run -d --name gate97-scheduler --network "$DFNET" --ip "$SCHED_IP" \
    -v "$INFRA/config/scheduler.yaml:/etc/dragonfly/scheduler.yaml:ro" \
    -v "$INFRA/config/scheduler-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
    -v "$INFRA/log/scheduler:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=:8002 || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$SCHED_IMAGE" >/dev/null
  docker run -d --name gate97-peer-a --network "$DFNET" --ip "$PEERA_IP" \
    -p 127.0.0.1:4311:4001 -p 127.0.0.1:4313:4002 \
    -v "$INFRA/config/peer-a.yaml:/etc/dragonfly/dfdaemon.yaml:ro" \
    -v "$INFRA/config/client-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
    -v "$INFRA/log/peer-a:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=unix:///var/run/dragonfly/dfdaemon.sock || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$CLIENT_IMAGE" >/dev/null
  docker run -d --name gate97-peer-b --network "$DFNET" --ip "$PEERB_IP" \
    -p 127.0.0.1:4312:4001 -p 127.0.0.1:4314:4002 \
    -v "$INFRA/config/peer-b.yaml:/etc/dragonfly/dfdaemon.yaml:ro" \
    -v "$INFRA/config/client-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
    -v "$INFRA/log/peer-b:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=unix:///var/run/dragonfly/dfdaemon.sock || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$CLIENT_IMAGE" >/dev/null
  fabric_wait
}

fabric_wait() { # healthy containers + both proxies answering a plain-forward request
  local i h
  for i in $(seq 45); do
    h=0
    for c in gate97-scheduler gate97-peer-a gate97-peer-b; do
      [[ $(docker inspect -f '{{.State.Health.Status}}' "$c" 2>/dev/null) = healthy ]] && h=$((h+1))
    done
    [[ $h = 3 ]] && break
    sleep 2
  done
  [[ $h = 3 ]] || abort_run "gate97 dragonfly fabric never became healthy"
}

origin_start() { # serve the parent store from a container on the fetch network
  # nginx + sendfile (gate9.5 run 4/5 finding: a GIL-serialized python
  # origin straggler poisoned the scheduler's bad-parent evaluator)
  cat > "$INFRA/config/origin-nginx.conf" <<'NGINX'
worker_processes auto;
events { worker_connections 1024; }
http {
  sendfile on;
  log_format main 'ORIGIN_LOG "$request" $status $bytes_sent';
  access_log /dev/stdout main;
  server {
    listen 8000;
    root /store;
    autoindex off;
  }
}
NGINX
  docker rm -f gate97-origin >/dev/null 2>&1 || true
  chmod o+rX "$STORE"; chmod o+r "$STORE/version" 2>/dev/null || true
  docker run -d --name gate97-origin --network "$DFNET" --ip "$ORIGIN_IP" \
    -v "$STORE:/store:ro" -v "$INFRA/config/origin-nginx.conf:/etc/nginx/nginx.conf:ro" \
    "$ORIGIN_IMAGE" >/dev/null
  for _ in $(seq 30); do
    curl -sf -o /dev/null --max-time 2 -x "http://$PROXY_A" "http://$ORIGIN_IP:$ORIGIN_PORT/version" && return 0
    sleep 1
  done
  docker logs gate97-origin >&2 || true
  abort_run "origin server never answered through peer A's proxy"
}

origin_snap_lines() { docker logs gate97-origin 2>&1 | grep -c 'GET /snap-' || true; }

# --- QMP driver (gate9b's, verbatim) ------------------------------------------------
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

def cmd_capture(qsock, uri, tty, goline, timeout_s):
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'stop')
    t0 = now_ms()
    print('STOP_T=%d' % t0)
    execute(f, 'migrate', {'uri': uri})
    deadline = time.time() + float(timeout_s)
    st = ''
    while time.time() < deadline:
        st = execute(f, 'query-migrate').get('status', '')
        if st in ('completed', 'failed', 'cancelled'):
            break
        time.sleep(0.05)
    print('MIGRATE_STATUS=%s' % st)
    print('END_T=%d' % now_ms())
    try:
        execute(f, 'cont')
    except Exception as e:
        print('CONT_ERROR=%s' % e)
    if st == 'completed':
        send_go(tty, goline)
        print('GO_SENT=1')
        return 0
    try:
        send_go(tty, goline)
    except Exception:
        pass
    return 1

def cmd_cont_go(qsock, tty, goline):
    s, f = connect_qmp(qsock)
    handshake(f)
    execute(f, 'cont')
    print('CONT_T=%d' % now_ms())
    send_go(tty, goline)
    print('GO_SENT=1')
    return 0

if __name__ == '__main__':
    try:
        if sys.argv[1] == 'capture':
            rc = cmd_capture(sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5], sys.argv[6])
        elif sys.argv[1] == 'cont_go':
            rc = cmd_cont_go(sys.argv[2], sys.argv[3], sys.argv[4])
        else:
            sys.stderr.write('usage: qmp.py capture|cont_go ...\n')
            rc = 2
    except Exception as e:
        print('DRIVER_ERROR=%s' % e)
        rc = 1
    sys.exit(rc)
PY

# --- 4. guest initramfs (ONE image — parent and children run identical code) -------
# Light-path only (spec): the full-64MiB heavy proof lives in gate9b (local);
# here every fetched batch is re-hash verified by construction and the
# marker-prefix sha covers served-content correctness.
rm -rf "$OUT/irfs97"; mkdir -p "$OUT/irfs97"
cat > "$OUT/irfs97/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G97_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs

# --- small setup workload (pre-fork state) ---
mkdir -p $V/setup
echo setup-a > $V/setup/a
echo setup-b > $V/setup/b
head -c 64 /dev/zero | tr '\0' 'S' > $V/setup/c
mkdir -p $V/shared
tar -C $V/shared -xf /bench/bench.tar
EXPECT='FORK-BOUNDARY-G97-8d4e21a7'
echo "$EXPECT" > $V/F
exec 8< $V/F          # hold an open fd on F across the fork
# --- RAM fidelity marker: 64 MiB in guest RAM; the 1 MiB prefix sha is the
# light child's served-content oracle (256 sequential pages, fetched on
# fault) ---
head -c 67108864 /dev/urandom > /marker.bin
PREFIX_SHA=$(head -c 1048576 /marker.bin | sha256sum | cut -d' ' -f1)
echo "G97_PREFIX_SHA=$PREFIX_SHA"
sync
echo G97_BOUNDARY_READY

read GO < /dev/ttyS1
echo "G97_GOT_LINE=[$GO]"
set -- $GO
INST=${2:-x}

# --- post-resume verification: held fd AND fresh open must equal $EXPECT ---
got_fd=$(dd bs=4096 count=1 <&8 2>/dev/null | tr -d '\r\n')
got_new=$(cat $V/F 2>/dev/null | tr -d '\r\n')
if [ "$got_fd" = "$EXPECT" ] && [ "$got_new" = "$EXPECT" ]; then
  echo G97_VERIFY_OK
else
  echo "G97_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi

# --- light path: the marker's first 1 MiB + a tiny workload ---
psha=$(head -c 1048576 /marker.bin | sha256sum | cut -d' ' -f1)
if [ "$psha" = "$PREFIX_SHA" ]; then
  echo "G97_LIGHT_OK sha=$psha"
else
  echo "G97_LIGHT_FAIL sha=$psha want=$PREFIX_SHA"
fi
i=1
while [ $i -le 5 ]; do
  echo "lite-inst$INST-$i" > $V/lite-$i
  i=$((i+1))
done
echo G97_WORKLOAD_DONE
read GO2 < /dev/ttyS1
# released only in the failure arms: touches brand-new pages
head -c 4194304 /dev/urandom > /late.bin
echo G97_LATE_DONE
exec /bin/sh
INIT
mkdir -p "$OUT/irfs97"/{bin,proc,sys,dev,mnt,bench,lib/modules}
cp "$(command -v busybox)" "$OUT/irfs97/bin/busybox"
cp "$WORK/bench.tar" "$OUT/irfs97/bench/"
( cd "$OUT/irfs97/bin" && for f in $(./busybox --list); do
    [[ $f = busybox ]] && continue
    ln -sf busybox "$f"
  done )
ko=$(find "/lib/modules/$KVER" -name 'virtiofs.ko*' | head -1)
case "$ko" in
  *.zst) zstd -dq -c "$ko" > "$OUT/irfs97/lib/modules/virtiofs.ko" ;;
  *.xz)  xz -dc "$ko" > "$OUT/irfs97/lib/modules/virtiofs.ko" ;;
  *.gz)  gzip -dc "$ko" > "$OUT/irfs97/lib/modules/virtiofs.ko" ;;
  *)     cp "$ko" "$OUT/irfs97/lib/modules/virtiofs.ko" ;;
esac
chmod +x "$OUT/irfs97/init"
( cd "$OUT/irfs97" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs97.cpio.gz" )

# --- 4b. fetch fabric: scheduler + 2 peers + (later) the origin container ------
docker info >/dev/null 2>&1 \
  || abort_run "docker unusable (gate 9.7 owns dockerized infra: scheduler, 2 dfdaemon peers, origin)"
fabric_reset

# --- 5. daemon + guest starters -----------------------------------------------------
LAST_DAEMON_PID=""
start_daemon() { # <tag> <store> [parent_store]; sets LAST_DAEMON_PID
  local tag=$1 store=$2 parent=${3:-}
  local nlog=$OUT/gate97-nydusd-$tag.log
  local extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$OUT/nydusd-gate97-$tag.json" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$OUT/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$OUT/cache97-$tag" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
  rm -f "$OUT/vhost97-$tag.sock" "$OUT/api97-$tag.sock"
  : > "$nlog"
  ( umask 077; exec "$nydusd" virtiofs --sock "$OUT/vhost97-$tag.sock" --rlimit-nofile 0 \
      --apisock "$OUT/api97-$tag.sock" --log-file "$nlog" \
      --config "$OUT/nydusd-gate97-$tag.json" --bootstrap "$G97_BOOTSTRAP" ) &
  LAST_DAEMON_PID=$!
  for _ in $(seq 100); do [[ -S $OUT/vhost97-$tag.sock && -S $OUT/api97-$tag.sock ]] && break; sleep 0.1; done
  if [[ ! -S $OUT/vhost97-$tag.sock || ! -S $OUT/api97-$tag.sock ]]; then
    tail -20 "$nlog" >&2 || true
    abort_run "nydusd ($tag) never created its sockets; see $nlog"
  fi
}

# the migration-identical machine config shared by parent and children
QEMU_BASE=( -m 512 -smp 2 -display none -monitor none -no-reboot
  -enable-kvm -cpu host
  -object memory-backend-memfd,id=mem,size=512M,share=on
  -numa node,memdev=mem
  -device vhost-user-fs-pci,chardev=vfs,tag=agentvfs
  -kernel "$OUT/vmlinuz" -initrd "$OUT/initramfs97.cpio.gz"
  -append "console=ttyS0 rdinit=/init" )

boot_parent() {
  local glog=$OUT/gate97-guest-parent.log
  qemu-system-x86_64 "${QEMU_BASE[@]}" \
    -chardev socket,id=vfs,path="$OUT/vhost97-parent.sock" \
    -serial "file:$glog" \
    -serial "unix:$OUT/tty97-parent.sock,server=on,wait=off" \
    -qmp "unix:$OUT/qmp97-parent.sock,server=on,wait=off" \
    > "$OUT/gate97-qemu-parent.err" 2>&1 &
  P_Q=$!
  wait_grep "$glog" G97_BOUNDARY_READY 60 && return 0
  tail -30 "$glog" >&2 || true
  tail -20 "$OUT/gate97-qemu-parent.err" >&2 || true
  return 1
}

# start a lazy cross-host child THROUGH memsnap serve --fetch: the serve is
# QEMU's parent (ptrace), pre-warms manifest+tail through the proxy, then
# resolves every local chunk miss against the remote artifact on fault.
start_fetch_child() { # <k> <target-store> <light-stream> <proxy>
  local k=$1 tstore=$2 light=$3 proxy=$4
  local slog=$OUT/gate97-serve-c$k.log
  : > "$slog"
  rm -f "$OUT/ready97-c$k"
  TQ[$k]=$(now_ms)
  # the fetching serve adopts the ARTIFACT's manifest hash (ART_MHASH;
  # == MHASH for a v1/v2 pass-through export, the dense-v3 artifact hash
  # for a v4 source)
  "$memsnap" serve mem "$ART_MHASH" "$tstore" \
    --qmp "$OUT/qmp97-c$k.sock" --ready "$OUT/ready97-c$k" --stream "$light" \
    --fetch "http://$ORIGIN_IP:$ORIGIN_PORT/snap-$ART_MHASH" --proxy "http://$proxy" -- \
    qemu-system-x86_64 "${QEMU_BASE[@]}" \
      -chardev socket,id=vfs,path="$OUT/vhost97-c$k.sock" \
      -serial "file:$OUT/gate97-guest-c$k.log" \
      -serial "unix:$OUT/tty97-c$k.sock,server=on,wait=off" \
      -qmp "unix:$OUT/qmp97-c$k.sock,server=on,wait=off" \
      -incoming defer -S \
    >> "$slog" 2>&1 &
  C_SRV[$k]=$!
  local t_ready=""
  for _ in $(seq 600); do
    [[ -f $OUT/ready97-c$k ]] && { t_ready=$(now_ms); break; }
    kill -0 "${C_SRV[$k]}" 2>/dev/null || {
      cat "$slog" >&2
      abort_run "memsnap serve c$k died before ready; see $slog"
    }
    sleep 0.1
  done
  [[ -n $t_ready ]] || abort_run "c$k: no ready file after 60s (see $slog)"
  eval "B1_$k=$((t_ready - TQ[$k]))"
  C_Q[$k]=$(pgrep -P "${C_SRV[$k]}" | head -1)
  echo "G97_CHILD_START c$k=$((t_ready - TQ[$k]))ms (spawn -> ready; qemu pid ${C_Q[$k]})"
}

resume_child() { # <k> <timeout-s> -> sets B2_MS; aborts on missing LIGHT_OK
  local k=$1 timeout=$2
  python3 "$QMPY" cont_go "$OUT/qmp97-c$k.sock" "$OUT/tty97-c$k.sock" "GOL $k" \
    > "$OUT/gate97-resume-c$k.log" 2>&1 || {
    cat "$OUT/gate97-resume-c$k.log" >&2
    abort_run "cont_go c$k failed"
  }
  local cont_t
  cont_t=$(sed -n 's/^CONT_T=//p' "$OUT/gate97-resume-c$k.log" | tail -1)
  wait_grep "$OUT/gate97-guest-c$k.log" G97_LIGHT_OK "$timeout" || {
    tail -30 "$OUT/gate97-guest-c$k.log" >&2 || true
    echo "--- serve log" >&2; tail -10 "$OUT/gate97-serve-c$k.log" >&2 || true
    abort_run "c$k never printed G97_LIGHT_OK"
  }
  B2_MS=$(( $(now_ms) - cont_t ))
  echo "G97_LIGHT_RESUME_MS c$k=$B2_MS (cont -> G97_LIGHT_OK)"
  wait_grep "$OUT/gate97-guest-c$k.log" G97_WORKLOAD_DONE 60 \
    || abort_run "c$k never finished its workload"
}

served_bytes() { # <k> -> last served-bytes counter from the serve log
  grep 'served pages' "$OUT/gate97-serve-c$1.log" 2>/dev/null \
    | grep -oE 'bytes=[0-9]+' | tail -1 | cut -d= -f2 || true
}
fetch_records() { # <k> -> sum of batch record counts (mid-run accounting;
  # the FETCHED-at-exit line prints only when the child dies)
  grep 'fetch batch' "$OUT/gate97-serve-c$1.log" 2>/dev/null \
    | grep -oE 'records=[0-9]+' | cut -d= -f2 | awk '{s+=$1} END {print s+0}'
}
fetch_bytes() {  # <k> -> sum of batch byte counts
  grep 'fetch batch' "$OUT/gate97-serve-c$1.log" 2>/dev/null \
    | grep -oE 'bytes=[0-9]+' | cut -d= -f2 | awk '{s+=$1} END {print s+0}'
}

# --- 6. parent boot -----------------------------------------------------------------
log "phase 1: parent daemon + guest to the cooperative boundary"
start_daemon parent "$STORE"; P_NY=$LAST_DAEMON_PID
boot_parent || abort_run "parent never reached G97_BOUNDARY_READY; $OUT/gate97-guest-parent.log"

# --- uffd environment prerequisite (before any child is booted) ---------------------
log "phase 1: uffd prerequisite probe"
uffd_probe() {
  [[ -r /dev/userfaultfd && -w /dev/userfaultfd ]] || return 1
  python3 - <<'PYEOF'
import os, fcntl, sys
try:
    fd = os.open('/dev/userfaultfd', os.O_RDWR | os.O_CLOEXEC)
    uffd = fcntl.ioctl(fd, 0xAA00, 0)  # USERFAULTFD_IOC_NEW
    os.close(uffd)
    os.close(fd)
except OSError:
    sys.exit(1)
PYEOF
}
if uffd_probe; then
  ok uffd_prereq "(/dev/userfaultfd accessible — injected USERFAULTFD_IOC_NEW will succeed)"
else
  bad uffd_prereq "(/dev/userfaultfd not accessible; run: sudo chmod 0666 /dev/userfaultfd — or set vm.unprivileged_userfaultfd=1)"
  abort_run "uffd prerequisite missing"
fi

# --- capture ------------------------------------------------------------------------
log "phase 1: QMP stop -> migrate file: -> completed -> cont (+GO 0)"
cap_out=$(python3 "$QMPY" capture "$OUT/qmp97-parent.sock" "file:$VMSTATE" "$OUT/tty97-parent.sock" "GO 0" 120) || cap_rc=1
cap_rc=${cap_rc:-0}
echo "$cap_out" | sed 's/^/G97_CAPTURE /'
MIG_ST=$(echo "$cap_out" | sed -n 's/^MIGRATE_STATUS=//p')
if [[ $cap_rc != 0 || $MIG_ST != completed ]]; then
  tail -30 "$OUT/gate97-nydusd-parent.log" >&2 || true
  abort_run "parent migrate failed (rc=$cap_rc status=$MIG_ST)"
fi
CAPTURE_MS=$(( $(echo "$cap_out" | sed -n 's/^END_T=//p') - $(echo "$cap_out" | sed -n 's/^STOP_T=//p') ))
SNAP_BYTES=$(stat -c %s "$VMSTATE" 2>/dev/null || echo 0)
[[ $SNAP_BYTES -gt 0 ]] || abort_run "snapshot file $VMSTATE empty after completed migrate"
echo "G97_CAPTURE_MS=$CAPTURE_MS"
echo "G97_SNAPSHOT_BYTES=$SNAP_BYTES"

# --- split + export artifact + page-less stream (all into the served store dir) ------
t0=$(now_ms)
MHASH=$("$memsnap" split "$VMSTATE" "$STORE") || abort_run "memsnap split failed (rc=$?)"
SPLIT_MS=$(( $(now_ms) - t0 ))
MPACK_PRE=$(stat -c %s "$STORE/mem.pack" 2>/dev/null || echo 0)
echo "G97_SPLIT_MS=$SPLIT_MS"
echo "G97_SPLIT_MANIFEST=$MHASH"
# Manifest v4 contract: the artifact carries its OWN manifest hash
# (ART_MHASH == MHASH for the v1/v2 pass-through; a v4 source resolves to
# a dense v3 artifact under a new hash). Artifact filename / fetch URLs /
# adoption use ART_MHASH; the light stream is a source join and keeps the
# source hash in its name.
t0=$(now_ms)
EXP_OUT=$("$memsnap" export "$MHASH" "$STORE" "$STORE/snap-export.tmp") || abort_run "memsnap export failed (rc=$?)"
ART_MHASH=$(echo "$EXP_OUT" | sed -n 's/^EXPORTED bytes=[0-9]* artifact_mhash=//p')
[[ -n $ART_MHASH ]] || abort_run "memsnap export printed no artifact_mhash: $EXP_OUT"
mv "$STORE/snap-export.tmp" "$STORE/snap-$ART_MHASH"
EXPORT_MS=$(( $(now_ms) - t0 ))
ART_BYTES=$(stat -c %s "$STORE/snap-$ART_MHASH" 2>/dev/null || echo 0)
"$memsnap" join --light mem "$MHASH" "$STORE" "$STORE/light-$MHASH" \
  || abort_run "memsnap join --light failed (rc=$?)"
LIGHT_BYTES=$(stat -c %s "$STORE/light-$MHASH" 2>/dev/null || echo 0)
# nydusd runs under umask 077; the nginx origin's workers (uid 101) must
# traverse+read (gate9.5 run-7 finding)
chmod o+rX "$STORE"; chmod o+r "$STORE/snap-$ART_MHASH" "$STORE/light-$MHASH"
echo "G97_EXPORT_MS=$EXPORT_MS artifact=${ART_BYTES}B light=${LIGHT_BYTES}B source_mhash=$MHASH artifact_mhash=$ART_MHASH"

if [[ $SPLIT_MS -le 2000 && $ART_BYTES -gt 0 && $LIGHT_BYTES -gt 0 ]]; then
  ok split_export "(M1: split ${SPLIT_MS}ms <= 2000ms; artifact ${ART_BYTES}B + light stream ${LIGHT_BYTES}B exported in ${EXPORT_MS}ms)"
else
  bad split_export "(split ${SPLIT_MS}ms / artifact ${ART_BYTES}B / light ${LIGHT_BYTES}B)"
fi

# --- the origin serves the parent store from the fetch network -----------------
origin_start

# --- 7. COLD arm: target A store EMPTY, peer A proxy — fetch-on-fault ---------
log "phase 2: cold arm — child A1 on an empty target store through peer A's proxy"
start_daemon c1 "$OUT/store97-c1" "$STORE"; C_NY[1]=$LAST_DAEMON_PID
O0=$(origin_snap_lines)
T0=$(now_ms)
curl -sf --max-time 60 -x "http://$PROXY_A" -o "$LIGHT_A" \
  "http://$ORIGIN_IP:$ORIGIN_PORT/light-$MHASH" \
  || abort_run "light stream fetch via peer A failed"
echo "G97_LIGHT_STREAM_FETCHED bytes=$(stat -c %s "$LIGHT_A") (plain forward, once per target)"
start_fetch_child 1 "$TARGET_A" "$LIGHT_A" "$PROXY_A"
COLD_B1=$(( $(now_ms) - T0 ))
echo "G97_COLD_START_MS=$COLD_B1 (light curl + pre-warm + spawn + inject + load + clawback)"
resume_child 1 60
COLD_B2=$B2_MS
COLD_FR=$(fetch_records 1)
COLD_FB=$(fetch_bytes 1)
COLD_SERVED=$(served_bytes 1); COLD_SERVED=${COLD_SERVED:-0}
O1=$(origin_snap_lines)
COLD_ORIG=$((O1 - O0))
echo "G97_COLD_FETCH records=$COLD_FR bytes=$COLD_FB served=${COLD_SERVED}B origin_snap_requests=$COLD_ORIG"
sleep 1   # quiesce before the failure-free measurements settle

# --- 8. WARM arm: same target A store, child A2 — zero fetches ---------------
log "phase 3: warm arm — kill A1, re-serve the same manifest on the same target store"
kill_pid "${C_Q[1]:-}"; C_Q[1]=""
kill_pid "${C_SRV[1]:-}"; C_SRV[1]=""
kill_pid "${C_NY[1]:-}"; C_NY[1]=""
start_daemon c2 "$OUT/store97-c2" "$STORE"; C_NY[2]=$LAST_DAEMON_PID
T0=$(now_ms)
start_fetch_child 2 "$TARGET_A" "$LIGHT_A" "$PROXY_A"
WARM_B1=$(( $(now_ms) - T0 ))
resume_child 2 10
WARM_B2=$B2_MS
WARM_BATCHES=$(grep -c 'fetch batch' "$OUT/gate97-serve-c2.log" 2>/dev/null || true)
WARM_FR=$(fetch_records 2)
WARM_PRE=$(grep 'pre-warm' "$OUT/gate97-serve-c2.log" 2>/dev/null | head -1 || true)
echo "G97_WARM start=${WARM_B1}ms resume=${WARM_B2}ms batches=$WARM_BATCHES records=$WARM_FR pre-warm=[$WARM_PRE]"

# --- 9. CROSS-PEER arm: fresh target B store, peer B proxy ----------------------
# The 12 s wait covers the scheduler's announce window (announceInterval:
# 10s — gate9.5's recorded run-2 finding).
log "phase 4: cross-peer arm — child B1 on a fresh store through peer B's proxy"
sleep 12
start_daemon c3 "$OUT/store97-c3" "$STORE"; C_NY[3]=$LAST_DAEMON_PID
curl -sf --max-time 60 -x "http://$PROXY_B" -o "$LIGHT_B" \
  "http://$ORIGIN_IP:$ORIGIN_PORT/light-$MHASH" \
  || abort_run "light stream fetch via peer B failed"
start_fetch_child 3 "$TARGET_B" "$LIGHT_B" "$PROXY_B"
XP_B1=$(( $(now_ms) - TQ[3] ))
resume_child 3 60
XP_B2=$B2_MS
O2=$(origin_snap_lines)
XP_ORIG=$((O2 - O1))
XP_FR=$(fetch_records 3)
XP_FB=$(fetch_bytes 3)
echo "G97_XPEER_FETCH records=$XP_FR bytes=$XP_FB origin_snap_requests=$XP_ORIG (start=${XP_B1}ms resume=${XP_B2}ms)"
sleep 1

# --- check 1: parent_snapshot --------------------------------------------------------
p_vfail=$(grep G97_VERIFY_FAIL "$OUT/gate97-guest-parent.log" 2>/dev/null || true)
if [[ -z $p_vfail && $MIG_ST = completed && $SNAP_BYTES -gt 0 ]]; then
  ok parent_snapshot "(migrate completed in ${CAPTURE_MS}ms; snapshot ${SNAP_BYTES}B; parent cont'ed and verified)"
else
  bad parent_snapshot "(status=$MIG_ST snap=${SNAP_BYTES}B ${p_vfail:-parent markers missing})"
fi

# --- check 4: cold_serve_start (B1') ---------------------------------------------------
if [[ ${COLD_B1:-999999} -le 60000 ]]; then
  ok cold_serve_start "(B1': light-stream GET + pre-warm + spawn + inject + load + clawback ${COLD_B1}ms <= 60000ms through the fabric)"
else
  bad cold_serve_start "(B1': ${COLD_B1}ms > 60000ms)"
fi

# --- check 5: cold_child_resume (B2' + served-content fidelity) ------------------------
p_psha=$(sed -n 's/^G97_PREFIX_SHA=//p' "$OUT/gate97-guest-parent.log" | head -1 | tr -d '\r')
c1_psha=$(grep 'G97_LIGHT_OK sha=' "$OUT/gate97-guest-c1.log" 2>/dev/null | head -1 | tr -d '\r')
c1_psha=${c1_psha#G97_LIGHT_OK sha=}
b5_ok=1; b5_why=""
[[ ${COLD_B2:-999999} -le 60000 ]] || { b5_ok=0; b5_why="B2'=${COLD_B2}ms > 60000ms"; }
[[ -n $p_psha && $c1_psha = "$p_psha" ]] || { b5_ok=0; b5_why="$b5_why prefix sha mismatch (parent=${p_psha:0:12}… c1=${c1_psha:0:12}…)"; }
grep -q G97_LIGHT_FAIL "$OUT/gate97-guest-c1.log" 2>/dev/null && { b5_ok=0; b5_why="$b5_why G97_LIGHT_FAIL"; }
if [[ $b5_ok = 1 ]]; then
  ok cold_child_resume "(B2': cont -> G97_LIGHT_OK ${COLD_B2}ms <= 60000ms; the 1 MiB marker prefix sha256 == parent's ${p_psha:0:12}… — served pages fetched on fault, content-verified)"
else
  bad cold_child_resume "($b5_why)"
fi

# --- check 6: cold_fetch_economy ---------------------------------------------------------
fe_ok=1; fe_why=""
[[ ${COLD_FR:-0} -gt 0 ]] || { fe_ok=0; fe_why="fetched records ${COLD_FR} == 0 (nothing came over the fabric?!)"; }
[[ ${COLD_FB:-0} -gt 0 && ${COLD_FB:-0} -le 67108864 ]] || { fe_ok=0; fe_why="$fe_why fetched bytes ${COLD_FB} outside 0..64MiB (image ~170MB)"; }
[[ ${COLD_ORIG:-999} -le 24 ]] || { fe_ok=0; fe_why="$fe_why origin /snap- requests ${COLD_ORIG} > 24 (whole artifact is 41 pieces — laziness claim broken)"; }
if [[ $fe_ok = 1 ]]; then
  ok cold_fetch_economy "(fault-driven fetch: ${COLD_FR} records / ${COLD_FB}B adopted (served ${COLD_SERVED}B); origin saw ${COLD_ORIG} /snap- requests <= 24 — the guest ran on a fraction of the image, pieces pulled on demand only)"
else
  bad cold_fetch_economy "($fe_why)"
fi

# --- check 7: warm_serve_adoption ----------------------------------------------------
# Guest page touches are not bit-exact deterministic (timer-dependent kernel
# allocations differ per boot — run 3: A2 touched 10 records A1 never did,
# in one adjacent cluster; the other 7,104 were local). The adoption claim
# is working-set warmth: warm fetches <= 5% of cold, pre-warm all-present.
# Bar re-budgeted 2% -> 5% 2026-08-16 with gate9e's identical check (the
# flake samples were gate9e's: 0.89/2.00/2.02/2.19%, alternating arms; a
# broken adoption fetches ~100%, so 5% loses no discrimination). Same
# mechanism here; no flake measured on this harness — preventive, owner-
# stamped with the gate9e re-budget.
c2_psha=$(grep 'G97_LIGHT_OK sha=' "$OUT/gate97-guest-c2.log" 2>/dev/null | head -1 | tr -d '\r')
c2_psha=${c2_psha#G97_LIGHT_OK sha=}
w_ok=1; w_why=""
[[ ${WARM_FR:-999999} -le $(( ${COLD_FR:-1} / 20 + 1 )) ]] || { w_ok=0; w_why="warm serve fetched ${WARM_FR} records > 5% of cold's ${COLD_FR} (adoption broken?)"; }
[[ ${WARM_B2:-99999} -le 10000 ]] || { w_ok=0; w_why="$w_why warm resume ${WARM_B2}ms > 10000ms"; }
[[ -n $p_psha && $c2_psha = "$p_psha" ]] || { w_ok=0; w_why="$w_why c2 prefix sha mismatch"; }
if [[ $w_ok = 1 ]]; then
  ok warm_serve_adoption "(A2 on the A1-warmed store: ${WARM_FR} records fetched vs cold's ${COLD_FR} (<= 5% — re-budgeted from 2% 2026-08-16; the target store warmed exactly with A1's working set; the trickle is guest nondeterminism, recorded in the spec), pre-warm all-present, cont -> LIGHT_OK ${WARM_B2}ms <= 10000ms)"
else
  bad warm_serve_adoption "($w_why)"
fi

# --- check 8: cross_peer_back_to_source_finding -------------------------------------------
# dfdaemon v1.4.5 (client task.rs, download()): a ranged GET with
# range.length <= MIN_PIECE_LENGTH (4 MiB) skips the scheduler and
# downloads from source directly ("peer downloads the range task from
# source directly, skipping the scheduler"). 129 KiB fault batches are
# always sub-piece, so a second host's serve goes back-to-source per piece
# (run 3: 22/22 origin requests). The check pins both halves: correct +
# pieces-bounded (<= 24) AND genuinely back-to-source (> 2 — if a future
# dfdaemon engages P2P for small ranges, this flags it).
c3_psha=$(grep 'G97_LIGHT_OK sha=' "$OUT/gate97-guest-c3.log" 2>/dev/null | head -1 | tr -d '\r')
c3_psha=${c3_psha#G97_LIGHT_OK sha=}
xp_ok=1; xp_why=""
[[ ${XP_ORIG:-999} -le 24 && ${XP_ORIG:-0} -gt 2 ]] || { xp_ok=0; xp_why="origin /snap- delta ${XP_ORIG} outside 3..24"; }
[[ -n $p_psha && $c3_psha = "$p_psha" ]] || { xp_ok=0; xp_why="$xp_why c3 prefix sha mismatch"; }
grep -q G97_LIGHT_FAIL "$OUT/gate97-guest-c3.log" 2>/dev/null && { xp_ok=0; xp_why="$xp_why G97_LIGHT_FAIL"; }
if [[ $xp_ok = 1 ]]; then
  ok cross_peer_back_to_source_finding "(B1 on a fresh store via peer B: correct + pieces-bounded (${XP_ORIG} /snap- requests <= 24 for ${XP_FR} records / ${XP_FB}B, LIGHT_OK ${XP_B2}ms) AND > 2 — sub-piece ranges skip the scheduler by design (dfdaemon v1.4.5 task.rs), P2P for fault-granular fetch is recorded future work)"
else
  bad cross_peer_back_to_source_finding "($xp_why)"
fi

# --- check 9: fork_fs_memory_consistency ------------------------------------------------
cons_ok=1; cons_why=""
for t in parent c1 c2 c3; do
  g=$OUT/gate97-guest-$t.log
  grep -q G97_VERIFY_OK "$g" 2>/dev/null || { cons_ok=0; cons_why="$cons_why $t:no-VERIFY_OK"; }
  grep -q G97_VERIFY_FAIL "$g" 2>/dev/null && { cons_ok=0; cons_why="$cons_why $t:VERIFY_FAIL"; }
done
if [[ $cons_ok = 1 ]]; then
  ok fork_fs_memory_consistency "(parent + A1 + A2 + B1: held-fd == fresh-open == in-RAM \$EXPECT ('$FORK_STR') — FS layer unaffected by fault-driven RAM fetch)"
else
  bad fork_fs_memory_consistency "($cons_why )"
fi

# --- check 10: parent_unaffected --------------------------------------------------------------
pu_ok=1; pu_why=""
grep -q G97_VERIFY_OK "$OUT/gate97-guest-parent.log" 2>/dev/null || { pu_ok=0; pu_why="no VERIFY_OK"; }
grep -q G97_LIGHT_OK "$OUT/gate97-guest-parent.log" 2>/dev/null || { pu_ok=0; pu_why="$pu_why no LIGHT_OK"; }
grep -q G97_WORKLOAD_DONE "$OUT/gate97-guest-parent.log" 2>/dev/null || { pu_ok=0; pu_why="$pu_why no WORKLOAD_DONE"; }
MPACK_POST=$(stat -c %s "$STORE/mem.pack" 2>/dev/null || echo 0)
[[ $MPACK_POST = "$MPACK_PRE" ]] || { pu_ok=0; pu_why="$pu_why parent mem.pack grew across remote serving ($MPACK_PRE -> $MPACK_POST)"; }
if [[ $pu_ok = 1 ]]; then
  ok parent_unaffected "(parent verified + light + workload; parent store's mem.pack frozen at ${MPACK_PRE}B since split — remote serves write to target stores only)"
else
  bad parent_unaffected "($pu_why)"
fi

# --- check 12: fetch_failure_bounded (proxy kill under B1's late touch) ---------------------
log "phase 5: stop peer B's dfdaemon; B1's late touch must retry, then the serve dies loud and the guest STALLS"
docker stop -t 2 gate97-peer-b >/dev/null 2>&1 || true
python3 - "$OUT/tty97-c3.sock" <<'PYEOF' || true
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(sys.argv[1])
s.sendall(b'GO2 3\n')
s.close()
PYEOF
ff_ok=1; ff_why=""
if wait_grep "$OUT/gate97-serve-c3.log" 'serve loop failed' 25; then
  :
else
  ff_ok=0; ff_why="no 'serve loop failed' within 25s of the proxy kill (retry budget ~5.3s/batch)"
fi
late3=$(grep -c G97_LATE_DONE "$OUT/gate97-guest-c3.log" 2>/dev/null || true)
[[ $late3 = 0 ]] || { ff_ok=0; ff_why="$ff_why G97_LATE_DONE printed with a dead fabric (fabricated pages?!)"; }
qemu3_alive=0
[[ -n ${C_Q[3]:-} ]] && kill -0 "${C_Q[3]}" 2>/dev/null && qemu3_alive=1
[[ $qemu3_alive = 1 ]] || { ff_ok=0; ff_why="$ff_why B1 QEMU died instead of stalling"; }
if [[ $ff_ok = 1 ]]; then
  ok fetch_failure_bounded "(peer B proxy stopped mid-run: fetch retried (250ms/1s/4s), then the serve failed loud and B1's vCPU stalled on the dead uffd queue — an operational stall, never fabricated page content)"
else
  bad fetch_failure_bounded "($ff_why)"
fi

# --- check 11: serve_death_stalls (kill -9 A2's serve) -----------------------------------------
log "phase 6: kill -9 A2's memsnap serve; A2's late touch must stall, never fabricate"
kill -9 "${C_SRV[2]}" 2>/dev/null || true
wait "${C_SRV[2]}" 2>/dev/null || true
C_SRV[2]=""
python3 - "$OUT/tty97-c2.sock" <<'PYEOF' || true
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(10)
s.connect(sys.argv[1])
s.sendall(b'GO2 2\n')
s.close()
PYEOF
sleep 3
late2=$(grep -c G97_LATE_DONE "$OUT/gate97-guest-c2.log" 2>/dev/null || true)
qemu2_alive=0
[[ -n ${C_Q[2]:-} ]] && kill -0 "${C_Q[2]}" 2>/dev/null && qemu2_alive=1
sd_ok=1; sd_why=""
[[ $late2 = 0 ]] || { sd_ok=0; sd_why="G97_LATE_DONE printed with a dead serve (fabricated pages?!)"; }
[[ $qemu2_alive = 1 ]] || { sd_ok=0; sd_why="$sd_why A2 QEMU died instead of stalling"; }
if [[ $sd_ok = 1 ]]; then
  ok serve_death_stalls "(serve kill -9 -> A2's next cold fault blocks its vCPU on the dead uffd queue — an operational stall, never fabricated page content)"
else
  bad serve_death_stalls "($sd_why)"
fi

# --- teardown + leftover verification -----------------------------------------------------------
log "stopping guests, daemons, and serve processes"
for k in 1 2 3; do
  kill_pid "${C_Q[$k]:-}"; C_Q[$k]=""
  kill_pid "${C_SRV[$k]:-}"; C_SRV[$k]=""
  kill_pid "${C_NY[$k]:-}"; C_NY[$k]=""
done
kill_pid "$P_Q"; P_Q=""
kill_pid "$P_NY"; P_NY=""
sleep 0.5
leftover=$(pgrep -af 'nydusd-gate97-|vhost97-|api97-|qmp97-|tty97-|memsnap serve .*target97-' || true)
if [[ -n $leftover ]]; then
  echo "G97_LEFTOVER processes after teardown:" >&2
  echo "$leftover" >&2
  pkill -9 -f 'nydusd-gate97-|vhost97-|api97-|qmp97-|tty97-|memsnap serve .*target97-' 2>/dev/null || true
  bad leftover_processes "($leftover)"
else
  echo "G97_LEFTOVER none"
  ok leftover_processes "(none)"
fi

summary
