#!/usr/bin/env bash
# Phase 5: Runtime-owned FC callers, fs-only/live-deferred, SDK and ABBA.
# All build products, sockets, fixtures and evidence live under /mnt/disk.
set -uo pipefail
ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
B=${PHASE5_BASE:-/mnt/disk/pando-sandbox-runtime-phase5/accept5}
SHORT=${PHASE5_SHORT_ROOT:-/mnt/disk/p5t/g53}
TARGET=$B/target
EVIDENCE=$B/evidence
LOGS=$B/logs
STATUS=$B/status
TOOLS_BIN=$B/tools/bin
FIXTURE=${PHASE5_FC_FIXTURE:-/mnt/disk/pando-sandbox-runtime-phase4/build-main/fixture/runtime}
FROZEN=${PHASE5_FROZEN:-/mnt/disk/pando-sandbox-opt/p162-frozen}
FC_BIN=${FC_BIN:-$ROOT/thirdparty/firecracker/build/cargo_target/release/firecracker}
P0=${PHASE5_P0:-/mnt/disk/pando-sandbox-runtime-phase0/final0/p0}
OLD_CALLER=${PHASE5_OLD_CALLER:-/mnt/disk/pando-sandbox-runtime-phase5}
mkdir -p "$EVIDENCE" "$LOGS" "$STATUS" "$TOOLS_BIN" "$SHORT/tmp" "$TARGET"

log() { echo "[gate53 $(date +%H:%M:%S)] $*" | tee -a "$LOGS/run.log"; }
write_status() {
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >"$STATUS/$1.tsv"
  log "$1 $2 rc=$3 $4"
}
export_runtime() {
  export CARGO_TARGET_DIR=$TARGET TMPDIR=$SHORT/tmp PYTHONDONTWRITEBYTECODE=1
  export RUST_TEST_THREADS=${RUST_TEST_THREADS:-1}
  export AGENTVFS_RUNTIME=rust
  export AGENTVFS_RUNTIME_SANDBOX_BIN=$TOOLS_BIN/agentvfs-sandbox
  export AGENTVFS_RUNTIME_NYDUSD_BIN=$TOOLS_BIN/nydusd
  export AGENTVFS_RUNTIME_MEMSNAP_BIN=$TOOLS_BIN/memsnap
  export AGENTVFS_RUNTIME_FC_BIN=$FC_BIN
  export AGENTVFS_RUNTIME_FC_FIXTURE=$FIXTURE
  export AGENTVFS_RUNTIME_FC_KERNEL=$FIXTURE/vmlinuz
  export AGENTVFS_RUNTIME_FC_INITRD=$FIXTURE/irfs.cpio.gz
  export AGENTVFS_RUNTIME_SANDBOX_BASE=$SHORT/rt
  export AGENTVFS_FC_BIN=$FC_BIN AGENTVFS_FC_REQUIRE_REAL=1
  export AGENTVFS_NYDUSD_BIN=$TOOLS_BIN/nydusd
  export AGENTVFS_MEMSNAP_BIN=$TOOLS_BIN/memsnap
  export AGENTVFS_P0=$P0 AGENTVFS_FC_P0=$P0 PHASE3_P0=$P0
  export AGENTVFS_FORK_LIVE_ROOT=$SHORT/fk
  export AGENTVFS_FORK_EVIDENCE_ROOT=$SHORT/fork-evidence
  export AGENTVFS_FAMILY_WORK_ROOT=$SHORT/family
  export AGENTVFS_POOL_SHORT_ROOT=$SHORT/pool-short
  export AGENTVFS_POOL3_ROOT=$SHORT/pool3
  export AGENTVFS_GATE_SOCKET_ROOT=$SHORT/sockets
  export AGENTVFS_FC_TEST_ROOT=$SHORT/fc-tests
  export AGENTVFS_LIVE_TEST_ROOT=$SHORT/fc-live
  export AGENTVFS_SERVICE_TEST_ROOT=$SHORT/service
  export AGENTVFS_CAPTURE_TEST_ROOT=$SHORT/capture
  export AGENTVFS_PROCESS_TEST_ROOT=$SHORT/process
  mkdir -p "$AGENTVFS_FC_TEST_ROOT" "$AGENTVFS_LIVE_TEST_ROOT" \
    "$AGENTVFS_SERVICE_TEST_ROOT" "$AGENTVFS_CAPTURE_TEST_ROOT" \
    "$AGENTVFS_PROCESS_TEST_ROOT" "$SHORT/rt"
}
export_runtime

