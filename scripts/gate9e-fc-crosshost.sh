#!/usr/bin/env bash
# Gate 9e: Firecracker cross-host serve — fault-driven memory fetch for
# Firecracker children through the Dragonfly fabric (spec:
# docs/superpowers/specs/2026-08-02-agentvfs-phase9e-fc-cross-host-design.md).
# The 9.7 composition re-spelled on the second VMM: a Firecracker child on a
# fresh "remote host" (empty memory store + its own dfdaemon proxy) resumes
# from the snapshot BEFORE its RAM has arrived anywhere on that host —
# `memsnap serve --firecracker --fetch` pre-warms manifest+tail through the
# proxy, then every local chunk miss (guest fault OR backend DMA fault —
# one serve loop, one fetch path) fetches the coalesced missing run from
# the origin's immutable export artifact, verifies frame+checksum+re-hash,
# adopts it into the target store, and serves it. The fs side travels as
# today (Gate 8's bundle: parent pack copy + bootstrap in the pause
# window); only the memory half is fault-driven.
#
#   Topology: parent nydusd on $OUT/store-parent + parent Firecracker guest
#   (512 MiB, 9c/9d's per-instance dirs + relative vhost.sock) booted to a
#   cooperative boundary with 9c C4's memory↔filesystem battery (held-fd ==
#   fresh-open == in-RAM $EXPECT) + a 32 MiB in-RAM marker (prefix sha and
#   a late-window sha are the served-content oracles). Memory origin:
#   gate9e-origin (nginx, sendfile) serves the parent store dir (the export
#   artifact snap-<manifest>) on the fetch network. Fabric (owned by this
#   script): network gate9e-dfnet (172.33.10.0/24), gate9e-scheduler
#   (172.33.10.2), gate9e-peer-a (172.33.10.11, host proxy 127.0.0.1:4411),
#   gate9e-peer-b (172.33.10.12, host proxy 127.0.0.1:4412), gate9e-origin
#   (172.33.10.10). dfdaemon proxy rule '/snap-' routes artifact GETs via
#   P2P with prefetch: false (lazy pieces). Hosts are simulated (one
#   machine, docker network): byte counts topology-faithful, latencies
#   loopback-stamped.
#
#   Arms:
#     COLD   child c1 on a fresh "host A" (empty mem store, peer A proxy):
#            lazy restore through the fabric; fetched-bytes bounded; resume
#            budget; memory↔filesystem consistency + branch isolation
#            (ported from Gate 9c C4).
#     WARM   child c2 on c1's store: re-serve fetches <= 5% of cold (9.7's
#            F3 finding: guest page touches are not bit-exact deterministic;
#            bar re-budgeted 2% -> 5% 2026-08-16 — see the check comment).
#     XPEER  child c3 on a fresh "host B" (empty mem store, peer B proxy,
#            after the 12 s scheduler-announce window): correct +
#            pieces-bounded AND measurably back-to-source (dfdaemon v1.4.5
#            skips the scheduler for range.length <= MIN_PIECE_LENGTH —
#            the 9.7 recorded finding, asserted honestly).
#     F1     peer-proxy kill under c3's late touch: bounded retry
#            (250ms/1s/4s) then LOUD serve death (non-zero exit); guest
#            stalls (Firecracker holds the uffd); never fabricated.
#     F2     serve kill -9 under c2's late touch: stall, VMM alive (9d F2's
#            shape).
#     F3     torn artifact (every chunk record's payload flipped, prefix
#            intact): c4's first fetch-on-miss dies loud on verification;
#            no VERIFY_OK; VMM alive.
#   Regression block: scripts/gate9d-fc-memcow.sh (43/43),
#     scripts/gate9c-firecracker.sh (44/44), cargo test -p agentvfs
#     (>=750 minimum — the last exact pin was 750; the actual count is logged),
#     clippy --workspace --locked -- -D warnings, Firecracker vmm unit
#     tests (fs / vhost_user / transport / persist scopes).
#
# Methodology (house convention): budgets frozen in this header BEFORE the
# counted runs from the harness's own warmup evidence; misses and
# miscalibrations stamped with component evidence, not retconned.
#
# Frozen budgets (recorded BEFORE the counted runs):
#   split <= 2000 ms (9a M1 / 9d D1 anchor for the same page count).
#   COLD resume (FC start -> G9E_MARKER_OK) <= COLD_RESUME_BUDGET_MS.
#   COLD fetched bytes: 0 < x <= COLD_FETCH_BYTES_BUDGET and < artifact.
#   COLD origin /snap- requests <= COLD_ORIG_REQ_BUDGET (piece-granular
#     laziness: the fabric caches 4 MiB pieces, so origin sees ~piece
#     requests, not ~batch requests).
#   WARM fetched records <= 5% of cold's (re-budgeted from 2% 2026-08-16).
#   XPEER origin /snap- delta in 3..COLD_ORIG_REQ_BUDGET (bounded AND
#     back-to-source).
#
# COLD_RESUME_BUDGET_MS=15000  COLD_FETCH_BYTES_BUDGET=67108864  COLD_ORIG_REQ_BUDGET=48
#
# Recorded budget stamp (Phase 8.5/9d convention): the three budgets above
# were frozen BEFORE the counted runs from the harness's own discarded
# warmup run (2026-08-02, one bring-up run, 12/12 arm checks green):
#   COLD resume (FC start -> G9E_MARKER_OK): warmup 6747 ms (xpeer arm
#     6909 ms; warm arm 397 ms). Budget 15000 ms (~2.2x the warmup max —
#     the cold resume pays network round trips per fault window,
#     loopback-stamped; the claim is bytes and correctness, not speed).
#   COLD fetched bytes: warmup 27,421,396 B / 6,646 records of the
#     127,362,570 B artifact (~21.5%; xpeer 27,425,522 B / 6,647).
#     Budget 64 MiB (~2.4x warmup, still ~half the artifact and ~1/8 of
#     the 512 MiB raw mem file).
#   COLD origin /snap- requests: warmup 25 (xpeer 25 — piece-granular:
#     the dfdaemon's 4 MiB piece cache serves the ~208 coalesced 129 KiB
#     batch GETs). Budget 48: a broken piece cache jumps to ~batch count
#     (~200+); the whole-artifact ceiling is ~31 pieces + prefix probes.
#   Split: warmup 949 ms (budget 2000 ms anchor kept).
# Idempotent: everything lives under $OUT (/tmp/p9e-gate), recreated per
# run; stale gate9e processes are swept at start (pattern matches only
# daemon/VMM command lines carrying $OUT .sock paths — never launcher
# shells). GATE9E_REGRESS=0 skips the regression block (warmup/tuning only;
# the counted runs always run it). Prints GATE9E_PASS/GATE9E_FAIL per check
# + a summary line; exit 0 only when every check passes.
set -euo pipefail

ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
OUT=${OUT:-/tmp/p9e-gate}
P0=${P0:-/tmp/p0}
WORK=$P0/workbench
KVER=$(uname -r)
TARGET_ROOT=${CARGO_TARGET_DIR:-$ROOT/target}

FC_DIR=$ROOT/thirdparty/firecracker
if [[ -n ${FC_BIN:-} ]]; then
  FC=$FC_BIN
elif [[ -n ${CARGO_TARGET_DIR:-} ]]; then
  FC=$TARGET_ROOT/debug/firecracker
else
  FC=$FC_DIR/build/cargo_target/debug/firecracker
fi

# --- frozen budgets (header block — do not retcon; stamp misses) ---------------
SPLIT_BUDGET_MS=2000
COLD_RESUME_BUDGET_MS=15000      # frozen from warmup (6747ms cold / 6909ms xpeer) — stamp in header
COLD_FETCH_BYTES_BUDGET=67108864 # 64 MiB; frozen from warmup (27,421,396B vs the 127,362,570B artifact)
COLD_ORIG_REQ_BUDGET=48          # frozen from warmup (25; piece-granular, ~208 batch GETs served)
RAW_MEM_BYTES=536870912
MARKER_BYTES=33554432   # 32 MiB in-RAM marker (the fetch oracle)
FORK_STR='FORK-BOUNDARY-G9E-5b2c91f7'
REGRESS=${GATE9E_REGRESS:-1}

# --- fetch fabric (owned by this script; distinct from gate8's/95's/97's) ---
INFRA=$OUT/infra
DFNET=gate9e-dfnet
SUBNET=172.33.10.0/24
SCHED_IP=172.33.10.2
ORIGIN_IP=172.33.10.10
PEERA_IP=172.33.10.11
PEERB_IP=172.33.10.12
PROXY_A=127.0.0.1:4411
PROXY_B=127.0.0.1:4412
ORIGIN_PORT=8000
SCHED_IMAGE=dragonflyoss/scheduler:v2.5.1
CLIENT_IMAGE=dragonflyoss/client:v1.4.5
ORIGIN_IMAGE=nginx:1.27-alpine

log() { printf '\n=== %s\n' "$*" >&2; }
now_ms() { echo $(( $(date +%s%N) / 1000000 )); }

# kill_pid <pid>: SIGTERM, wait up to 3 s, escalate to SIGKILL (gate5 idiom).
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

PIDS=()
FDS=()
cleanup() {
  for p in "${PIDS[@]:-}"; do kill_pid "$p"; done
  PIDS=()
  for fd in "${FDS[@]:-}"; do eval "exec $fd>&-" 2>/dev/null || true; done
  FDS=()
  for c in gate9e-scheduler gate9e-peer-a gate9e-peer-b gate9e-origin; do
    docker rm -f "$c" >/dev/null 2>&1 || true
  done
}
trap cleanup EXIT

