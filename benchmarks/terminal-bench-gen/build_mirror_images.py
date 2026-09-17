#!/usr/bin/env python3
"""Build mirror-repointed TB task images (one thin layer per task).

The pinned prebuilt images (tb-tasks.json) carry deb.debian.org apt sources,
unreachable from this host since 2026-09-17 — pi's agent install
(`apt-get update && apt-get install -y curl`) dies on it. For each task: pull
the digest-pinned image, build a derivative that rewrites Debian/Ubuntu apt
sources to mirrors.ustc.edu.cn (no network needed at build time — file edits
only), and tag it under the plain-tag name that task.toml's docker_image now
references (local image wins over the registry pull).

Usage: python3 build_mirror_images.py [--only task,task]  (run from
benchmarks/terminal-bench-gen; needs docker).
"""
import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
MIRROR = "http://mirrors.ustc.edu.cn"

DOCKERFILE = """\
FROM {base}
USER root
RUN if [ -f /etc/debian_version ]; then \\
      for f in /etc/apt/sources.list /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources; do \\
        [ -f "$f" ] || continue; \\
        sed -i -E 's#https?://[a-zA-Z0-9.-]*debian\\.org#<MIRROR>#g; s#https?://[a-zA-Z0-9.-]*ubuntu\\.com#<MIRROR>#g' "$f"; \\
      done; \\
    fi
"""


def log(msg):
    print(f"[mirror-img {time.strftime('%H:%M:%S')}] {msg}", flush=True)


import time


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--only", help="comma-separated task names")
    args = ap.parse_args()
    tasks = json.loads((HERE / "tb-tasks.json").read_text())
    if args.only:
        keep = set(args.only.split(","))
        tasks = {k: v for k, v in tasks.items() if k in keep}

    failed = []
    for name, info in sorted(tasks.items()):
        digest_ref = info["image"]
        tag_ref = digest_ref.split("@")[0]
        try:
            log(f"{name}: pull {digest_ref[:60]}…")
            subprocess.run(["docker", "pull", digest_ref], check=True,
                           capture_output=True)
            with tempfile.TemporaryDirectory() as td:
                (Path(td) / "Dockerfile").write_text(
                    DOCKERFILE.format(base=digest_ref).replace("<MIRROR>", MIRROR))
                subprocess.run(["docker", "build", "-t", tag_ref, td],
                               check=True, capture_output=True)
            log(f"{name}: ok -> {tag_ref}")
        except subprocess.CalledProcessError as e:
            log(f"{name}: FAILED {(e.stderr or b'')[-160:]}")
            failed.append(name)
    print(f"built {len(tasks) - len(failed)}/{len(tasks)} mirror images")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