stage_preflight() {
  local missing=""
  [[ -r /dev/kvm && -w /dev/kvm ]] || missing="$missing KVM"
  [[ -r /dev/userfaultfd && -w /dev/userfaultfd ]] || missing="$missing userfaultfd"
  [[ -x $FC_BIN ]] || missing="$missing firecracker"
  [[ -f $FROZEN/p162__mem.steps.jsonl ]] || missing="$missing frozen"
  [[ -f $FIXTURE/p162__mem/boot.rafs && -d $FIXTURE/p162__mem/blobs ]] || missing="$missing fixture"
  [[ -f $OLD_CALLER/adapters_runtime_phase4.py && -f $OLD_CALLER/harness_phase4.py ]] || missing="$missing phase4-caller"
  if [[ -n $missing ]]; then
    write_status preflight BLOCKED 2 "$missing"
    return 0
  fi
  {
    echo "source_base=$(git -C "$ROOT" rev-parse HEAD)"
    echo "fixture=$FIXTURE"
    echo "frozen=$FROZEN"
    echo "short=$SHORT"
    echo "phase4_caller=$OLD_CALLER"
  } >"$EVIDENCE/preflight.env"
  sha256sum "$FIXTURE/vmlinuz" "$FIXTURE/irfs.cpio.gz" \
    "$FIXTURE/p162__mem/boot.rafs" "$FROZEN/p162__mem.steps.jsonl" \
    "$OLD_CALLER/adapters_runtime_phase4.py" "$OLD_CALLER/harness_phase4.py" \
    >"$EVIDENCE/fixture-hashes.txt"
  sha256sum "$ROOT/scripts/gate53-sandbox-runtime-phase5.sh" \
    "$ROOT/benchmarks/agent-state/adapters_runtime.py" \
    "$ROOT/benchmarks/agent-state/harness.py" \
    "$ROOT/benchmarks/agent-state/runtime_abba.py" \
    "$ROOT/src/agentvfs/src/sandbox_runtime_guest.rs" \
    >"$EVIDENCE/runner-hashes.txt"
  write_status preflight PASS 0 "fixture and Phase 4 caller hashes retained"
}

stage_build() {
  if ! cargo build -p agentvfs -p nydusd --bins --locked >"$LOGS/build.log" 2>&1; then
    write_status build FAIL 1 "see $LOGS/build.log"
    return 1
  fi
  local name
  for name in agentvfs-sandbox agentvfs-repo memsnap nydusd store_dump; do
    cp "$TARGET/debug/$name" "$TOOLS_BIN/$name.tmp" || return 1
    chmod 0555 "$TOOLS_BIN/$name.tmp" || return 1
    mv "$TOOLS_BIN/$name.tmp" "$TOOLS_BIN/$name" || return 1
  done
  cp "$FC_BIN" "$TOOLS_BIN/firecracker.tmp" && chmod 0555 "$TOOLS_BIN/firecracker.tmp" && \
    mv "$TOOLS_BIN/firecracker.tmp" "$TOOLS_BIN/firecracker" || return 1
  (cd "$TOOLS_BIN" && sha256sum agentvfs-sandbox agentvfs-repo memsnap nydusd store_dump firecracker) \
    >"$EVIDENCE/binary-hashes.txt"
  write_status build PASS 0 "independent mode-0555 tools under $TOOLS_BIN"
}

