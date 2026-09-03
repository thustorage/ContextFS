#!/usr/bin/env python3
"""Local check of the bash hook (guest-side exec capture without a VM).

Extracts the hook from guest/install.sh, runs an interactive bash with the
hook sourced and OSW_TRACE_DIR pointed at a temp dir, issues two commands,
and verifies exec events with base64-decoded commands land in events.jsonl.

Run: python3 benchmarks/osworld-gen/test_bash_hook.py
"""
import base64
import json
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent


def extract_hook(dest: Path):
    lines = (HERE / "guest" / "install.sh").read_text().splitlines()
    start = lines.index("cat > /etc/profile.d/osw-trace.sh <<'HOOK'")
    end = lines.index("HOOK", start + 1)
    dest.write_text("\n".join(lines[start + 1:end]) + "\n")


def main():
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        hook = tmp / "hook.sh"
        extract_hook(hook)
        proc = subprocess.run(
            ["bash", "-i"],
            input=f"source {hook}\necho osw-marker-1\ncd /\necho osw-marker-2\nexit\n",
            env={"OSW_TRACE_DIR": td, "PATH": "/usr/bin:/bin", "HOME": td},
            capture_output=True, text=True, timeout=30)
        events = [json.loads(l) for l in (tmp / "events.jsonl").read_text().splitlines()]
    execs = [e for e in events if e.get("kind") == "exec"]
    cmds = [base64.b64decode(e["command_b64"]).decode() for e in execs]
    assert any("echo osw-marker-1" in c for c in cmds), cmds
    assert any("echo osw-marker-2" in c for c in cmds), cmds
    cwds = {base64.b64decode(e["cwd_b64"]).decode() for e in execs}
    assert "/" in cwds, cwds
    print(f"OK: {len(execs)} exec events captured: {cmds}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
