#!/usr/bin/env python3
"""p103 capacity-ladder cell driver: boot one agentvfs-fc guest on the
capread initrd (boot -> fixed marked-set read -> idle hold), wait for
CAPREAD_DONE, hold, tear down. No harness, no verbs — the metric is the
host-side Pss/MemAvailable sampled by the outer script during the hold.
Env: CAP_HOLD (hold seconds after CAPREAD_DONE, default 120),
AGENTVFS_FC_DAX / AGENTVFS_FC_INITRD / AGENTVFS_FC_POOL=0 ride the adapter.
Usage: p103_cell.py <run_dir>
"""
import os
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from adapters_fc import FcAgentvfsAdapter  # noqa: E402


def main():
    run_dir = Path(sys.argv[1])
    (run_dir / "run").mkdir(parents=True, exist_ok=True)
    a = FcAgentvfsAdapter({"instance": os.environ.get("CAP_INST", "pylint-dev__pylint-4661"),
                           "shape": "linear", "run_dir": run_dir,
                           "think_cap": 0, "mirror": "", "driver": ""})
    try:
        a.prepare()
        t0 = time.time()
        seen = ""
        while time.time() - t0 < 300:
            try:
                seen = (a.sandbox / "guest.log").read_text(errors="replace")
            except FileNotFoundError:
                seen = ""
            if "CAPREAD_DONE" in seen:
                break
            if a.fc_proc and a.fc_proc.poll() is not None:
                print("FC EXITED before CAPREAD_DONE", flush=True)
                break
            time.sleep(1)
        ok = "CAPREAD_DONE" in seen
        print(f"capread_done={ok} boot_to_done_s={time.time()-t0:.1f}", flush=True)
        if not ok:
            return 1
        time.sleep(float(os.environ.get("CAP_HOLD", "120")))
        return 0
    finally:
        a.teardown()


if __name__ == "__main__":
    sys.exit(main())