stage_unit() {
  local rc=0
  AGENTVFS_SERVICE_TEST_ROOT=$SHORT/service cargo test -p agentvfs --locked \
    --lib sandbox_runtime_guest >"$LOGS/unit-guest.log" 2>&1 || rc=1
  AGENTVFS_SERVICE_TEST_ROOT=$SHORT/service cargo test -p agentvfs --locked \
    --test sandbox_runtime_service >"$LOGS/unit-service.log" 2>&1 || rc=1
  cargo test -p agentvfs --locked --test sandbox_runtime >"$LOGS/unit-contract.log" 2>&1 || rc=1
  (cd "$ROOT/benchmarks/agent-state" && python3 runtime_adapter_test.py) \
    >"$LOGS/unit-python-runtime.log" 2>&1 || rc=1
  python3 "$ROOT/benchmarks/agent-state/fc_checkpoint_test.py" \
    >"$LOGS/unit-python-checkpoint.log" 2>&1 || rc=1
  python3 "$ROOT/benchmarks/agent-state/wedge_scan_test.py" \
    >"$LOGS/unit-python-wedge.log" 2>&1 || rc=1
  python3 "$ROOT/benchmarks/agent-state/fixture_freshness_test.py" \
    >"$LOGS/unit-python-fixture.log" 2>&1 || rc=1
  python3 "$ROOT/benchmarks/agent-state/phase0_measure_test.py" \
    >"$LOGS/unit-python-phase0.log" 2>&1 || rc=1
  if [[ $rc -eq 0 ]]; then
    write_status unit PASS 0 "guest/service/contract Rust and Python caller tests"
  else
    write_status unit FAIL "$rc" "see $LOGS/unit-*.log"
    return 1
  fi
}

