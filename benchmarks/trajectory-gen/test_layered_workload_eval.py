#!/usr/bin/env python3
"""Unit checks for the real layered-workload evaluator."""
import importlib.util
import os
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from layered_workload_eval import compile_recorded_source  # noqa: E402


def main():
    with tempfile.TemporaryDirectory(prefix="agentvfs-g45-compile-") as directory:
        root = Path(directory)
        source = root / "example.py"
        source.write_text("value = 42\n")
        first = compile_recorded_source(root, "/testbed/example.py", root / "first.pyc", root)
        os.utime(source, ns=(1700000000000000000, 1700000000000000000))
        second = compile_recorded_source(root, "/testbed/example.py", root / "second.pyc", root)
        assert first == second
        assert first.startswith(importlib.util.MAGIC_NUMBER)
    print("test_layered_workload_eval: all assertions passed")


if __name__ == "__main__":
    main()