# --- pass/fail machinery -------------------------------------------------------
pass=0; fail=0; seen=""
CHECKS="parent_snapshot split_export cold_restore cold_backend_stream cold_fetch_economy cold_resume_budget memory_fs_consistency branch_isolation warm_serve_adoption cross_peer_back_to_source parent_unaffected f1_proxy_kill_bounded f2_serve_kill_stall f3_torn_artifact leftover_processes r1_gate9d r2_gate9c r3_cargo_test r4_clippy r5_fc_unit_tests"
[[ $REGRESS = 1 ]] || CHECKS="parent_snapshot split_export cold_restore cold_backend_stream cold_fetch_economy cold_resume_budget memory_fs_consistency branch_isolation warm_serve_adoption cross_peer_back_to_source parent_unaffected f1_proxy_kill_bounded f2_serve_kill_stall f3_torn_artifact leftover_processes"
ok()  { pass=$((pass+1)); seen="$seen $1"; echo "GATE9E_PASS $1${2:+ $2}"; }
bad() { fail=$((fail+1)); seen="$seen $1"; echo "GATE9E_FAIL $1${2:+ $2}"; }

# metrics (filled as phases run; the summary prints them either way)
SPLIT_MS="?"; ART_BYTES="?"; COLD_MS="?"; COLD_FR="?"; COLD_FB="?"; COLD_ORIG="?"
WARM_FR="?"; XP_ORIG="?"; XP_FR="?"; XP_FB="?"

summary() {
  echo
  echo "artifacts: $OUT (guest/fc/nydusd/serve logs per arm, stores, snapshot, bundle, infra)"
  if [[ $fail = 0 && $pass -gt 0 ]]; then
    echo "GATE9E_PASS ($pass checks; split=${SPLIT_MS}ms artifact=${ART_BYTES}B; cold resume=${COLD_MS}ms fetched=${COLD_FR}rec/${COLD_FB}B origin=${COLD_ORIG}; warm=${WARM_FR}rec; xpeer origin=${XP_ORIG})"
    return 0
  fi
  echo "GATE9E_FAIL ($pass passed, $fail failed; split=${SPLIT_MS}ms; cold resume=${COLD_MS}ms fetched=${COLD_FR}rec/${COLD_FB}B origin=${COLD_ORIG}; warm=${WARM_FR}rec; xpeer origin=${XP_ORIG})"
  return 1
}

abort_run() { # catastrophic phase failure: every unreported check fails
  echo "GATE9E_ABORT: $*" >&2
  for c in $CHECKS; do
    case " $seen " in *" $c "*) ;; *) bad "$c" "(not reached: $*)" ;; esac
  done
  summary
  exit 1
}

# --- small helpers ---------------------------------------------------------------
wait_grep() { # <file> <pattern> <timeout-s> -> rc 0 when the pattern appears
  local f=$1 pat=$2 t=$3
  for _ in $(seq $((t * 10))); do
    grep -q "$pat" "$f" 2>/dev/null && return 0
    sleep 0.1
  done
  return 1
}

# nydusd apisock client (gate5 idiom)
api() { # api <sock> <METHOD> <path> [body] -> "body\nhttp_code" on stdout
  local sock=$1 method=$2 path=$3 body=${4:-}
  local args=( -s --max-time 30 --unix-socket "$sock" -X "$method" -w $'\n%{http_code}' )
  [[ -n $body ]] && args+=( -H 'Content-Type: application/json' -d "$body" )
  curl "${args[@]}" "http://localhost$path"
}