stage_gate14() {
  local rc=0
  OUT=$B/gate14 GATE14_FROZEN=$FROZEN GATE14_SKIP_REGRESSION=1 \
    GATE14_RUNS=1 GATE14_VERIF=0 GATE14_INSTANCES=p162__mem \
    GATE14_ARMS=agentvfs-fc GATE14_SHAPES=linear,reset,fanout \
    bash "$ROOT/scripts/gate14-agent-state-matrix.sh" >"$LOGS/gate14.log" 2>&1 || rc=1
  AGENTVFS_RUNTIME_CAPTURE=fs_only AGENTVFS_RUNTIME_SANDBOX_BASE=$SHORT/rt-fs \
    AGENTSTATE_WAIT_DONE_TIMEOUT_S=300 python3 "$ROOT/benchmarks/agent-state/harness.py" \
    --adapter agentvfs-fc --instance p162__mem --shape reset --frozen "$FROZEN" \
    --out-dir "$B/fs-only" >"$LOGS/fs-only.log" 2>&1 || rc=1
  rm -rf "$B/cumulative" "$B/cumulative-store"
  AS_CUMULATIVE=1 AS_CUMULATIVE_STORE=$B/cumulative-store \
    AGENTVFS_RUNTIME_SANDBOX_BASE=$SHORT/rt-cumulative \
    AGENTSTATE_WAIT_DONE_TIMEOUT_S=300 python3 "$ROOT/benchmarks/agent-state/harness.py" \
    --adapter agentvfs-fc --instance p162__mem --shape linear --frozen "$FROZEN" \
    --out-dir "$B/cumulative" --cumulative >"$LOGS/cumulative.log" 2>&1 || rc=1
  B="$B" python3 - <<'PY' >"$LOGS/gate14-verify.log" 2>&1 || rc=1
import csv, json, os, pathlib
base = pathlib.Path(os.environ['B'])
errors = []
checks = 0
for shape in ('linear', 'reset', 'fanout'):
    cell = base / 'gate14/run1' / f'p162__mem.agentvfs-fc.{shape}'
    summary = json.loads((cell / 'summary.json').read_text())
    checks += 1
    if not summary['completeness']['ok'] or summary['rc_validation']['unexpected']:
        errors.append(f'{shape}: workload validation failed')
    config = json.loads((cell / 'run/runtime-config.json').read_text())
    if config['mem']['capture'] != 'live_deferred':
        errors.append(f'{shape}: not live_deferred')
    requests = [json.loads(line) for line in (cell / 'run/runtime-requests.jsonl').read_text().splitlines()]
    kinds = [row['request']['body']['kind'] for row in requests]
    if 'guest_run' not in kinds or 'checkpoint' in kinds:
        errors.append(f'{shape}: caller bypassed guest_run: {kinds}')
    guest = next(row['response']['receipt'] for row in requests
                 if row['request']['body']['kind'] == 'guest_run')
    events = guest['events']
    if not events or any(event.get('error') or not event['responded'] for event in events):
        errors.append(f'{shape}: guest event failure')
    if (cell / 'run/prepare-baseline.json').exists():
        errors.append(f'{shape}: legacy file baseline present')
    if shape == 'reset' and guest['log_truncations'] != 3:
        errors.append(f'reset: expected three log truncation resets: {guest["log_truncations"]}')
    if shape == 'fanout':
        children = guest['children']
        if len(children) != 8 or any(not c['done'] or not c['stopped'] or c.get('stop_error') for c in children):
            errors.append('fanout: child completion/cleanup failed')
    teardown = json.loads((cell / 'run/runtime-teardown.json').read_text())
    if teardown['leaked_processes'] or not teardown['python_watcher'] is False:
        errors.append(f'{shape}: leak or Python watcher')
cell = base / 'fs-only/p162__mem.agentvfs-fc.reset'
summary = json.loads((cell / 'summary.json').read_text())
if not summary['completeness']['ok'] or summary['rc_validation']['unexpected']:
    errors.append('fs_only: workload validation failed')
config = json.loads((cell / 'run/runtime-config.json').read_text())
if config['mem'] != {'capture': 'fs_only'}:
    errors.append('fs_only: typed config mismatch')
requests = [json.loads(line) for line in (cell / 'run/runtime-requests.jsonl').read_text().splitlines()]
guest = next(row['response']['receipt'] for row in requests
             if row['request']['body']['kind'] == 'guest_run')
rollbacks = [event for event in guest['events'] if event['verb'] == 'rollback']
if len(rollbacks) != 3 or any(event['receipt']['kind'] != 'rollback' or
                             event['receipt']['mode'] != 'inplace' for event in rollbacks):
    errors.append('fs_only: expected three in-place rollback receipts')
if any(event['receipt'].get('manifest') is not None for event in guest['events']
       if event['verb'] == 'checkpoint'):
    errors.append('fs_only: memory manifest present')
cell = base / 'cumulative/p162__mem.agentvfs-fc.linear'
rows = list(csv.DictReader((base / 'cumulative/cumulative.csv').open()))
requests = [json.loads(line) for line in (cell / 'run/runtime-requests.jsonl').read_text().splitlines()]
guest = next(row['response']['receipt'] for row in requests
             if row['request']['body']['kind'] == 'guest_run')
for event in guest['events']:
    row = next((row for row in rows if row['seq'] == str(event['seq'])), None)
    if row is None:
        errors.append(f'cumulative: seq {event["seq"]} missing')
        continue
    for field, key in (('total_store_bytes', 'store_bytes_total'),
                       ('fs_store_bytes', 'fs_store_bytes'),
                       ('mem_store_bytes', 'mem_store_bytes')):
        if int(row[field]) != event[key]:
            errors.append(f'cumulative: seq {event["seq"]} {field} mismatch')
result = {'ok': not errors, 'errors': errors, 'live_shapes': ['linear', 'reset', 'fanout'],
          'parentless_live_root': True, 'python_watcher': False,
          'fs_only_reset': True, 'fs_only_in_place_rollbacks': len(rollbacks),
          'cumulative_receipt_samples': True}
(base / 'evidence/gate14-check.json').write_text(json.dumps(result, indent=2) + '\n')
print(json.dumps(result, indent=2))
raise SystemExit(1 if errors else 0)
PY
  if [[ $rc -eq 0 ]] && grep -q GATE14_PASS "$LOGS/gate14.log"; then
    write_status gate14 PASS 0 "Runtime linear/reset/fanout, fs-only reset and cumulative"
  else
    write_status gate14 FAIL "${rc:-1}" "see $LOGS/gate14*.log and $LOGS/fs-only.log"
    return 1
  fi
}

