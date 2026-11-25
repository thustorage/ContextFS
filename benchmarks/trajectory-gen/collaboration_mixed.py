#!/usr/bin/env python3
"""Run one real-LLM-effect Firecracker/virtio-fs mixed collaboration cell."""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import shutil
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(REPO / "scripts"))

from collaboration_replay import (  # noqa: E402
    annotate_trajectory,
    ensure_image,
    host_effect_path,
    seed_testbed,
    select_derived_effects,
    step_bytes,
    verify_seeded_commit,
)
from gate38_real_sandbox_scale import preflight, run_case, write_json  # noqa: E402


def package(path, data):
    return {
        "path": path,
        "content_b64": base64.b64encode(data).decode(),
        "sha256": hashlib.sha256(data).hexdigest(),
    }


def prepare_workload(args, run_dir):
    annotated, info = annotate_trajectory(
        args.instance, args.frozen, args.generation, run_dir / "annotation"
    )
    selected = select_derived_effects(annotated)
    ensure_image(info["image"], info["image_digests"])
    seed_root = run_dir / "seed"
    try:
        seed_testbed(info["image"], seed_root)
        verify_seeded_commit(seed_root, info["base_commit"])
        base_files = []
        seen_paths = set()
        for role, step in selected.items():
            _, source = host_effect_path(seed_root, step)
            if source.exists() and step["path"] not in seen_paths:
                base_files.append(package(step["path"], source.read_bytes()))
                seen_paths.add(step["path"])
    finally:
        shutil.rmtree(seed_root, ignore_errors=True)
    effects = dict(selected)
    for role in ("a", "b", "c"):
        if effects[role]["kind"] != "write":
            raise ValueError(f"mixed guest effect {role} must be a full write")
        effects[role] = {
            **effects[role],
            **package(effects[role]["path"], step_bytes(effects[role])),
        }
    return {"info": info, "effects": effects, "base_files": base_files}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--instance", default="django__django-14404")
    parser.add_argument("--frozen", default=str(HERE / "frozen500"))
    parser.add_argument("--generation", default=str(HERE / "out/qwen500-full-io"))
    parser.add_argument("--out-dir", default=str(REPO / "out/gate40-real-workload-mixed"))
    parser.add_argument("--fixture", default="/tmp/p0")
    parser.add_argument("--nydusd", default=str(REPO / "target/debug/nydusd"))
    parser.add_argument("--firecracker", default=str(REPO / "thirdparty/firecracker/build/cargo_target/debug/firecracker"))
    args = parser.parse_args()
    out_parent = Path(args.out_dir).resolve()
    out_parent.mkdir(parents=True, exist_ok=True)
    run_dir = out_parent / f"{args.instance}-{int(time.time())}-{os.getpid()}"
    run_dir.mkdir()
    preflight(Path(args.fixture), Path(args.nydusd), Path(args.firecracker))
    workload = prepare_workload(args, run_dir)
    result = run_case(
        3,
        run_dir / "case",
        Path(args.fixture),
        Path(args.nydusd),
        Path(args.firecracker),
        f"p149-{os.getpid()}",
        real_workload=workload,
    )
    result["scope"] = "one real-LLM-effect mixed host + three Firecracker/virtio-fs guest collaboration cell; derived topology, no live model"
    write_json(run_dir / "mixed-report.json", result)
    write_json(out_parent / "latest-mixed.json", {"report": str(run_dir / "mixed-report.json")})
    print(json.dumps({"gate40_mixed": "PASS", "report": result}, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