RESP_CODE=""; RESP_BODY=""
api_call() { # api_call <sock> <METHOD> <path> [body]; sets RESP_CODE/RESP_BODY
  local out
  out=$(api "$@") || out=$'\n000'
  RESP_CODE=${out##*$'\n'}
  RESP_BODY=${out%$'\n'*}
}

jget() { # jget <json> <field> -> scalar field or empty
  python3 -c 'import sys, json
try:
    d = json.loads(sys.argv[1])
except Exception:
    print(""); sys.exit()
v = d.get(sys.argv[2])
print("" if v is None else v)' "$1" "$2" 2>/dev/null || true
}

# Firecracker API client: fc_call <sock> <METHOD> <path> [body]; sets
# FC_CODE/FC_BODY. Never fails the script — callers assert on FC_CODE.
FC_CODE=""; FC_BODY=""
fc_call() {
  local sock=$1 method=$2 path=$3 body=${4:-} out
  local args=( -sS --max-time 60 --unix-socket "$sock" -X "$method"
               -H 'Content-Type: application/json' )
  [[ -n $body ]] && args+=( --data-raw "$body" )
  out=$(curl "${args[@]}" -w $'\n%{http_code}' "http://localhost$path" 2>&1) || out=$'\n000'
  FC_CODE=${out##*$'\n'}
  FC_BODY=${out%$'\n'*}
}

fc_must() { # fc_call + abort the run on non-2xx
  local sock=$1 method=$2 path=$3 body=${4:-}
  fc_call "$sock" "$method" "$path" "$body"
  if [[ $FC_CODE != 2* ]]; then
    abort_run "fc_api $method $path -> HTTP $FC_CODE: $FC_BODY"
  fi
}

# =================================================================================
# 0. builds + fixtures + uffd prerequisite
# =================================================================================
log "building memsnap + store_dump + vendored nydusd"
cargo build -p agentvfs --bin memsnap --bin store_dump --manifest-path "$ROOT/Cargo.toml" >&2
cargo build -p nydusd --manifest-path "$ROOT/Cargo.toml" >&2
memsnap=$TARGET_ROOT/debug/memsnap
store_dump=$TARGET_ROOT/debug/store_dump
nydusd=$TARGET_ROOT/debug/nydusd

# The serve and the nydusd marked block both go through /dev/userfaultfd
# (vm.unprivileged_userfaultfd=0 here; 9b's gates chmod 0666'd the node).
if [[ ! -r /dev/userfaultfd || ! -w /dev/userfaultfd ]]; then
  echo "/dev/userfaultfd not accessible; run: sudo chmod 0666 /dev/userfaultfd" >&2
  exit 1
fi

# The host lacks the libseccomp.so dev symlink; link against a shim inside the
# firecracker tree (ignored build/ dir) via LIBRARY_PATH (smoke convention).
if [[ ! -e $FC_DIR/build/seccomp-shim/libseccomp.so ]]; then
  mkdir -p "$FC_DIR/build/seccomp-shim"
  ln -s /lib/x86_64-linux-gnu/libseccomp.so.2 "$FC_DIR/build/seccomp-shim/libseccomp.so"
fi
if [[ -z ${FC_BIN:-} ]]; then
  log "building firecracker (subshell cd: the tree's .cargo/config.toml redirects target-dir)"
  ( cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" \
      cargo build >&2 )
fi
[[ -x $FC ]] || { echo "missing executable firecracker binary $FC" >&2; exit 1; }

# build the workbench fixture INTO $P0 (the builder's OUT default is /tmp/p0;
# an ambient OUT from this gate would misplace it)
OUT="$P0" "$ROOT/scripts/build-workbench-fixture.sh" >&2

for f in "$P0/vmlinuz" "$P0/boot-workbench.rafs" "$WORK/bench.tar" \
         "$P0/irfs2/bin/busybox" "$P0/irfs2/lib/modules/virtiofs.ko"; do
  [[ -e $f ]] || { echo "missing fixture $f — run scripts/gate2-readpath.sh first" >&2; exit 1; }
done
[[ -n $(ls -A "$P0/blobs" 2>/dev/null) ]] || { echo "$P0/blobs is empty" >&2; exit 1; }

docker info >/dev/null 2>&1 \
  || { echo "docker unusable (gate 9e owns dockerized infra: scheduler, 2 dfdaemon peers, origin)" >&2; exit 1; }

# sweep leftovers from previous gate9e runs. The pattern must match ONLY
# daemon/VMM command lines (their --sock/--api-sock/config paths carry
# $OUT): a bare 'p9e-gate' also matches any LAUNCHER shell whose command
# text references the run-log paths (the 9c iteration lesson).
pkill -f "$OUT/.*\.sock" 2>/dev/null || true
sleep 0.5
pkill -9 -f "$OUT/.*\.sock" 2>/dev/null || true
for c in gate9e-scheduler gate9e-peer-a gate9e-peer-b gate9e-origin; do
  docker rm -f "$c" >/dev/null 2>&1 || true
done
# Per-run state must be fresh; the root-owned dfdaemon logs under
# $OUT/infra/log survive rm as non-root (the containers re-mount them —
# gate9.7's convention: the infra dir is never force-removed).
rm -rf "$OUT" 2>/dev/null || true
mkdir -p "$OUT"
rm -rf "$OUT"/store-parent "$OUT"/store-c* "$OUT"/memstore-c* "$OUT"/cache-parent "$OUT"/cache-c* \
       "$OUT"/inst "$OUT"/bundle "$OUT"/dump-* "$OUT"/irfs
rm -f "$OUT"/*.log "$OUT"/*.sock "$OUT"/snap.vmstate "$OUT"/snap.mem \
      "$OUT"/initramfs.cpio.gz "$OUT"/nydusd-*.json 2>/dev/null || true

# --- fetch fabric (gate9.5/9.7's mechanism, gate9e's topology) -------------------
write_peer_yaml() { # <path> <advertiseIP> — dfdaemon with the memsnap P2P rule
  cat > "$1" <<YAML
aliveTime: 0s
gcInterval: 1m0s
keepAlive: true
verbose: true
console: true
hostname: ""
ip: $2        # MUST be reachable by the other peer on gate9e-dfnet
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

fabric_reset() { # cold fabric: fresh scheduler + both peers (cold caches)
  log "infra: fabric reset (cold peers)"
  docker image inspect "$SCHED_IMAGE" >/dev/null 2>&1 || docker pull "$SCHED_IMAGE" >/dev/null
  docker image inspect "$CLIENT_IMAGE" >/dev/null 2>&1 || docker pull "$CLIENT_IMAGE" >/dev/null
  docker image inspect "$ORIGIN_IMAGE" >/dev/null 2>&1 || docker pull "$ORIGIN_IMAGE" >/dev/null
  docker network inspect "$DFNET" >/dev/null 2>&1 \
    || docker network create --subnet "$SUBNET" "$DFNET" >/dev/null
  mkdir -p "$INFRA/config" "$INFRA/log/scheduler" "$INFRA/log/peer-a" "$INFRA/log/peer-b"
  cat > "$INFRA/config/scheduler.yaml" <<'YAML'
server:
  advertiseIP: 172.33.10.2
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
  printf "scheduler:\n  addrs: ['172.33.10.2:8002']\n" > "$INFRA/config/client-dynconfig.yaml"
  write_peer_yaml "$INFRA/config/peer-a.yaml" "$PEERA_IP"
  write_peer_yaml "$INFRA/config/peer-b.yaml" "$PEERB_IP"
  for c in gate9e-scheduler gate9e-peer-a gate9e-peer-b; do docker rm -f "$c" >/dev/null 2>&1 || true; done
  docker run -d --name gate9e-scheduler --network "$DFNET" --ip "$SCHED_IP" \
    -v "$INFRA/config/scheduler.yaml:/etc/dragonfly/scheduler.yaml:ro" \
    -v "$INFRA/config/scheduler-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
    -v "$INFRA/log/scheduler:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=:8002 || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$SCHED_IMAGE" >/dev/null
  docker run -d --name gate9e-peer-a --network "$DFNET" --ip "$PEERA_IP" \
    -p 127.0.0.1:4411:4001 -p 127.0.0.1:4413:4002 \
    -v "$INFRA/config/peer-a.yaml:/etc/dragonfly/dfdaemon.yaml:ro" \
    -v "$INFRA/config/client-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
    -v "$INFRA/log/peer-a:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=unix:///var/run/dragonfly/dfdaemon.sock || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$CLIENT_IMAGE" >/dev/null
  docker run -d --name gate9e-peer-b --network "$DFNET" --ip "$PEERB_IP" \
    -p 127.0.0.1:4412:4001 -p 127.0.0.1:4414:4002 \
    -v "$INFRA/config/peer-b.yaml:/etc/dragonfly/dfdaemon.yaml:ro" \
    -v "$INFRA/config/client-dynconfig.yaml:/etc/dragonfly/dynconfig.yaml:ro" \
    -v "$INFRA/log/peer-b:/var/log/dragonfly" \
    --health-cmd "/bin/grpc_health_probe -addr=unix:///var/run/dragonfly/dfdaemon.sock || exit 1" \
    --health-interval 2s --health-timeout 2s --health-retries 30 \
    "$CLIENT_IMAGE" >/dev/null
  fabric_wait
}

fabric_wait() { # healthy containers + both proxies answering a plain-forward request
  local i h=0
  for i in $(seq 45); do
    h=0
    for c in gate9e-scheduler gate9e-peer-a gate9e-peer-b; do
      [[ $(docker inspect -f '{{.State.Health.Status}}' "$c" 2>/dev/null) = healthy ]] && h=$((h+1))
    done
    [[ $h = 3 ]] && break
    sleep 2
  done
  [[ $h = 3 ]] || abort_run "gate9e dragonfly fabric never became healthy"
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
  docker rm -f gate9e-origin >/dev/null 2>&1 || true
  chmod o+rX "$OUT/store-parent"; chmod o+r "$OUT/store-parent/version" 2>/dev/null || true
  docker run -d --name gate9e-origin --network "$DFNET" --ip "$ORIGIN_IP" \
    -v "$OUT/store-parent:/store:ro" -v "$INFRA/config/origin-nginx.conf:/etc/nginx/nginx.conf:ro" \
    "$ORIGIN_IMAGE" >/dev/null
  for _ in $(seq 30); do
    curl -sf -o /dev/null --max-time 2 -x "http://$PROXY_A" "http://$ORIGIN_IP:$ORIGIN_PORT/version" && return 0
    sleep 1
  done
  docker logs gate9e-origin >&2 || true
  abort_run "origin server never answered through peer A's proxy"
}

origin_snap_lines() { docker logs gate9e-origin 2>&1 | grep -c 'GET /snap-' || true; }

# --- daemon / VMM starters (9c/9d shapes) -----------------------------------------
# write_cfg <dest> <store> <cache> [parent_store]: AgentVfs config (gate2 shape,
# gate6 parent_store layering for fork children).
write_cfg() {
  local dest=$1 store=$2 cache=$3 parent=${4:-} extra=""
  [[ -n $parent ]] && extra=',
    "parent_store": "'"$parent"'"'
  cat > "$dest" <<JSON
{
  "version": 2,
  "backend": { "type": "localfs", "localfs": { "dir": "$P0/blobs" } },
  "cache":   { "type": "blobcache", "compressed": false, "validate": false,
               "filecache": { "work_dir": "$cache" } },
  "rafs":    { "mode": "direct", "validate": false, "enable_xattr": true },
  "agentvfs": {
    "store": "$store",
    "branch": "main",
    "entry_timeout_secs": 1.0,
    "attr_timeout_secs": 1.0$extra
  }
}
JSON
}

LAST_PID=""
# start_nydusd <cfg> <bootstrap> <vhost-sock> <api-sock> <log> <stderr-log> [memserve-sock]
start_nydusd() {
  local cfg=$1 boot=$2 vsock=$3 asock=$4 nlog=$5 elog=$6 msock=${7:-}
  rm -f "$vsock" "$asock"
  : > "$nlog"
  if [[ -n $msock ]]; then
    AGENTVFS_MEMSERVE_SOCK=$msock "$nydusd" virtiofs --sock "$vsock" --rlimit-nofile 0 \
      --apisock "$asock" --log-file "$nlog" \
      --config "$cfg" --bootstrap "$boot" < /dev/null > /dev/null 2> "$elog" &
  else
    "$nydusd" virtiofs --sock "$vsock" --rlimit-nofile 0 \
      --apisock "$asock" --log-file "$nlog" \
      --config "$cfg" --bootstrap "$boot" < /dev/null > /dev/null 2> "$elog" &
  fi
  LAST_PID=$!; PIDS+=("$LAST_PID")
  for _ in $(seq 100); do [[ -S $vsock && -S $asock ]] && break; sleep 0.1; done
  if [[ ! -S $vsock || ! -S $asock ]]; then
    tail -20 "$nlog" >&2 || true
    tail -10 "$elog" >&2 || true
    abort_run "nydusd never created its sockets ($vsock); see $nlog / $elog"
  fi
}

LAST_FC_PID=""; LAST_FC_FD=""
# start_fc <api-sock> <serial-log> <fc-log> [stdin-fifo] [cwd]; 9c verbatim.
start_fc() {
  local sock=$1 glog=$2 fclog=$3 fifo=${4:-} cwd=${5:-$OUT}
  rm -f "$sock"
  : > "$glog" "$fclog"
  mkdir -p "$cwd"
  if [[ -n $fifo ]]; then
    rm -f "$fifo"; mkfifo "$fifo"
    exec {LAST_FC_FD}<>"$fifo"
    FDS+=("$LAST_FC_FD")
    ( cd "$cwd" && exec "$FC" --api-sock "$sock" --id "gate9e-$$" ) <&"$LAST_FC_FD" > "$glog" 2> "$fclog" &
  else
    ( cd "$cwd" && exec "$FC" --api-sock "$sock" --id "gate9e-$$" ) < /dev/null > "$glog" 2> "$fclog" &
  fi
  LAST_FC_PID=$!; PIDS+=("$LAST_FC_PID")
  for _ in $(seq 100); do [[ -S $sock ]] && break; sleep 0.1; done
  if [[ ! -S $sock ]]; then
    tail -20 "$fclog" >&2 || true
    abort_run "firecracker never created $sock; see $fclog"
  fi
}

# start_serve_fetch <manifest> <mem-store> <sock> <backend-sock> <log> <proxy> [fetch-url]
# The serve binds both sockets before Firecracker's snapshot/load connects
# (--sock) and before nydusd's SET_MEM_TABLE connects (--backend-sock).
# With a fetch URL: pre-warm manifest+tail through the proxy, then
# fetch-on-miss; without one (never used here) it would be 9d's local serve.
start_serve_fetch() {
  local manifest=$1 mstore=$2 sock=$3 bsock=$4 slog=$5 proxy=$6 url=$7
  rm -f "$sock" "$bsock"
  : > "$slog"
  "$memsnap" serve --firecracker --manifest "$manifest" --store "$mstore" \
    --sock "$sock" --backend-sock "$bsock" \
    --fetch "$url" --proxy "http://$proxy" < /dev/null > "$slog" 2>&1 &
  LAST_PID=$!; PIDS+=("$LAST_PID")
  for _ in $(seq 100); do [[ -S $sock && -S $bsock ]] && break; sleep 0.1; done
  if [[ ! -S $sock || ! -S $bsock ]]; then
    tail -20 "$slog" >&2 || true
    abort_run "memsnap serve never created its sockets; see $slog"
  fi
}

# serve_collect <pid>: wait for a serve to exit after both peers are gone
# (bounded), kill it if it lingers; rc 0 when it exited.
serve_collect() {
  local p=$1 i
  for i in $(seq 100); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  kill_pid "$p"
  return 0
}

# wait_fc_exit <pid> <timeout-s>: rc 0 when the VMM exited on its own.
wait_fc_exit() {
  local p=$1 t=$2
  for _ in $(seq $((t * 10))); do
    kill -0 "$p" 2>/dev/null || { wait "$p" 2>/dev/null || true; return 0; }
    sleep 0.1
  done
  return 1
}

# serve-log accounting (mid-run: the "fetch batch" lines; at exit: FETCHED)
fetch_records() { # <log>
  { grep 'fetch batch' "$1" 2>/dev/null || true; } \
    | { grep -oE 'records=[0-9]+' || true; } | cut -d= -f2 | awk '{s+=$1} END {print s+0}'
}
fetch_bytes() {
  { grep 'fetch batch' "$1" 2>/dev/null || true; } \
    | { grep -oE 'bytes=[0-9]+' || true; } | cut -d= -f2 | awk '{s+=$1} END {print s+0}'
}
fetched_line() { # <log> <field> -> the exit-time FETCHED line's field value
  grep -oE "^FETCHED .*$2=[0-9]+" "$1" 2>/dev/null | grep -oE '[0-9]+$' | tail -1 || true
}

# =================================================================================
# 1. guest initramfs (ONE image — parent and children run identical code):
# 9c C4's memory↔filesystem battery (held fd + fresh open == in-RAM
# $EXPECT) + a 32 MiB in-RAM marker (prefix sha = the main served-content
# oracle, a late 2 MiB window sha = the failure arms' untouched-pages
# oracle) + the 40-file workload (the C4 store shape).
# =================================================================================
log "building the gate9e initramfs"
rm -rf "$OUT/irfs"; cp -a "$P0/irfs2" "$OUT/irfs"
mkdir -p "$OUT/irfs/bench" "$OUT/irfs/tmp"
cp "$WORK/bench.tar" "$OUT/irfs/bench/"
cat > "$OUT/irfs/init" <<'INIT'
#!/bin/sh
mount -t proc none /proc; mount -t sysfs none /sys; mount -t devtmpfs none /dev
insmod /lib/modules/virtiofs.ko
mkdir -p /mnt/vfs
mount -t virtiofs agentvfs /mnt/vfs || { echo G9E_MOUNT_FAILED; exec /bin/sh; }
V=/mnt/vfs
# --- 9c C4's small setup workload (pre-fork state) ---
mkdir -p $V/setup
echo setup-a > $V/setup/a
echo setup-b > $V/setup/b
head -c 64 /dev/zero | tr '\0' 'S' > $V/setup/c
mkdir -p $V/shared
tar -C $V/shared -xf /bench/bench.tar
EXPECT='FORK-BOUNDARY-G9E-5b2c91f7'
echo "$EXPECT" > $V/F
exec 8< $V/F          # hold an open fd on F across the fork
# --- RAM fidelity marker: 32 MiB in guest RAM; the 1 MiB prefix sha is the
# main served-content oracle, the 16..18 MiB window sha the failure arms'
# late-touch oracle (that window is never touched in the main phase) ---
head -c 33554432 /dev/urandom > /marker.bin
PREFIX_SHA=$(head -c 1048576 /marker.bin | sha256sum | cut -d' ' -f1)
LATE_SHA=$(dd if=/marker.bin bs=1M skip=16 count=2 2>/dev/null | sha256sum | cut -d' ' -f1)
echo "G9E_PREFIX_SHA=$PREFIX_SHA"
echo "G9E_LATE_SHA=$LATE_SHA"
sync
echo G9E_BOUNDARY_READY
read -t 120 GO < /dev/ttyS0
set -- $GO
INST=${2:-x}
# --- post-resume verification: held fd AND fresh open must equal $EXPECT ---
got_fd=$(dd bs=4096 count=1 <&8 2>/dev/null | tr -d '\r\n')
got_new=$(cat $V/F 2>/dev/null | tr -d '\r\n')
if [ "$got_fd" = "$EXPECT" ] && [ "$got_new" = "$EXPECT" ]; then
  echo G9E_VERIFY_OK
else
  echo "G9E_VERIFY_FAIL fd8='$got_fd' fresh='$got_new' want='$EXPECT'"
fi
# --- the main served-content oracle: the marker's first 1 MiB ---
psha=$(head -c 1048576 /marker.bin | sha256sum | cut -d' ' -f1)
if [ "$psha" = "$PREFIX_SHA" ]; then
  echo "G9E_MARKER_OK sha=$psha"
else
  echo "G9E_MARKER_FAIL sha=$psha want=$PREFIX_SHA"
fi
# --- the 9c C4 workload (40 instance-stamped files) ---
i=1
while [ $i -le 40 ]; do
  echo "tick-inst$INST-$(date +%s)-$i" > $V/load-$i
  i=$((i+1))
done
echo G9E_WORKLOAD_DONE
# --- late phase: released only in the failure arms; reads the marker's
# 16..18 MiB window — pages never touched in the main phase, so every read
# faults a locally-missing chunk ---
read -t 300 GO2 < /dev/ttyS0
lsha=$(dd if=/marker.bin bs=1M skip=16 count=2 2>/dev/null | sha256sum | cut -d' ' -f1)
if [ "$lsha" = "$LATE_SHA" ]; then
  echo "G9E_LATE_OK sha=$lsha"
else
  echo "G9E_LATE_FAIL sha=$lsha want=$LATE_SHA"
fi
exec /bin/sh
INIT
chmod +x "$OUT/irfs/init"
( cd "$OUT/irfs" && find . | cpio -o -H newc --quiet | gzip > "$OUT/initramfs.cpio.gz" )

fabric_reset

# =================================================================================
# 2. parent boot to the cooperative boundary; pause; snapshot; FS bundle
# (Gate 8's recipe: pack copy + bootstrap, pack quiescent in the pause
# window); resume + GO 0; parent verifies and works.
# =================================================================================
log "parent: nydusd + Firecracker to G9E_BOUNDARY_READY"
mkdir -p "$OUT/inst/parent"
write_cfg "$OUT/nydusd-parent.json" "$OUT/store-parent" "$OUT/cache-parent"
start_nydusd "$OUT/nydusd-parent.json" "$P0/boot-workbench.rafs" \
  "$OUT/inst/parent/vhost.sock" "$OUT/api-parent.sock" "$OUT/nydusd-parent.log" "$OUT/nydusd-parent.err"
P_NY=$LAST_PID
start_fc "$OUT/fc-parent.sock" "$OUT/guest-parent.log" "$OUT/fc-parent.log" \
  "$OUT/inst/parent/fifo" "$OUT/inst/parent"
P_FC=$LAST_FC_PID
fc_must "$OUT/fc-parent.sock" PUT /machine-config '{"vcpu_count": 1, "mem_size_mib": 512}'
fc_must "$OUT/fc-parent.sock" PUT /boot-source "{
  \"kernel_image_path\": \"$P0/vmlinuz\",
  \"initrd_path\": \"$OUT/initramfs.cpio.gz\",
  \"boot_args\": \"console=ttyS0 reboot=k panic=1 pci=off\"
}"
fc_must "$OUT/fc-parent.sock" PUT /fs/agentvfs '{
  "fs_id": "agentvfs",
  "socket": "vhost.sock",
  "tag": "agentvfs"
}'
fc_must "$OUT/fc-parent.sock" PUT /actions '{"action_type": "InstanceStart"}'
wait_grep "$OUT/guest-parent.log" G9E_BOUNDARY_READY 180 \
  || { tail -30 "$OUT/guest-parent.log" >&2 || true; abort_run "parent never reached G9E_BOUNDARY_READY"; }

log "parent: pause -> snapshot/create Full -> FS bundle copy -> resume + GO 0"
fc_must "$OUT/fc-parent.sock" PATCH /vm '{"state": "Paused"}'
rm -f "$OUT/snap.vmstate" "$OUT/snap.mem"
fc_must "$OUT/fc-parent.sock" PUT /snapshot/create "{
  \"snapshot_path\": \"$OUT/snap.vmstate\",
  \"mem_file_path\": \"$OUT/snap.mem\",
  \"snapshot_type\": \"Full\"
}"
[[ -s $OUT/snap.vmstate && -s $OUT/snap.mem ]] || abort_run "snapshot files missing or empty"
[[ $(stat -c%s "$OUT/snap.mem") = $RAW_MEM_BYTES ]] \
  || abort_run "snap.mem size $(stat -c%s "$OUT/snap.mem") != $RAW_MEM_BYTES"
# Gate 8's bundle: the pack is append-only and quiescent in the pause
# window; the "remote hosts" layer on this copy (parent_store), exactly as
# Gate 8/9c. Only the memory half is fault-driven.
rm -rf "$OUT/bundle"; mkdir -p "$OUT/bundle/pack"
cp "$OUT/store-parent/data.pack" "$OUT/store-parent/meta.log" "$OUT/store-parent/version" \
  "$OUT/bundle/pack/"
cp "$P0/boot-workbench.rafs" "$OUT/bundle/bootstrap.rafs"
cp "$OUT/snap.vmstate" "$OUT/bundle/snap.vmstate"
fc_must "$OUT/fc-parent.sock" PATCH /vm '{"state": "Resumed"}'
echo "GO 0" > "$OUT/inst/parent/fifo"
wait_grep "$OUT/guest-parent.log" G9E_VERIFY_OK 60 \
  || { grep G9E_VERIFY "$OUT/guest-parent.log" >&2 || true; abort_run "parent never verified after resume"; }
wait_grep "$OUT/guest-parent.log" G9E_WORKLOAD_DONE 60 \
  || abort_run "parent never finished its workload"

# =================================================================================
# 3. split (FC mem file -> CAS image) + export artifact; origin serves the
# parent store dir on the fetch network.
# =================================================================================
log "split --firecracker + export artifact"
FS_ROOT=$("$store_dump" "$OUT/store-parent" --list | sed -n '1s/^branch=main root=//p')
[[ -n $FS_ROOT ]] || abort_run "no fs root in $OUT/store-parent after the boundary"
t0=$(now_ms)
MHASH=$("$memsnap" split --firecracker \
  --mem-file "$OUT/snap.mem" --vmstate "$OUT/snap.vmstate" \
  --store "$OUT/store-parent" --fs-root "$FS_ROOT") \
  || abort_run "memsnap split --firecracker failed"
SPLIT_MS=$(( $(now_ms) - t0 ))
MPACK_PRE=$(stat -c %s "$OUT/store-parent/mem.pack" 2>/dev/null || echo 0)
# Manifest v4 contract (this parent Full is dense v3 today, so ART_MHASH
# == MHASH — but the threading stays explicit): the exported artifact
# carries its OWN manifest hash. A v4 source resolves to a dense v3
# artifact under a new hash; artifact filename / fetch URLs / serve
# adoption use ART_MHASH, while the source-side vmstate keeps $MHASH.
EXP_OUT=$("$memsnap" export "$MHASH" "$OUT/store-parent" "$OUT/store-parent/snap-export.tmp") \
  || abort_run "memsnap export failed"
ART_MHASH=$(echo "$EXP_OUT" | sed -n 's/^EXPORTED bytes=[0-9]* artifact_mhash=//p')
[[ -n $ART_MHASH ]] || abort_run "memsnap export printed no artifact_mhash: $EXP_OUT"
mv "$OUT/store-parent/snap-export.tmp" "$OUT/store-parent/snap-$ART_MHASH"
ART_BYTES=$(stat -c %s "$OUT/store-parent/snap-$ART_MHASH" 2>/dev/null || echo 0)
# nydusd runs under umask 077; the nginx origin's workers (uid 101) must
# traverse+read (gate9.5 run-7 finding)
chmod o+rX "$OUT/store-parent"; chmod o+r "$OUT/store-parent/snap-$ART_MHASH"
echo "G9E_SPLIT_MS=$SPLIT_MS manifest=$MHASH artifact=${ART_BYTES}B artifact_mhash=$ART_MHASH mem.pack=${MPACK_PRE}B"
if [[ $SPLIT_MS -le $SPLIT_BUDGET_MS && $ART_BYTES -gt 0 ]]; then
  ok split_export "(split ${SPLIT_MS}ms <= ${SPLIT_BUDGET_MS}ms; artifact ${ART_BYTES}B exported)"
else
  bad split_export "(MISCALIBRATION CANDIDATE: split ${SPLIT_MS}ms > ${SPLIT_BUDGET_MS}ms, or empty artifact ${ART_BYTES}B)"
fi

origin_start

# =================================================================================
# 4. COLD arm — child c1 on "host A": empty memory store + peer A proxy.
# Lazy restore through the fabric; every chunk miss (guest or backend)
# fetches on fault. Then the 9c C4 checks on the remote child.
# =================================================================================
# run_fc_child <k> <mem-store> <proxy> <fetch-url> — one lazy remote child:
# serve --fetch + layered nydusd (parent_store=bundle) + FC snapshot/load
# (Uffd) + GO; sets CK_MS (FC start -> G9E_MARKER_OK) and leaves the child
# RUNNING (the failure arms and the consistency checks use it later).
run_fc_child() {
  local k=$1 mstore=$2 proxy=$3 url=$4
  local idir=$OUT/inst/c$k
  mkdir -p "$idir"
  start_serve_fetch "$ART_MHASH" "$mstore" \
    "$idir/serve.sock" "$idir/serve-backend.sock" "$OUT/serve-c$k.log" "$proxy" "$url"
  C_SRV[$k]=$LAST_PID
  write_cfg "$OUT/nydusd-c$k.json" "$OUT/store-c$k" "$OUT/cache-c$k" "$OUT/bundle/pack"
  start_nydusd "$OUT/nydusd-c$k.json" "$P0/boot-workbench.rafs" \
    "$idir/vhost.sock" "$OUT/api-c$k.sock" "$OUT/nydusd-c$k.log" "$OUT/nydusd-c$k.err" \
    "$idir/serve-backend.sock"
  C_NY[$k]=$LAST_PID
  # watcher for the G9E_MARKER_OK marker at 20 ms granularity (9d pattern)
  rm -f "$idir/tv"
  ( while :; do
      if grep -q G9E_MARKER_OK "$OUT/guest-c$k.log" 2>/dev/null; then
        now_ms > "$idir/tv"; break
      fi
      sleep 0.02
    done ) &
  local watcher=$!
  local tq load_code
  tq=$(now_ms)
  start_fc "$idir/fc-api.sock" "$OUT/guest-c$k.log" "$idir/fc.log" "$idir/fifo" "$idir"
  C_FC[$k]=$LAST_FC_PID
  fc_call "$idir/fc-api.sock" PUT /snapshot/load "{
    \"snapshot_path\": \"$OUT/snap.vmstate\",
    \"mem_backend\": { \"backend_path\": \"$idir/serve.sock\", \"backend_type\": \"Uffd\" },
    \"resume_vm\": true
  }"
  load_code=$FC_CODE
  echo "$load_code" > "$idir/load-code"
  echo "GO $k" > "$idir/fifo"
  local i tv=""
  for i in $(seq 4500); do   # up to 90 s
    [[ -e $idir/tv ]] && { tv=$(cat "$idir/tv"); break; }
    # a dead serve (torn artifact, dead fabric) means the marker never comes
    kill -0 "${C_SRV[$k]:-}" 2>/dev/null || break
    sleep 0.02
  done
  kill "$watcher" 2>/dev/null || true; wait "$watcher" 2>/dev/null || true
  CK_MS=""
  [[ -n $tv ]] && CK_MS=$((tv - tq))
  [[ -n $CK_MS ]] && { wait_grep "$OUT/guest-c$k.log" G9E_WORKLOAD_DONE 60 || true; }
  echo "G9E_CHILD c$k: FC-start->MARKER_OK ${CK_MS:-timeout} ms (load=$load_code)"
}

declare -a C_SRV C_NY C_FC
log "COLD: child c1 on an empty memory store through peer A's proxy"
O0=$(origin_snap_lines)
run_fc_child 1 "$OUT/memstore-c1" "$PROXY_A" "http://$ORIGIN_IP:$ORIGIN_PORT/snap-$ART_MHASH"
COLD_MS=${CK_MS:-999999}
[[ -n $CK_MS ]] || { tail -20 "$OUT/guest-c1.log" >&2 || true; tail -10 "$OUT/serve-c1.log" >&2 || true; \
  abort_run "c1 never printed G9E_MARKER_OK"; }
COLD_SERVICED=1
grep -q G9E_VERIFY_OK "$OUT/guest-c1.log" || COLD_SERVICED=0
grep -q G9E_MARKER_OK "$OUT/guest-c1.log" || COLD_SERVICED=0
grep -q G9E_WORKLOAD_DONE "$OUT/guest-c1.log" || COLD_SERVICED=0
grep -q G9E_MARKER_FAIL "$OUT/guest-c1.log" && COLD_SERVICED=0
grep -q G9E_VERIFY_FAIL "$OUT/guest-c1.log" && COLD_SERVICED=0
p_psha=$(sed -n 's/^G9E_PREFIX_SHA=//p' "$OUT/guest-parent.log" | head -1 | tr -d '\r')
c1_psha=$(grep 'G9E_MARKER_OK sha=' "$OUT/guest-c1.log" 2>/dev/null | head -1 | tr -d '\r' || true)
c1_psha=${c1_psha#G9E_MARKER_OK sha=}
[[ -n $p_psha && $c1_psha = "$p_psha" ]] || COLD_SERVICED=0
if [[ $COLD_SERVICED = 1 ]]; then
  ok cold_restore "(c1 on an empty store resumed through the fabric: VERIFY_OK + 1 MiB marker prefix sha == parent's ${p_psha:0:12}… + WORKLOAD_DONE; FC-start->MARKER_OK ${COLD_MS}ms)"
else
  bad cold_restore "(c1 markers: $(grep -E '^G9E_(VERIFY|MARKER|WORKLOAD)' "$OUT/guest-c1.log" | tr '\n' '|')"
fi

c1_be_pages=$(grep -oE '^SERVED_PEER role=backend faults=[0-9]+ pages=[0-9]+' "$OUT/serve-c1.log" | grep -oE 'pages=[0-9]+' | cut -d= -f2 || true)
bs_ok=1; bs_why=""
# The serve reports SERVED_PEER lines only at exit; mid-run the streams are
# proven by the registration line + the handshake log lines.
grep -q 'mem-table VMAs registered with memsnap serve' "$OUT/nydusd-c1.log" 2>/dev/null \
  || { bs_ok=0; bs_why="no registration line"; }
grep -q 'firecracker handshake' "$OUT/serve-c1.log" || { bs_ok=0; bs_why="$bs_why no fc handshake"; }
grep -q 'backend handshake' "$OUT/serve-c1.log" || { bs_ok=0; bs_why="$bs_why no backend handshake"; }
[[ $bs_ok = 1 ]] && ok cold_backend_stream "(nydusd registered its mem-table VMAs with the serve; both handshakes logged — backend DMA faults ride the same fetch-on-miss path (one serve loop, one resolver))" \
  || bad cold_backend_stream "($bs_why )"

O1=$(origin_snap_lines)
COLD_ORIG=$((O1 - O0))
COLD_FR=$(fetch_records "$OUT/serve-c1.log")
COLD_FB=$(fetch_bytes "$OUT/serve-c1.log")
COLD_BATCHES=$(grep -c 'fetch batch' "$OUT/serve-c1.log" 2>/dev/null || true)
echo "G9E_COLD_FETCH records=$COLD_FR bytes=$COLD_FB batches=$COLD_BATCHES origin_snap_requests=$COLD_ORIG"
fe_ok=1; fe_why=""
[[ ${COLD_FR:-0} -gt 0 ]] || { fe_ok=0; fe_why="fetched records ${COLD_FR} == 0 (nothing came over the fabric?!)"; }
[[ ${COLD_FB:-0} -gt 0 && ${COLD_FB:-0} -le $COLD_FETCH_BYTES_BUDGET && ${COLD_FB:-0} -lt $ART_BYTES ]] \
  || { fe_ok=0; fe_why="$fe_why fetched bytes ${COLD_FB} outside 0..${COLD_FETCH_BYTES_BUDGET} (artifact ${ART_BYTES}B)"; }
[[ ${COLD_ORIG:-999} -le $COLD_ORIG_REQ_BUDGET ]] \
  || { fe_ok=0; fe_why="$fe_why origin /snap- requests ${COLD_ORIG} > ${COLD_ORIG_REQ_BUDGET} (piece caching broken — ~${COLD_BATCHES} batch GETs would each hit the origin)"; }
if [[ $fe_ok = 1 ]]; then
  ok cold_fetch_economy "(fault-driven fetch: ${COLD_FR} records / ${COLD_FB}B adopted of the ${ART_BYTES}B artifact across ${COLD_BATCHES} coalesced batch GETs; origin saw ${COLD_ORIG} /snap- requests <= ${COLD_ORIG_REQ_BUDGET} (piece-granular) — the guest ran on a fraction of its RAM, pieces pulled on demand only)"
else
  bad cold_fetch_economy "(MISCALIBRATION CANDIDATE: $fe_why)"
fi

if [[ $COLD_MS -le $COLD_RESUME_BUDGET_MS ]]; then
  ok cold_resume_budget "(FC-start->G9E_MARKER_OK ${COLD_MS}ms <= ${COLD_RESUME_BUDGET_MS}ms — the cold resume pays network round trips per fault window (loopback-stamped); the claim is bytes and correctness, not speed)"
else
  bad cold_resume_budget "(MISCALIBRATION CANDIDATE: ${COLD_MS}ms > ${COLD_RESUME_BUDGET_MS}ms budget)"
fi

# --- branch isolation (9c C4, ported): heads == R0 everywhere pre-checkpoint;
# post-checkpoint roots pairwise distinct; each pack heads at its own root.
log "COLD: branch isolation (parent + c1 daemons, checkpoint both)"
iso_ok=1; iso_why=""
api_call "$OUT/api-parent.sock" GET /api/v2/agentvfs/status
R0=""; [[ $RESP_CODE = 200 ]] && R0=$(jget "$RESP_BODY" head)
[[ $RESP_CODE = 200 && -n $R0 ]] || { iso_ok=0; iso_why="parent status code=$RESP_CODE"; }
api_call "$OUT/api-c1.sock" GET /api/v2/agentvfs/status
h1=$(jget "$RESP_BODY" head)
[[ $RESP_CODE = 200 && $h1 = "$R0" ]] || { iso_ok=0; iso_why="$iso_why c1 head=$h1 (want $R0)"; }
api_call "$OUT/api-parent.sock" POST /api/v2/agentvfs/checkpoint
PROOT=$(jget "$RESP_BODY" root)
[[ $RESP_CODE = 200 && -n $PROOT ]] || { iso_ok=0; iso_why="$iso_why parent checkpoint code=$RESP_CODE"; }
api_call "$OUT/api-c1.sock" POST /api/v2/agentvfs/checkpoint
C1ROOT=$(jget "$RESP_BODY" root)
[[ $RESP_CODE = 200 && -n $C1ROOT ]] || { iso_ok=0; iso_why="$iso_why c1 checkpoint code=$RESP_CODE"; }
[[ -n $PROOT && -n $C1ROOT && $PROOT != "$C1ROOT" && $PROOT != "$R0" && $C1ROOT != "$R0" ]] \
  || { iso_ok=0; iso_why="$iso_why roots not distinct (R0=$R0 parent=$PROOT c1=$C1ROOT)"; }
# The bundle pack is frozen at R0 (its first ref line names the boundary
# root — the pack the children layer on read-only); each store's own pack
# heads at its own checkpoint root.
rm -rf "$OUT/dump-bundle"; cp -a "$OUT/bundle/pack" "$OUT/dump-bundle"
b_line1=$("$store_dump" "$OUT/dump-bundle" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
[[ $b_line1 = "$R0" && -n $b_line1 ]] || { iso_ok=0; iso_why="$iso_why bundle head=$b_line1 (want $R0)"; }
rm -rf "$OUT/dump-parent"; cp -a "$OUT/store-parent" "$OUT/dump-parent"
p_line1=$("$store_dump" "$OUT/dump-parent" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
[[ $p_line1 = "$PROOT" && -n $p_line1 ]] || { iso_ok=0; iso_why="$iso_why parent pack head=$p_line1 (want $PROOT)"; }
f_line=$("$store_dump" "$OUT/dump-parent" --stat /F 2>/dev/null || true)
F_HASH=$(echo "$f_line" | sed -nE 's/^path=\/F .*hash=([0-9a-f]+).*/\1/p')
[[ -n $F_HASH && $F_HASH != "$f_line" ]] || { iso_ok=0; iso_why="$iso_why F stat($f_line)"; }
nload=$("$store_dump" "$OUT/dump-parent" --list 2>/dev/null | grep -c '^path=/load-' || true)
[[ $nload = 40 ]] || { iso_ok=0; iso_why="$iso_why parent load files=$nload (want 40)"; }
rm -rf "$OUT/dump-c1"; cp -a "$OUT/store-c1" "$OUT/dump-c1"
c1_line1=$("$store_dump" "$OUT/dump-c1" --list 2>/dev/null | sed -n '1s/^branch=main root=//p' || true)
[[ $c1_line1 = "$C1ROOT" && -n $c1_line1 ]] || { iso_ok=0; iso_why="$iso_why c1 pack head=$c1_line1 (want $C1ROOT)"; }
if [[ $iso_ok = 1 ]]; then
  ok branch_isolation "(parent + remote c1: heads == boundary R0 ${R0:0:12}… pre-checkpoint (the child shares the parent's tree by reference via DEVICE_STATE LOAD + the bundle parent_store); post-checkpoint roots pairwise distinct; bundle pack frozen at R0; parent pack: F hash ${F_HASH:0:12}… + exactly its own 40 load files; c1's pack heads at its own root)"
else
  bad branch_isolation "($iso_why )"
fi

# =================================================================================
# 5. WARM arm — kill c1 (its serve drains and prints FETCHED), re-serve the
# same manifest on the SAME memory store (child c2): the target store warmed
# exactly with c1's working set, so c2 fetches ~nothing.
# =================================================================================
log "WARM: kill c1; child c2 re-serves the same manifest on c1's memory store"
kill_pid "${C_FC[1]:-}"; PIDS=("${PIDS[@]/${C_FC[1]:-}}")
kill_pid "${C_NY[1]:-}"; PIDS=("${PIDS[@]/${C_NY[1]:-}}")
serve_collect "${C_SRV[1]:-}"; PIDS=("${PIDS[@]/${C_SRV[1]:-}}")
COLD_FR_EXIT=$(fetched_line "$OUT/serve-c1.log" records); COLD_FR_EXIT=${COLD_FR_EXIT:-$COLD_FR}
COLD_FB_EXIT=$(fetched_line "$OUT/serve-c1.log" bytes); COLD_FB_EXIT=${COLD_FB_EXIT:-$COLD_FB}
echo "G9E_COLD_FETCHED_AT_EXIT records=$COLD_FR_EXIT bytes=$COLD_FB_EXIT (c1 serve drained)"
run_fc_child 2 "$OUT/memstore-c1" "$PROXY_A" "http://$ORIGIN_IP:$ORIGIN_PORT/snap-$ART_MHASH"
[[ -n $CK_MS ]] || { tail -20 "$OUT/guest-c2.log" >&2 || true; tail -20 "$OUT/serve-c2.log" >&2 || true; \
  abort_run "c2 (warm) never printed G9E_MARKER_OK"; }
WARM_MS=$CK_MS
WARM_PRE=$(grep 'pre-warm' "$OUT/serve-c2.log" 2>/dev/null | head -1 || true)
WARM_FR=$(fetch_records "$OUT/serve-c2.log")
c2_psha=$(grep 'G9E_MARKER_OK sha=' "$OUT/guest-c2.log" 2>/dev/null | head -1 | tr -d '\r' || true)
c2_psha=${c2_psha#G9E_MARKER_OK sha=}
echo "G9E_WARM resume=${WARM_MS}ms records=$WARM_FR pre-warm=[$WARM_PRE]"
w_ok=1; w_why=""
# Trickle bar re-budgeted 2% -> 5% (owner-stamped 2026-08-16, gate9d-D4
# precedent): four samples across the 20-S2 plain/zstd pairs measured 0.89 /
# 2.00 / 2.02 / 2.19% — one fail per pair, alternating arms, no compression
# correlation; the trickle is 9.7-F3 guest nondeterminism, not adoption
# breakage. A broken adoption fetches ~100% of cold, so 5% loses no
# discrimination. The mandatory verdicts below carry the check.
[[ ${WARM_FR:-999999} -le $(( ${COLD_FR_EXIT:-1} / 20 + 1 )) ]] \
  || { w_ok=0; w_why="warm serve fetched ${WARM_FR} records > 5% of cold's ${COLD_FR_EXIT} (adoption broken?)"; }
[[ $WARM_PRE = *"present 2"* ]] || { w_ok=0; w_why="$w_why pre-warm not all-present: [$WARM_PRE]"; }
[[ -n $p_psha && $c2_psha = "$p_psha" ]] || { w_ok=0; w_why="$w_why c2 marker sha mismatch"; }
grep -q G9E_VERIFY_OK "$OUT/guest-c2.log" || { w_ok=0; w_why="$w_why no VERIFY_OK"; }
if [[ $w_ok = 1 ]]; then
  ok warm_serve_adoption "(c2 on the c1-warmed store: ${WARM_FR} records fetched vs cold's ${COLD_FR_EXIT} (<= 5% — re-budgeted from 2% 2026-08-16: the store warmed exactly with c1's working set; the trickle is guest nondeterminism, 9.7's F3 finding), pre-warm all-present, resume ${WARM_MS}ms)"
else
  bad warm_serve_adoption "($w_why)"
fi

# =================================================================================
# 6. CROSS-PEER arm — child c3 on "host B": fresh memory store + peer B
# proxy, after the 12 s scheduler-announce window (9.5's run-2 finding).
# The recorded MIN_PIECE_LENGTH finding: sub-piece ranges skip the
# scheduler, so host B's serve goes back-to-source per piece — asserted
# honestly: correct + pieces-bounded AND origin-visible (> 2).
# =================================================================================
log "XPEER: child c3 on a fresh memory store through peer B's proxy"
sleep 12
run_fc_child 3 "$OUT/memstore-c3" "$PROXY_B" "http://$ORIGIN_IP:$ORIGIN_PORT/snap-$ART_MHASH"
[[ -n $CK_MS ]] || { tail -20 "$OUT/guest-c3.log" >&2 || true; tail -20 "$OUT/serve-c3.log" >&2 || true; \
  abort_run "c3 (xpeer) never printed G9E_MARKER_OK"; }
XP_MS=$CK_MS
O2=$(origin_snap_lines)
XP_ORIG=$((O2 - O1))
XP_FR=$(fetch_records "$OUT/serve-c3.log")
XP_FB=$(fetch_bytes "$OUT/serve-c3.log")
c3_psha=$(grep 'G9E_MARKER_OK sha=' "$OUT/guest-c3.log" 2>/dev/null | head -1 | tr -d '\r' || true)
c3_psha=${c3_psha#G9E_MARKER_OK sha=}
echo "G9E_XPEER_FETCH records=$XP_FR bytes=$XP_FB origin_snap_requests=$XP_ORIG resume=${XP_MS}ms"
xp_ok=1; xp_why=""
[[ ${XP_ORIG:-999} -le $COLD_ORIG_REQ_BUDGET && ${XP_ORIG:-0} -gt 2 ]] \
  || { xp_ok=0; xp_why="origin /snap- delta ${XP_ORIG} outside 3..${COLD_ORIG_REQ_BUDGET}"; }
[[ -n $p_psha && $c3_psha = "$p_psha" ]] || { xp_ok=0; xp_why="$xp_why c3 marker sha mismatch"; }
grep -q G9E_MARKER_FAIL "$OUT/guest-c3.log" && { xp_ok=0; xp_why="$xp_why G9E_MARKER_FAIL"; }
if [[ $xp_ok = 1 ]]; then
  ok cross_peer_back_to_source "(c3 on a fresh store via peer B: correct + pieces-bounded (${XP_ORIG} /snap- requests <= ${COLD_ORIG_REQ_BUDGET} for ${XP_FR} records / ${XP_FB}B, resume ${XP_MS}ms) AND > 2 — sub-piece ranges skip the scheduler by design (dfdaemon v1.4.5 task.rs, the 9.7 MIN_PIECE_LENGTH finding); P2P for fault-granular fetch is recorded future work)"
else
  bad cross_peer_back_to_source "($xp_why)"
fi

# --- check: parent_snapshot ------------------------------------------------------
p_vfail=$(grep G9E_VERIFY_FAIL "$OUT/guest-parent.log" 2>/dev/null || true)
if [[ -z $p_vfail && -s $OUT/snap.vmstate && -s $OUT/snap.mem ]] \
   && grep -q G9E_VERIFY_OK "$OUT/guest-parent.log" \
   && grep -q G9E_WORKLOAD_DONE "$OUT/guest-parent.log"; then
  ok parent_snapshot "(snapshot create (Full, ${RAW_MEM_BYTES}B mem); PATCH Resumed; parent printed VERIFY_OK + WORKLOAD_DONE)"
else
  bad parent_snapshot "(${p_vfail:-parent markers missing})"
fi

# --- check: memory_fs_consistency (9c C4, on parent + every remote child) --------
cons_ok=1; cons_why=""
for t in parent c1 c2 c3; do
  g=$OUT/guest-$t.log
  grep -q G9E_VERIFY_OK "$g" 2>/dev/null || { cons_ok=0; cons_why="$cons_why $t:no-VERIFY_OK"; }
  grep -q G9E_VERIFY_FAIL "$g" 2>/dev/null && { cons_ok=0; cons_why="$cons_why $t:VERIFY_FAIL"; }
  grep -q "G9E_MARKER_OK sha=$p_psha" "$g" 2>/dev/null || { cons_ok=0; cons_why="$cons_why $t:marker"; }
done
if [[ $cons_ok = 1 ]]; then
  ok memory_fs_consistency "(parent + c1 + c2 + c3: held-fd == fresh-open == in-RAM \$EXPECT ('$FORK_STR') AND the 1 MiB marker prefix sha == the parent's on all four — memory and filesystem arrive lazily and consistently on the remote hosts)"
else
  bad memory_fs_consistency "($cons_why )"
fi

# =================================================================================
# 7. F1 — peer-proxy kill under c3's late touch: the serve retries
# (250ms/1s/4s), then dies LOUD (non-zero exit, error on stderr); the guest
# stalls on the dead uffd queue (Firecracker holds the registration) —
# never fabricated content.
# =================================================================================
log "F1: stop peer B's dfdaemon; c3's late touch must retry, die loud, and stall the guest"
docker stop -t 2 gate9e-peer-b >/dev/null 2>&1 || true
echo "GO2 3" > "$OUT/inst/c3/fifo"
ff_serve_dead=0; ff_rc=""
for _ in $(seq 300); do   # up to 30 s (retry budget ~5.3 s/batch)
  if ! kill -0 "${C_SRV[3]:-}" 2>/dev/null; then
    wait "${C_SRV[3]:-}" 2>/dev/null || ff_rc=$?
    ff_serve_dead=1; break
  fi
  sleep 0.1
done
PIDS=("${PIDS[@]/${C_SRV[3]:-}}")
ff_retries=$(grep -c 'fetch retry' "$OUT/serve-c3.log" 2>/dev/null || true)
ff_late=$(grep -c 'G9E_LATE_OK\|G9E_LATE_FAIL' "$OUT/guest-c3.log" 2>/dev/null || true)
sleep 5   # the guest must REMAIN stalled (no late completion with the serve dead)
ff_late_after=$(grep -c 'G9E_LATE_OK\|G9E_LATE_FAIL' "$OUT/guest-c3.log" 2>/dev/null || true)
ff_vmm_alive=0; kill -0 "${C_FC[3]:-}" 2>/dev/null && ff_vmm_alive=1
ff_ok=1; ff_why=""
[[ $ff_serve_dead = 1 && ${ff_rc:-0} != 0 ]] || { ff_ok=0; ff_why="serve did not die loud (dead=$ff_serve_dead rc=${ff_rc:-running})"; }
[[ $ff_retries -ge 3 ]] || { ff_ok=0; ff_why="$ff_why retries=$ff_retries (want the 250ms/1s/4s schedule, >= 3)"; }
[[ $ff_late = 0 && $ff_late_after = 0 ]] || { ff_ok=0; ff_why="$ff_why G9E_LATE_* printed with a dead fabric (fabricated pages?!)"; }
[[ $ff_vmm_alive = 1 ]] || { ff_ok=0; ff_why="$ff_why c3 VMM died instead of stalling"; }
grep -qiE 'mismatch|missing|curl' "$OUT/serve-c3.log" || { ff_ok=0; ff_why="$ff_why no loud error in the serve log"; }
if [[ $ff_ok = 1 ]]; then
  ok f1_proxy_kill_bounded "(peer B proxy stopped mid-run: fetch retried on the 250ms/1s/4s schedule ($ff_retries retries), then the serve died LOUD (exit ${ff_rc}) and c3's vCPU stalled on the dead uffd queue — an operational stall, never fabricated page content)"
else
  bad f1_proxy_kill_bounded "($ff_why)"
fi

# =================================================================================
# 8. F2 — serve kill -9 under c2's late touch (9d F2's shape on the fetch
# path): stall, no fabricated content, VMM alive.
# =================================================================================
log "F2: kill -9 c2's serve; its late touch must stall, never fabricate"
kill -9 "${C_SRV[2]:-}" 2>/dev/null || true
wait "${C_SRV[2]:-}" 2>/dev/null || true
PIDS=("${PIDS[@]/${C_SRV[2]:-}}")
echo "GO2 2" > "$OUT/inst/c2/fifo"
sleep 10
sd_late=$(grep -c 'G9E_LATE_OK\|G9E_LATE_FAIL' "$OUT/guest-c2.log" 2>/dev/null || true)
sd_vmm_alive=0; kill -0 "${C_FC[2]:-}" 2>/dev/null && sd_vmm_alive=1
sd_ok=1; sd_why=""
[[ $sd_late = 0 ]] || { sd_ok=0; sd_why="G9E_LATE_* printed with a dead serve (fabricated pages?!)"; }
[[ $sd_vmm_alive = 1 ]] || { sd_ok=0; sd_why="$sd_why c2 VMM died instead of stalling"; }
if [[ $sd_ok = 1 ]]; then
  ok f2_serve_kill_stall "(serve kill -9 -> c2's next cold fault blocks its vCPU on the dead uffd queue — an operational stall, never fabricated page content)"
else
  bad f2_serve_kill_stall "($sd_why)"
fi

# =================================================================================
# 9. F3 — torn artifact: prefix intact, EVERY chunk record's payload flipped.
# c4's pre-warm succeeds; its first fetch-on-miss dies LOUD on verification;
# the guest never verifies; nothing is adopted. The tearing walk is
# artifact-layout-aware (v1 fixed-stride / v2 lengths table, Phase 20 F2).
# =================================================================================
log "F3: torn artifact — child c4's first fetch-on-miss must die loud"
python3 - "$OUT/store-parent/snap-$ART_MHASH" "$OUT/store-parent/torn-snap-$ART_MHASH" <<'PYEOF'
import sys, struct
src, dst = sys.argv[1], sys.argv[2]
data = bytearray(open(src, 'rb').read())
n = 0
if data[:8] == b'avsnp2\0\0':
    # artifact-v2 (Phase 20 F2): magic(8) ‖ mman ‖ mtail ‖ le32 count ‖
    # count x le32 lens ‖ verbatim (variable-length) records. Tear every
    # record's body, leaving mman/mtail/lengths intact so the serve's
    # startup parse + pre-warm succeed and the first fetch-on-miss dies
    # on verification — the v1 arm's semantics exactly.
    base = 8
    mlen = 16 + struct.unpack('<I', data[base+4:base+8])[0]
    tlen = 16 + struct.unpack('<I', data[base+mlen+4:base+mlen+8])[0]
    toff = base + mlen + tlen
    count = struct.unpack('<I', data[toff:toff+4])[0]
    lens = [struct.unpack('<I', data[toff+4+4*i:toff+8+4*i])[0] for i in range(count)]
    off = toff + 4 + 4*count
    for ln in lens:
        # body region: [16 + 1 + tag_len, ln - 8); flip its midpoint byte.
        tag_len = data[off + 8]
        lo, hi = off + 17 + tag_len, off + ln - 9
        if lo <= hi:
            data[(lo + hi) // 2] ^= 0xFF
            n += 1
        off += ln
else:
    # v1: mman ‖ mtail ‖ fixed-length chunk records (4126B stride).
    mlen = 16 + struct.unpack('<I', data[4:8])[0]
    tlen = 16 + struct.unpack('<I', data[mlen+4:mlen+8])[0]
    hdr = mlen + tlen
    CHUNK_RECORD_LEN = 4126
    off = hdr
    while off + CHUNK_RECORD_LEN <= len(data):
        data[off + 100] ^= 0xFF   # inside the chunk payload (tag/body region)
        n += 1
        off += CHUNK_RECORD_LEN
open(dst, 'wb').write(bytes(data))
print(f'TORN_RECORDS={n}')
PYEOF
chmod o+r "$OUT/store-parent/torn-snap-$ART_MHASH"
run_fc_child 4 "$OUT/memstore-c4" "$PROXY_A" "http://$ORIGIN_IP:$ORIGIN_PORT/torn-snap-$ART_MHASH"
tn_serve_dead=0; tn_rc=""
for _ in $(seq 300); do   # up to 30 s
  if ! kill -0 "${C_SRV[4]:-}" 2>/dev/null; then
    wait "${C_SRV[4]:-}" 2>/dev/null || tn_rc=$?
    tn_serve_dead=1; break
  fi
  sleep 0.1
done
PIDS=("${PIDS[@]/${C_SRV[4]:-}}")
sleep 5
tn_verify=$(grep -c 'G9E_VERIFY_OK' "$OUT/guest-c4.log" 2>/dev/null || true)
tn_mismatch=$(grep -ciE 'mismatch' "$OUT/serve-c4.log" 2>/dev/null || true)
tn_adopted=$(grep -c 'fetch batch' "$OUT/serve-c4.log" 2>/dev/null || true)
tn_vmm_alive=0; kill -0 "${C_FC[4]:-}" 2>/dev/null && tn_vmm_alive=1
tn_ok=1; tn_why=""
[[ $tn_serve_dead = 1 && ${tn_rc:-0} != 0 ]] || { tn_ok=0; tn_why="serve did not die loud (dead=$tn_serve_dead rc=${tn_rc:-running})"; }
[[ $tn_mismatch -ge 1 ]] || { tn_ok=0; tn_why="$tn_why no 'mismatch' error in the serve log"; }
[[ $tn_adopted = 0 ]] || { tn_ok=0; tn_why="$tn_why a torn batch was adopted ($tn_adopted fetch batch lines)"; }
[[ $tn_verify = 0 ]] || { tn_ok=0; tn_why="$tn_why c4 verified against a torn artifact"; }
[[ $tn_vmm_alive = 1 ]] || { tn_ok=0; tn_why="$tn_why c4 VMM died instead of stalling"; }
if [[ $tn_ok = 1 ]]; then
  ok f3_torn_artifact "(every chunk record torn, prefix intact: pre-warm succeeded, the first fetch-on-miss failed frame/checksum verification, the serve died LOUD (exit ${tn_rc}), zero batches adopted, c4 never verified — content is never fabricated)"
else
  bad f3_torn_artifact "($tn_why)"
fi

# --- check: parent_unaffected ------------------------------------------------------
MPACK_POST=$(stat -c %s "$OUT/store-parent/mem.pack" 2>/dev/null || echo 0)
if [[ $MPACK_POST = "$MPACK_PRE" ]]; then
  ok parent_unaffected "(parent store's mem.pack byte-frozen at ${MPACK_PRE}B since split+export — remote serves adopt into target stores only)"
else
  bad parent_unaffected "(parent mem.pack grew across remote serving ($MPACK_PRE -> $MPACK_POST))"
fi

# --- teardown + leftover verification -----------------------------------------------
log "stopping guests, daemons, and serve processes"
for k in 1 2 3 4; do
  kill_pid "${C_FC[$k]:-}" 2>/dev/null || true
  kill_pid "${C_NY[$k]:-}" 2>/dev/null || true
  kill_pid "${C_SRV[$k]:-}" 2>/dev/null || true
done
kill_pid "$P_FC"
kill_pid "$P_NY"
PIDS=()
sleep 0.5
leftover=$(pgrep -af "$OUT/.*\.sock" || true)
if [[ -n $leftover ]]; then
  echo "G9E_LEFTOVER processes after teardown:" >&2
  echo "$leftover" >&2
  pkill -9 -f "$OUT/.*\.sock" 2>/dev/null || true
  bad leftover_processes "($leftover)"
else
  echo "G9E_LEFTOVER none"
  ok leftover_processes "(none)"
fi
for c in gate9e-scheduler gate9e-peer-a gate9e-peer-b gate9e-origin; do
  docker rm -f "$c" >/dev/null 2>&1 || true
done

# =================================================================================
# Regression block
# =================================================================================
if [[ $REGRESS = 1 ]]; then
log "regression r1: scripts/gate9d-fc-memcow.sh (43 checks)"
r1_ok=0
# Child gates own and recreate their OUT; isolate it from this gate's logs.
if OUT="$OUT/r1-gate9d" P0="$P0" bash "$ROOT/scripts/gate9d-fc-memcow.sh" > "$OUT/r1-gate9d.log" 2>&1; then
  grep -q 'GATE9D_PASS (43 checks' "$OUT/r1-gate9d.log" && r1_ok=1
fi
if [[ $r1_ok = 1 && -z $(grep '^GATE9D_FAIL' "$OUT/r1-gate9d.log") ]]; then
  ok r1_gate9d "(gate9d: $(grep -oE 'GATE9D_PASS \(43 checks[^)]*\)' "$OUT/r1-gate9d.log" | head -1))"
else
  bad r1_gate9d "(see $OUT/r1-gate9d.log: $(grep '^GATE9D_FAIL' "$OUT/r1-gate9d.log" | head -3 | tr '\n' '|')"
fi

log "regression r2: scripts/gate9c-firecracker.sh (44 checks)"
r2_ok=0
if OUT="$OUT/r2-gate9c" P0="$P0" bash "$ROOT/scripts/gate9c-firecracker.sh" > "$OUT/r2-gate9c.log" 2>&1; then
  grep -q 'GATE9C_PASS (44 checks' "$OUT/r2-gate9c.log" && r2_ok=1
fi
if [[ $r2_ok = 1 && -z $(grep '^GATE9C_FAIL' "$OUT/r2-gate9c.log") ]]; then
  ok r2_gate9c "(gate9c unmodified: $(grep -oE 'GATE9C_PASS \(44 checks[^)]*\)' "$OUT/r2-gate9c.log" | head -1))"
else
  bad r2_gate9c "(see $OUT/r2-gate9c.log: $(grep '^GATE9C_FAIL' "$OUT/r2-gate9c.log" | head -3 | tr '\n' '|')"
fi

log "regression r3: cargo test -p agentvfs (>=750 minimum; last exact pin 750)"
r3_total=0
if ( cd "$ROOT" && cargo test -p agentvfs ) > "$OUT/r3-cargo-test.log" 2>&1; then
  r3_total=$(grep -oE 'test result: ok\. [0-9]+ passed' "$OUT/r3-cargo-test.log" \
             | grep -oE '[0-9]+' | paste -sd+ | bc)
fi
echo "  r3 cargo test total passed: ${r3_total:-0} (minimum 750)" >&2
if [[ ${r3_total:-0} -ge 750 ]]; then
  ok r3_cargo_test "($r3_total tests passed across all targets; minimum 750)"
else
  bad r3_cargo_test "(got ${r3_total:-0} passed, require >= 750 — see $OUT/r3-cargo-test.log)"
fi

log "regression r4: cargo clippy --workspace --locked -- -D warnings"
if ( cd "$ROOT" && cargo clippy --workspace --locked -- -D warnings ) > "$OUT/r4-clippy.log" 2>&1; then
  ok r4_clippy
else
  bad r4_clippy "(see $OUT/r4-clippy.log)"
  tail -20 "$OUT/r4-clippy.log" >&2 || true
fi

log "regression r5: firecracker vmm unit tests (fs / vhost_user / transport / persist)"
r5_ok=1; r5_why=""
for scope in devices::virtio::fs devices::virtio::vhost_user devices::virtio::transport; do
  safe=${scope//::/_}
  if ( cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" \
         cargo test -p vmm --lib "$scope" ) > "$OUT/r5-vmm-test-$safe.log" 2>&1; then
    echo "  r5 scope $scope: $(grep -oE 'test result: ok\. [0-9]+ passed' "$OUT/r5-vmm-test-$safe.log" | tail -1)" >&2
  else
    r5_ok=0; r5_why="$r5_why $scope(FAIL — $OUT/r5-vmm-test-$safe.log)"
    tail -20 "$OUT/r5-vmm-test-$safe.log" >&2 || true
  fi
done
# persist scope: the stage-3 tests must pass; the scope's only failures may be
# the known tap-EPERM environmental ones (the same class 9c excluded — this
# host cannot create TAP devices unprivileged).
( cd "$FC_DIR" && LIBRARY_PATH="$FC_DIR/build/seccomp-shim${LIBRARY_PATH:+:$LIBRARY_PATH}" \
    cargo test -p vmm --lib persist ) > "$OUT/r5-vmm-test-persist.log" 2>&1 || true
r5_persist_failed=$(grep -E '^test .* FAILED$' "$OUT/r5-vmm-test-persist.log" | sed 's/^test //;s/ \.\.\. FAILED$//' | sort)
r5_persist_failed_expected="device_manager::pci_mngr::tests::test_device_manager_persistence
device_manager::persist::tests::test_device_manager_persistence
devices::virtio::net::persist::tests::test_persistence
devices::virtio::persist::tests::test_net_over_mmiotransport_persistence
persist::tests::test_microvm_state_snapshot"
r5_persist_stage3=1
for t in persist::tests::test_create_guest_memory persist::tests::test_create_guest_memory_with_fs_devices persist::tests::test_send_uffd_handshake; do
  grep -qE "^test $t \.\.\. ok$" "$OUT/r5-vmm-test-persist.log" || { r5_persist_stage3=0; r5_why="$r5_why stage3-test-missing:$t"; }
done
r5_persist_tap_only=1
if [[ $r5_persist_failed != "$r5_persist_failed_expected" ]]; then
  r5_persist_tap_only=0
  r5_why="$r5_why persist-failures-not-exactly-tap-EPERM(got: $(echo "$r5_persist_failed" | tr '\n' ','))"
fi
echo "  r5 scope persist: $(grep -oE 'test result: (ok|FAILED)\. [0-9]+ passed' "$OUT/r5-vmm-test-persist.log" | tail -1) (failures only tap-EPERM: $r5_persist_tap_only)" >&2
[[ $r5_persist_stage3 = 1 && $r5_persist_tap_only = 1 ]] || r5_ok=0
if [[ $r5_ok = 1 ]]; then
  ok r5_fc_unit_tests "(devices::virtio::fs + vhost_user + transport green; persist scope: the stage-3 tests pass and its only failures are the known tap-EPERM environmental ones (5, named — this host cannot create TAP devices unprivileged, the class 9c excluded))"
else
  bad r5_fc_unit_tests "($r5_why )"
fi
fi # REGRESS

summary
