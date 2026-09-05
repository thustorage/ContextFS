#!/usr/bin/env python3
"""Repro for the 097 agentenv bring-up failure: create a desktop sandbox,
upload the 130MB setup tarball, launch bring-up, and inspect state at each
step. Cleans up its sandbox. Usage: debug_aenv_upload.py [tarball]"""
import json
import sys
import time
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from adapters_agentenv import api  # noqa: E402
from adapters_osworld import OSW_BRINGUP  # noqa: E402

SERVER = "http://localhost:8000"
KEY = "agentstate-swe-bench-retest-2026"
TB = sys.argv[1] if len(sys.argv) > 1 else "/mnt/disk/agentstate/setup-state/097.tar.gz"


def put(sid, guest_path, content, timeout=300):
    req = urllib.request.Request(
        f"{SERVER}/files?path={guest_path}", data=content, method="POST",
        headers={"X-API-Key": KEY, "x-agentenv-sandbox-id": sid,
                 "x-agentenv-target-port": "49983",
                 "Content-Type": "application/octet-stream"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.status


def main():
    sb = api("POST", "/sandboxes-cold",
             {"image": "localhost:5050/osworld-desktop:latest",
              "timeout": 1200, "memoryMB": 8192, "autoPause": False,
              "allowInternetAccess": False})
    sid = sb["sandboxID"]
    print("sandbox:", sid, flush=True)
    try:
        # wait envd
        import subprocess
        aenv = "thirdparty/AgentENV/target/release/aenv"
        for _ in range(60):
            r = subprocess.run([aenv, "exec", sid, "--", "true"],
                               capture_output=True, timeout=30)
            if r.returncode == 0:
                break
            time.sleep(2)
        print("envd ready", flush=True)

        data = Path(TB).read_bytes()
        t0 = time.time()
        chunk = 8 << 20
        parts = -(-len(data) // chunk)
        for i in range(parts):
            st = put(sid, f"/tmp/setup-state.tar.gz.part.{i:04d}",
                     data[i * chunk:(i + 1) * chunk], timeout=300)
        print(f"put tarball: {parts} chunks x8MiB, last status {st}, "
              f"{len(data)} bytes in {time.time() - t0:.1f}s", flush=True)

        r = subprocess.run([aenv, "exec", sid, "--", "bash", "-c",
                            "cat /tmp/setup-state.tar.gz.part.* > "
                            "/tmp/setup-state.tar.gz && "
                            "rm -f /tmp/setup-state.tar.gz.part.* && "
                            "stat -c %s /tmp/setup-state.tar.gz"],
                           capture_output=True, text=True, timeout=120)
        print("concat+size:", r.stdout.strip(), "rc:", r.returncode,
              flush=True)

        put(sid, "/work/osw_bringup.sh", OSW_BRINGUP.encode())
        r = subprocess.run(
            [aenv, "exec", sid, "--", "bash", "-c",
             "chmod +x /work/osw_bringup.sh; "
             "setsid nohup /work/osw_bringup.sh >/dev/null 2>&1 < /dev/null & "
             "echo LAUNCHED"], capture_output=True, text=True, timeout=60)
        print("launch:", r.stdout.strip(), "rc:", r.returncode, flush=True)

        for i in range(20):
            time.sleep(6)
            r = subprocess.run(
                [aenv, "exec", sid, "--", "bash", "-c",
                 "ls -la /work/run/ 2>/dev/null; pgrep -af 'osw_bringup|Xvfb|tar' "
                 "| head -5; echo ---; tail -5 /work/run/bringup.log 2>/dev/null"],
                capture_output=True, text=True, timeout=60)
            print(f"--- poll {i}: rc={r.returncode}\n{r.stdout}", flush=True)
            if "bringup-done" in r.stdout:
                print("BRINGUP DONE", flush=True)
                break
    finally:
        api("DELETE", f"/sandboxes/{sid}")
        print("deleted", flush=True)


if __name__ == "__main__":
    main()