stage_sdk() {
  local rc=0
  OUT=$B/gate47 AGENTVFS_REPO_BIN=$TOOLS_BIN/agentvfs-repo \
    bash "$ROOT/scripts/gate47-protocol-hardening.sh" >"$LOGS/gate47.log" 2>&1 || rc=1
  if [[ ${PHASE5_GATE47_ONLY:-0} != 1 ]]; then
    OUT=$B/gate48 AGENTVFS_REPO_BIN=$TOOLS_BIN/agentvfs-repo GATE48_SKIP_RUST_FULL=1 \
      bash "$ROOT/scripts/gate48-automatic-commit-boundary.sh" >"$LOGS/gate48.log" 2>&1 || rc=1
  fi
  if [[ $rc -eq 0 ]] && grep -q GATE47_PASS "$LOGS/gate47.log" && grep -q GATE48_PASS "$LOGS/gate48.log"; then
    write_status sdk PASS 0 "gate47 full Rust/clippy; gate48 SDK and 10 dogfoods"
  else
    write_status sdk FAIL "$rc" "see $LOGS/gate47.log and $LOGS/gate48.log"
    return 1
  fi
}

stage_abba() {
  local compat=$B/abba-compat
  rm -rf "$compat" "$B/abba"
  mkdir -p "$compat/benchmarks/agent-state" "$compat/benchmarks/trajectory-gen/frozen"
  local sibling sibling_base
  for sibling in "$ROOT/benchmarks"/*; do
    sibling_base=$(basename "$sibling")
    [[ $sibling_base == agent-state || $sibling_base == trajectory-gen ]] && continue
    [[ -d $sibling ]] && ln -s "$sibling" "$compat/benchmarks/$sibling_base"
  done
  ln -s "$ROOT/baselines" "$compat/baselines"
  ln -s "$ROOT/thirdparty" "$compat/thirdparty"
  cp "$OLD_CALLER/harness_phase4.py" "$compat/benchmarks/agent-state/harness.py"
  cp "$OLD_CALLER/adapters_runtime_phase4.py" "$compat/benchmarks/agent-state/adapters_runtime.py"
  local entry base
  for entry in "$ROOT/benchmarks/agent-state"/*; do
    base=$(basename "$entry")
    [[ $base == harness.py || $base == adapters_runtime.py || $base == __pycache__ ]] && continue
    if [[ -f $entry && $base == *.py ]]; then
      cp "$entry" "$compat/benchmarks/agent-state/$base"
    else
      ln -s "$entry" "$compat/benchmarks/agent-state/$base"
    fi
  done
  if ! python3 "$ROOT/benchmarks/agent-state/runtime_abba.py" \
      --repo "$ROOT" --baseline-repo "$compat" --out "$B/abba" \
      --instance p162__mem --frozen "$FROZEN" --shapes linear,reset,fanout \
      --timeout "${PHASE5_ABBA_CELL_TIMEOUT:-300}" >"$LOGS/abba.log" 2>&1; then
    write_status abba FAIL 1 "see $LOGS/abba.log"
    return 1
  fi
  write_status abba PASS 0 "A1/B1/B2/A2 same-binary caller comparison"
}

stage_inherited() {
  local rc=0
  local inherited_stages=${PHASE5_INHERITED_STAGES:-preflight build driver fault recovery legacy fs_only}
  PHASE3_BASE=${PHASE5_INHERITED_BASE:-/mnt/disk/i5} PHASE3_SHORT_ROOT=${PHASE5_INHERITED_SHORT_ROOT:-/mnt/disk/i} FC_BIN=$FC_BIN \
    PHASE3_P0=$P0 PHASE3_LEGACY_GATES=${PHASE5_LEGACY_GATES:-gate9c,gate9d,gate9e,gate10,gate12,gate31,gate35,gate31-process,gate38} \
    bash "$ROOT/scripts/gate52-sandbox-runtime-phase3.sh" \
    $inherited_stages >"$LOGS/inherited.log" 2>&1 || rc=1
  if [[ $rc -eq 0 ]]; then
    write_status inherited PASS 0 "gate52 driver/fault/recovery/legacy/fs_only"
  else
    write_status inherited FAIL "$rc" "see $LOGS/inherited.log and ${PHASE5_INHERITED_BASE:-/mnt/disk/i5}/status"
    return 1
  fi
}

stage_selftest() {
  local rc=0
  (cd "$TOOLS_BIN" && sha256sum -c "$EVIDENCE/binary-hashes.txt") \
    >"$LOGS/selftest-hashes.log" 2>&1 || rc=1
  local fake=$B/selftest-fake
  rm -rf "$fake" && mkdir -p "$fake/status"
  printf 'unit\tFAIL\t1\tintentional\n' >"$fake/status/unit.tsv"
  PHASE5_BASE=$fake bash "$ROOT/scripts/gate53-sandbox-runtime-phase5.sh" summary \
    >"$LOGS/selftest-negative.log" 2>&1 && rc=1
  python3 - "$fake/evidence/phase5-acceptance-summary.json" <<'PY' >>"$LOGS/selftest-negative.log" 2>&1 || rc=1
import json, sys
summary = json.load(open(sys.argv[1]))
assert summary['phase5_claimed'] is False
assert summary['blockers']
PY
  if [[ $rc -eq 0 ]]; then
    write_status selftest PASS 0 "binary hashes and negative summary"
  else
    write_status selftest FAIL "$rc" "see $LOGS/selftest-*.log"
    return 1
  fi
}

stage_summary() {
  B="$B" python3 - <<'PY'
import json, os, pathlib
base = pathlib.Path(os.environ['B'])
evidence = base / 'evidence'
required = ('preflight', 'build', 'unit', 'gate14', 'sdk', 'abba', 'inherited', 'selftest')
stages = {}
blockers = []
for name in required:
    path = base / 'status' / f'{name}.tsv'
    if not path.exists():
        blockers.append(f'{name}: missing')
        continue
    fields = path.read_text().strip().split('\t', 3)
    stages[name] = {'status': fields[1], 'rc': int(fields[2]), 'detail': fields[3]}
    if fields[1] != 'PASS':
        blockers.append(f'{name}: {fields[1]} {fields[3]}')
def load(name):
    path = evidence / name
    return json.loads(path.read_text()) if path.exists() else None
gate14 = load('gate14-check.json')
abba_path = base / 'abba/evidence/abba-summary.json'
abba = json.loads(abba_path.read_text()) if abba_path.exists() else None
if not gate14 or not gate14.get('ok'):
    blockers.append('gate14 evidence missing or failed')
if not abba or not abba.get('abba_ok'):
    blockers.append('ABBA evidence missing or failed')
summary = {
    'schema_version': 'phase5-acceptance-v1',
    'stages': stages, 'gate14': gate14, 'abba': abba,
    'ownership': {'python_lifecycle': False, 'python_watcher': False,
                  'guest_host_end': 'rust', 'legacy_post_verb_runtime_path': False},
    'correctness_ok': not blockers,
    'phase5_claimed': not blockers,
    'phase4_claimed': True,
    'blockers': blockers,
}
evidence.mkdir(parents=True, exist_ok=True)
(evidence / 'phase5-acceptance-summary.json').write_text(json.dumps(summary, indent=2) + '\n')
lines = ['# Phase 5 acceptance', '', f'Claimed: {summary["phase5_claimed"]}', '',
         f'Blockers: {len(blockers)}']
lines += [f'- {blocker}' for blocker in blockers]
(evidence / 'phase5-acceptance-summary.md').write_text('\n'.join(lines) + '\n')
print(json.dumps({'phase5_claimed': summary['phase5_claimed'], 'blockers': blockers}, indent=2))
raise SystemExit(1 if blockers else 0)
PY
}

stages=()
run_all=0
if [[ $# -eq 0 || ${1:-} == all ]]; then
  run_all=1
  stages=(preflight build unit gate14 sdk abba inherited selftest)
else
  stages=("$@")
fi
rc=0
for stage in "${stages[@]}"; do
  case $stage in
    preflight|build|unit|gate14|sdk|abba|inherited|selftest|summary) ;;
    *) log "unknown stage $stage"; exit 2 ;;
  esac
  if [[ $stage == summary ]]; then
    stage_summary || rc=1
  else
    "stage_$stage" || rc=1
  fi
done
if [[ $run_all -eq 1 && " ${stages[*]} " != *" summary "* ]]; then
  stage_summary || rc=1
fi
exit "$rc"
