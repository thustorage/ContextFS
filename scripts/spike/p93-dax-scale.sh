#!/usr/bin/env bash
# p93 — DAX value at scale: the host-RAM economy of a fork fanout, DAX window
# vs per-guest page-cache copies (§4cf). Now that DAX is the fs-arm default
# (§4ce), this prices what the flip buys.
#
# Claim under test: at fanout, an fs-arm child that re-reads base-image
# content pays ~1x host RAM with DAX (the blobcache's file pages are
# window-mapped into every guest, Pss-shared) vs ~Nx without (each child's
# FUSE reads pull the same content into ITS OWN guest page cache — private
# memfd pages — on top of the blobcache copy the daemon still holds).
#
# Shape: fsdig8 fanout (fork f1 = 4 light children, then f2 = 4 heavy
# children; peak concurrency = parent + 4), 2+2 interleaved
# (on = AGENTVFS_FC_DAX=1 — the default flip was reverted at §4cj; off = =0). A 1 Hz sampler records,
# per live firecracker process, Pss (smaps_rollup — shared window pages
# attributed fractionally, per-guest copies at full weight) plus host
# MemAvailable/Cached. The AgentENV warm pool (/aenv/ cmdline) is excluded.
#
# Metrics reported per arm (the analyzer at the end):
#   peak Σ FC Pss (at max live-FC instants)   — the duplication view
#   MemAvailable trough vs cell start         — the system view
#   per-child served_bytes (CAS memserve)     — the checkpoint-elision echo
#   per-child store_bytes, walls, oracles     — tripwires
#
# Usage: bash scripts/spike/p93-dax-scale.sh   (host idle, no leftover FC)
set -euo pipefail

REPO="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$REPO/benchmarks/agent-state"
OUT="${OUT:-/mnt/disk/tmp/p93-dax-scale}"
mkdir -p "$OUT"
INST=fsdig8__pytest-5631

wait_clear() {
  for _ in $(seq 1 240); do
    if ! pgrep -af 'firecracker|nydusd|memsnap' | grep -v '/aenv/' | grep -q .; then
      return 0
    fi
    sleep 0.5
  done
  echo "processes still alive after 120 s" >&2
  return 1
}

# 1 Hz sampler: Σ Pss over live (non-AgentENV) firecracker processes +
# MemAvailable + Cached. JSONL, one sample per line.
sampler() { # $1 = output jsonl
  python3 - "$1" <<'PY' &
import json, os, sys, time

out = open(sys.argv[1], "w")

def fc_pss():
    total, n = 0, 0
    for pid in os.listdir("/proc"):
        if not pid.isdigit():
            continue
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as f:
                parts = f.read().split(b"\0")
            if not parts or os.path.basename(parts[0].decode(errors="replace")) != "firecracker":
                continue
            if any(b"/aenv/" in p for p in parts):
                continue  # the resident AgentENV warm pool is not ours (p80)
            with open(f"/proc/{pid}/smaps_rollup") as f:
                for line in f:
                    if line.startswith("Pss:"):
                        total += int(line.split()[1])
                        n += 1
                        break
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue
    return total, n

t0 = time.time()
while True:
    ma = ca = 0
    with open("/proc/meminfo") as f:
        for line in f:
            if line.startswith("MemAvailable:"):
                ma = int(line.split()[1])
            elif line.startswith("Cached:"):
                ca = int(line.split()[1])
    pss, n = fc_pss()
    out.write(json.dumps({"t": round(time.time() - t0, 2), "mem_avail_kb": ma,
                          "cached_kb": ca, "fc_pss_kb": pss, "fc_n": n}) + "\n")
    out.flush()
    time.sleep(1)
PY
}

wait_clear

for i in 1 2; do
  for arm in on off; do
    cell="$OUT/$arm-$i"
    if [ ! -f "$cell"/*/run/rc-validation.json ]; then
      echo "== p93 $arm-$i"
      sampler "$cell.sampler.jsonl"
      SPID=$!
      if [ "$arm" = on ]; then
        env AGENTVFS_FC_DAX=1 AGENTVFS_FC_CENSUS=1 python3 harness.py \
          --adapter agentvfs-fc --instance "$INST" --shape fanout \
          --out-dir "$cell" >/dev/null
      else
        AGENTVFS_FC_DAX=0 AGENTVFS_FC_CENSUS=1 python3 harness.py \
          --adapter agentvfs-fc --instance "$INST" --shape fanout \
          --out-dir "$cell" >/dev/null
      fi
      kill "$SPID" 2>/dev/null || true
      wait_clear
    fi
  done
done

python3 - "$OUT" <<'PY'
import glob, json, sys

out = sys.argv[1]
print(f"{'cell':<10} {'fc_n_max':>8} {'peakΣPss_GB':>11} {'troughΔMemAvail_GB':>18} "
      f"{'ΔCached_GB':>10} {'served_MB/child':>15} {'wall_s':>7} {'rc_ok':>5}")
for cell in sorted(glob.glob(f"{out}/{{on,off}}-*".replace("{on,off}", "*"))):
    if cell.endswith(".jsonl"):
        continue
    sf = cell + ".sampler.jsonl"
    try:
        samples = [json.loads(l) for l in open(sf)]
    except FileNotFoundError:
        continue
    live = [s for s in samples if s["fc_n"] > 0]
    if not live:
        continue
    nmax = max(s["fc_n"] for s in live)
    at_max = [s for s in live if s["fc_n"] == nmax]
    peak_pss = max(s["fc_pss_kb"] for s in at_max)
    avail0 = samples[0]["mem_avail_kb"]
    trough = avail0 - min(s["mem_avail_kb"] for s in samples)
    dcached = samples[-1]["cached_kb"] - samples[0]["cached_kb"]
    runs = glob.glob(f"{cell}/*/run")
    rc_ok = served = wall = None
    root = glob.glob(f"{cell}/*/summary.json")
    if runs:
        rc = json.load(open(runs[0] + "/rc-validation.json"))
        rc_ok = rc["completeness"]["ok"]
    if root:
        try:
            wall = json.load(open(root[0])).get("wall_s")
        except Exception:
            wall = None
        try:
            vd = [json.loads(l) for l in open(root[0].replace("summary.json", "verbs-detail.jsonl"))]
            kids = [k for v in vd for k in (v.get("children") or [])]
            if kids:
                served = sum(k.get("served_bytes") or 0 for k in kids) / len(kids) / 1048576
        except FileNotFoundError:
            pass
    print(f"{cell.split('/')[-1]:<10} {nmax:>8} {peak_pss/1048576:>11.2f} "
          f"{trough/1048576:>18.2f} {dcached/1048576:>10.2f} "
          f"{(f'{served:.0f}' if served is not None else '-'):>15} "
          f"{(f'{wall:.0f}' if wall else '-'):>7} {str(rc_ok):>5}")
PY
