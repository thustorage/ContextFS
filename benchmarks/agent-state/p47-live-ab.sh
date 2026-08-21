#!/usr/bin/env bash
# p47 — LIVE-SPLIT A/B (Leg 2 of the p46 live-memfd spike; the evidence leg).
#
# AGENTVFS_FC_LIVE=1 vs =0 (stock), agentvfs-fc adapter, RESET dig,
# instance pytest-dev__pytest-5631, 3+3 interleaved (the §4f single-run-noise
# rule). The reset shape is the strongest functional oracle for the
# incremental-with-parent question: its rollbacks do uffd-restores FROM
# live-taken checkpoints (memserve serves the manifest the live split
# emitted, pool claim + snapshot/load Uffd, then the dig continues) — a
# wrong present-set or a broken inheritance would surface as a restore
# failure or an rc mismatch downstream.
#
# FS ARM (default, P47_ARM=fs): AGENTVFS_FC_BLOCK unset. The live arm's RAM
# leg inside the pause becomes broker-pidfd_getfd + `memsnap split --live`
# on the guest_mem memfd; the stock arm keeps the file round-trip (Diff mem
# file → read back). Gates per cell: rc_validation ok, completeness ok,
# rollbacks functional, store-bytes accounting sane, and the per-op metrics
# (latency_us = pause window total in live mode, live_hash_us / dump_us,
# verb end-to-end, present pages).
#
# BLOCK ARM (P47_ARM=block; Leg 4a, the recorded "unrun" item): both arms
# additionally set AGENTVFS_FC_BLOCK=1 — the same reset dig on the block
# topology (harvest + in-place rollback + guest drain). The block-arm pause
# includes the upper harvest BEFORE the create; the analyzer decomposes it
# (harvest vs create vs split) from the verb records. Extra gates from the
# drain machinery (both enforced in-adapter, surfaced here): gate A
# open_rewound == [] and gate B viol==0 ∧ held==orphaned+closed.
#
# Usage:
#   OUT=<dir> bash benchmarks/agent-state/p47-live-ab.sh                 # fs arm 3+3
#   OUT=<dir> P47_ARM=block bash benchmarks/agent-state/p47-live-ab.sh  # block arm 3+3
#   OUT=<dir> P47_BLOCK=1 bash benchmarks/agent-state/p47-live-ab.sh
#     # + ONE block-arm live dig as a smoke (harvest/drain orthogonality)
# Host must be otherwise idle; no leftover firecracker/nydusd/memsnap.
set -euo pipefail

OUT="${OUT:-$(cd "$(dirname "$0")" && pwd)/out/p47-live-ab}"
ARM="${P47_ARM:-fs}"
case "$ARM" in fs|block) ;; *) echo "P47_ARM must be fs|block" >&2; exit 1;; esac
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"   # absolutize before the cd below
cd "$(dirname "$0")"

for b in firecracker nydusd memsnap; do
  if pgrep -x "$b" >/dev/null; then
    echo "leftover $b processes — kill them first" >&2; exit 1
  fi
done

run_cell() { # <arm: live|stock> <i>
  local arm=$1 i=$2
  echo "=== cell $arm-$i (topology=$ARM $(date +%H:%M:%S)) ==="
  local -a cmd=(python3 harness.py --adapter agentvfs-fc \
      --instance pytest-dev__pytest-5631 --shape reset --out-dir "$OUT/$arm-$i")
  [ "$ARM" = block ] && cmd=(env AGENTVFS_FC_BLOCK=1 "${cmd[@]}")
  # §4af: live is the adapter DEFAULT now — the arms pin BOTH sides so
  # the A/B stays an A/B regardless of the default
  if [ "$arm" = live ]; then
    cmd=(env AGENTVFS_FC_LIVE=1 "${cmd[@]}")
  else
    cmd=(env AGENTVFS_FC_LIVE=0 "${cmd[@]}")
  fi
  "${cmd[@]}"
}

for i in 1 2 3; do
  run_cell live "$i"
  run_cell stock "$i"
done

echo "=== A/B cells done; analysis (topology=$ARM) ==="
python3 - "$OUT" "$ARM" <<'PYEOF'
import csv, json, sys
from pathlib import Path

