#!/bin/bash
# p45 — memsnap release-vs-debug split A/B (baselines-config.md §4ad).
#
# The harness's recorded split/dump_us baselines were all produced by the
# DEBUG memsnap binary (adapters_fc.py hardcoded target/debug until the §4ad
# flip). This spike measures the same split mechanism from both build
# profiles on a synthetic 4 GiB full-resident "guest RAM" shape (the
# mincore-resident Diff case: every page present), and gates on byte-identical
# manifests across the two binaries.
#
# Fixture (deterministic, seed 42): 4 GiB = ~1 GiB unique random 4 MiB slots
# + ~1 GiB present-but-zero slots + ~2 GiB of a 64 MiB pattern repeated 64x;
# mem2 = mem0 with ~400 MiB of the unique slots re-randomized (the "next
# checkpoint" dirty set); 8 MiB vmstate blob.
#
# Legs per binary: full split (fresh store) -> M0; incremental on the
# unchanged file (parent M0) -> must equal M0; incremental on mem2 -> M2.
# Plus release hash-thread scaling 1 vs 8 on the full leg.
#
# usage: OUT=<dir> bash scripts/spike/p45-memsnap-release-ab.sh
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT=${OUT:-$ROOT/out/p45-memsnap-release-ab}
mkdir -p "$OUT"
DBG=$ROOT/target/debug/memsnap
REL=$ROOT/target/release/memsnap
for b in "$DBG" "$REL"; do
  [ -x "$b" ] || { echo "missing $b — cargo build [-—release] -p agentvfs --bin memsnap" >&2; exit 1; }
done
MEM0=$OUT/mem0.bin
MEM2=$OUT/mem2.bin
VMS=$OUT/vmstate.bin

if [ ! -f "$MEM0" ]; then
  dd if=/dev/urandom of="$OUT/pat64.bin" bs=1M count=64 status=none
  for i in $(seq 1 64); do cat "$OUT/pat64.bin"; done > "$MEM0"
  python3 - "$OUT" <<'EOF'
import random, sys
out = sys.argv[1]
random.seed(42)
size = 4096 * 1024 * 1024
gran = 4 * 1024 * 1024
slots = list(range(size // gran))
random.shuffle(slots)
uniq, zeros = slots[:256], slots[256:512]          # 1 GiB unique, 1 GiB zero
with open('/dev/urandom', 'rb') as u, open(out + '/mem0.bin', 'r+b') as f:
    for o in uniq:
        f.seek(o * gran); f.write(u.read(gran))
with open(out + '/mem0.bin', 'r+b') as f:
    z = bytes(gran)
    for o in zeros:
        f.seek(o * gran); f.write(z)
with open(out + '/unique_slots.txt', 'w') as fh:
    fh.write(' '.join(map(str, uniq)))
EOF
fi
if [ ! -f "$MEM2" ]; then
  cp "$MEM0" "$MEM2"
  python3 - "$OUT" <<'EOF'
import sys
out = sys.argv[1]
gran = 4 * 1024 * 1024
with open(out + '/unique_slots.txt') as fh:
    uniq = [int(x) for x in fh.read().split()]
with open('/dev/urandom', 'rb') as u, open(out + '/mem2.bin', 'r+b') as f:
    for o in uniq[:100]:                            # ~400 MiB dirty set
        f.seek(o * gran); f.write(u.read(gran))
EOF
fi
[ -f "$VMS" ] || dd if=/dev/urandom of="$VMS" bs=1M count=8 status=none

run_split() { # <bin> <store> <memfile> <extra...> -> "ms manifest" (fresh store)
  local bin=$1 store=$2 mem=$3; shift 3
  rm -rf "$store"; mkdir -p "$store"
  printf '2\n' > "$store/version"   # pack layout, uncompressed (harness default)
  local t0 t1 h
  t0=$(date +%s%N)
  h=$("$bin" split --firecracker --mem-file "$mem" --vmstate "$VMS" \
        --store "$store" --fs-root none "$@" 2>"$store.stderr")
  t1=$(date +%s%N)
  [ -n "$h" ] || { echo "P45_FAIL split ($bin): $(cat "$store.stderr")" | tee -a "$OUT/summary.txt"; exit 1; }
  echo "$(( (t1-t0)/1000000 )) $h"
}
split_inc() { # <bin> <store> <memfile> <parent> -> "ms manifest" (keeps store)
  local bin=$1 store=$2 mem=$3 parent=$4
  local t0 t1 h
  t0=$(date +%s%N)
  h=$("$bin" split --firecracker --mem-file "$mem" --vmstate "$VMS" \
        --store "$store" --fs-root none --incremental --parent-manifest "$parent" 2>>"$store.stderr")
  t1=$(date +%s%N)
  [ -n "$h" ] || { echo "P45_FAIL split-inc ($bin): $(cat "$store.stderr")" | tee -a "$OUT/summary.txt"; exit 1; }
  echo "$(( (t1-t0)/1000000 )) $h"
}

echo "binary leg wall_ms manifest" | tee "$OUT/summary.txt"
declare -A M0 M2
FAIL=0
for name in debug release; do
  bin=$DBG; [ "$name" = release ] && bin=$REL
  store=$OUT/store-$name
  read -r ms h <<< "$(run_split "$bin" "$store" "$MEM0")"
  echo "$name full $ms $h" | tee -a "$OUT/summary.txt"
  M0[$name]=$h
  read -r ms h2 <<< "$(split_inc "$bin" "$store" "$MEM0" "$h")"
  [ "$h2" = "$h" ] && v=OK || { v=MISMATCH; FAIL=1; }
  echo "$name inc-unchanged $ms $h2 (== full: $v)" | tee -a "$OUT/summary.txt"
  read -r ms h3 <<< "$(split_inc "$bin" "$store" "$MEM2" "$h")"
  echo "$name inc-dirty400M $ms $h3" | tee -a "$OUT/summary.txt"
  M2[$name]=$h3
done
for t in 1 8; do
  read -r ms h <<< "$(run_split "$REL" "$OUT/store-rel-t$t" "$MEM0" --hash-threads $t)"
  [ "$h" = "${M0[release]}" ] && v=OK || { v=MISMATCH; FAIL=1; }
  echo "release-t$t full $ms $h (== release full: $v)" | tee -a "$OUT/summary.txt"
done
[ "${M0[debug]}" = "${M0[release]}" ] && [ "${M2[debug]}" = "${M2[release]}" ] \
  && { echo "P45_PASS manifests byte-identical across debug/release" | tee -a "$OUT/summary.txt"; } \
  || { echo "P45_FAIL manifest mismatch across binaries" | tee -a "$OUT/summary.txt"; FAIL=1; }
exit $FAIL
