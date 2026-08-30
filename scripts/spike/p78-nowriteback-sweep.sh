#!/usr/bin/env bash
# p78 consumer sweep (§4bo): the §4bg-pattern certification for the
# memo+defer default flips AND the no_writeback pricing, in two postures:
#   POSTURE=a — the new defaults (pristine env; certifies §4bn)
#   POSTURE=b — the new defaults + AGENTVFS_NO_WRITEBACK=1 (the flip
#               candidate's blast radius; §4bk's A/B measured the dig, this
#               measures the consumers)
#
# Components per posture (serial; each skips completed cells):
#   1. fsdig8 reset + fanout census cells (engagement proof per daemon
#      lifetime, oracles)
#   2. gate25 cross-host (content under test)
#   3. p27 redirect-rename
#   4. gate24 block-hybrid (6/6)
#
# Usage: POSTURE=a|b bash scripts/spike/p78-nowriteback-sweep.sh
# Host must be otherwise idle; no leftover firecracker/nydusd processes.
set -euo pipefail

POSTURE="${POSTURE:?POSTURE=a|b required}"
case "$POSTURE" in a|b) ;; *) echo "POSTURE must be a or b" >&2; exit 1;; esac

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO/benchmarks/agent-state"
EXTRA_ENV=()
if [ "$POSTURE" = b ]; then
  EXTRA_ENV=(AGENTVFS_NO_WRITEBACK=1)
fi
TAG="${P78_TAG:-p78-$POSTURE}"

wait_clear() {
  # Component teardowns reap asynchronously (fanout's memsnap children exit
  # behind the cell return) — wait until the host is actually clear; fail
  # loudly after 120 s.
  for _ in $(seq 1 240); do
    # 2026-08-30 (p80): the AgentENV server is resident for the agentenv-fc
    # column and holds a warm FC pool + sandbox VMs under its own home
    # (…/aenv/…) — not ours; only agentstate-cell daemons block. Same
    # resident-server conditions as the v28-r3 gate record.
    if ! pgrep -af 'firecracker|nydusd|memsnap' | grep -v '/aenv/' | grep -q .; then
      return 0
    fi
    sleep 0.5
  done
  echo "processes still alive after 120 s" >&2
  return 1
}

wait_clear

echo "== [$TAG] 1. fsdig8 reset + fanout (census armed)"
for shape in reset fanout; do
  cell="$REPO/out/$TAG-cert/$shape"
  if [ ! -f "$cell"/*/run/rc-validation.json ]; then
    env AGENTVFS_FC_CENSUS=1 "${EXTRA_ENV[@]}" python3 harness.py \
      --adapter agentvfs-fc --instance fsdig8__pytest-5631 --shape "$shape" \
      --out-dir "$cell" >/dev/null
  fi
  python3 - "$cell" <<'EOF'
import glob, json, sys
cell = sys.argv[1]
rc = json.load(open(glob.glob(f"{cell}/*/run/rc-validation.json")[0]))
tot_flush = tot_noflush_on_flush = 0
for f in glob.glob(f"{cell}/**/census-fs-*.jsonl", recursive=True):
    last = None
    for line in open(f):
        try: o = json.loads(line)
        except json.JSONDecodeError: continue
        if o.get("type") == "snap": last = o
    if last:
        tot_flush += last.get("fs", {}).get("flush", [0])[0]
        tot_noflush_on_flush += last.get("stages", {}).get("flush.ro_noflush", [0])[0]
print(f"  {cell.split('/')[-1]}: rc_ok={rc['completeness']['ok']} "
      f"unexpected={len(rc['unexpected'])} flush_ops={tot_flush} "
      f"flush_on_noflushd={tot_noflush_on_flush} "
      f"lifetimes={len(glob.glob(f'{cell}/**/census-fs-*.jsonl', recursive=True))}")
EOF
done

echo "== [$TAG] 2. gate25 cross-host"
wait_clear
OUT=/mnt/disk/agentstate/gate25-$TAG env "${EXTRA_ENV[@]}" \
  bash "$REPO/scripts/gate25-cross-host.sh" 2>&1 | tail -3

echo "== [$TAG] 3. p27 redirect-rename"
wait_clear
OUT=/mnt/disk/agentstate/p27-$TAG env "${EXTRA_ENV[@]}" \
  bash "$REPO/scripts/spike/p27-redirect-rename.sh" 2>&1 | tail -3

echo "== [$TAG] 4. gate24 block-hybrid"
wait_clear
OUT=/mnt/disk/agentstate/gate24-$TAG env "${EXTRA_ENV[@]}" \
  bash "$REPO/scripts/gate24-block-hybrid.sh" 2>&1 | grep -E 'GATE24_(SUMMARY|VERDICT)'

echo "== [$TAG] sweep done"