out, topo = Path(sys.argv[1]), sys.argv[2]
rows = []
for arm in ("live", "stock"):
    for i in (1, 2, 3):
        d = out / f"{arm}-{i}" / "pytest-dev__pytest-5631.agentvfs-fc.reset"
        s = json.loads((d / "summary.json").read_text())
        ops = list(csv.DictReader(open(d / "perop.csv")))
        ck = [o for o in ops if o["verb"] == "checkpoint"]
        rb = [o for o in ops if o["verb"] == "rollback"]
        det = [json.loads(l) for l in
               open(d / "verbs-detail.jsonl")] if (d / "verbs-detail.jsonl").exists() else []
        ckdet = [m for m in det if m.get("verb") == "checkpoint"]
        rbdet = [m for m in det if m.get("verb") == "rollback"]
        assert len(ckdet) == len(ck), \
            f"checkpoint detail/perop mismatch: {len(ckdet)} vs {len(ck)}"
        pause = [int(o["latency_us"]) for o in ck]
        # dump_us lives in verbs-detail.jsonl, not perop.csv (harness.py:
        # perop carries latency_us; the split rides the detail record)
        dump = [int(m.get("dump_us", 0)) for m in ckdet]
        live_hash = [int(m["live_hash_us"]) for m in ckdet if "live_hash_us" in m]
        present = [m.get("present_pages") for m in ckdet if "present_pages" in m]
        verb_e2e = [int(o["latency_us"]) + d for o, d in zip(ck, dump)]
        # pause decomposition: latency_us spans harvest (block arm only) +
        # create (+ the live split in LIVE mode — the only arm whose split
        # sits inside the pause; stock's dump is post-verb, NOT subtracted)
        harvest = [int((m.get("harvest") or {}).get("verb_wall_ms", 0)) * 1000
                   for m in ckdet]
        split_in_pause = live_hash
        create = [p - h - s for p, h, s in zip(pause, harvest, split_in_pause)]
        # rollback gates: functional on both arms; the block arm adds the
        # drain machinery's gate A (open_rewound == []) and gate B
        # (viol == 0 ∧ held == orphaned + closed) — both in-adapter raises,
        # surfaced here as data
        rb_ok = all(m.get("status") == "ok" for m in rbdet) and len(rbdet) == len(rb)
        or_n = viol_bad = held_bad = 0
        if topo == "block":
            or_n = sum(int(m.get("open_rewound_n", 0)) for m in rbdet)
            for m in rbdet:
                dr = m.get("drain") or {}
                if dr:
                    if dr.get("viol", -1) != 0:
                        viol_bad += 1
                    if dr.get("held", -1) != dr.get("orphaned", -2) + dr.get("closed", -3):
                        held_bad += 1
        rows.append({
            "cell": f"{arm}-{i}", "wall_s": s["wall_s"],
            "rc_unexp": s["rc_validation"]["unexpected"],
            "comp_ok": s["completeness"]["ok"],
            "ckpt_n": len(ck), "rb_n": len(rb), "rb_ok": rb_ok,
            "open_rw_n": or_n, "viol_bad": viol_bad, "held_bad": held_bad,
            "pause_ms_med": sorted(pause)[len(pause)//2]//1000 if pause else None,
            "pause_ms_max": max(pause)//1000 if pause else None,
            "verb_e2e_ms_med": sorted(verb_e2e)[len(verb_e2e)//2]//1000 if verb_e2e else None,
            "pause_ms_all": ",".join(str(p//1000) for p in pause),
            "dump_ms_all": ",".join(str(x//1000) for x in dump),
            "live_hash_ms_all": ",".join(str(x//1000) for x in live_hash),
            "harvest_ms_all": ",".join(str(h//1000) for h in harvest),
            "create_ms_all": ",".join(str(c//1000) for c in create),
            "present_all": ",".join(str(p) for p in present),
            "store_bytes_last": int(ck[-1]["store_bytes_delta"]) if ck else None,
        })

hdr = list(rows[0].keys())
print("\t".join(hdr))
for r in rows:
    print("\t".join(str(r[h]) for h in hdr))
(out / "ab-table.txt").write_text("\t".join(hdr) + "\n" +
                                  "\n".join("\t".join(str(r[h]) for h in hdr) for r in rows) + "\n")

bad = [r["cell"] for r in rows
       if r["rc_unexp"] or not r["comp_ok"] or not r["rb_ok"]
       or r["open_rw_n"] or r["viol_bad"] or r["held_bad"]]
print("GATES:", "FAIL " + ",".join(bad) if bad else
      f"all cells rc+completeness+rollbacks ok"
      + (" (+ block drain gates A/B clean)" if topo == "block" else ""))
PYEOF

# optional: ONE block-arm live dig as a smoke
if [ "${P47_BLOCK:-0}" = "1" ]; then
  echo "=== block-arm live smoke ==="
  AGENTVFS_FC_BLOCK=1 AGENTVFS_FC_LIVE=1 python3 harness.py --adapter agentvfs-fc \
    --instance pytest-dev__pytest-5631 --shape reset --out-dir "$OUT/block-live-1"
fi

for b in firecracker nydusd memsnap; do
  if pgrep -x "$b" >/dev/null; then
    echo "WARN: leftover $b after the run" >&2
  fi
done
echo "done; table in $OUT/ab-table.txt"
