#!/usr/bin/env python3
"""Payload/script tests for the real-effect mixed sandbox adapter."""
import base64
import hashlib
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(REPO / "scripts"))

from collaboration_mixed import package  # noqa: E402
from gate38_real_sandbox_scale import ProcessOwner, Sandbox  # noqa: E402


def sandbox(tmp, **kwargs):
    return Sandbox(
        "test",
        tmp,
        Path("/unused"),
        Path("/unused"),
        Path("/unused"),
        ProcessOwner(),
        None,
        "unit",
        **kwargs,
    )


def main():
    with __import__("tempfile").TemporaryDirectory() as directory:
        tmp = Path(directory)
        raw = b"real-agent\nbytes\x00\xff\n"
        effect = {
            "path": "/testbed/tests/real.py",
            **package("/testbed/tests/real.py", raw),
        }
        assert base64.b64decode(effect["content_b64"]) == raw
        assert hashlib.sha256(raw).hexdigest() == effect["sha256"]
        real = sandbox(tmp, index=1, effect=effect)._init_script()
        assert "base64 -d > $V/tests/real.py" in real
        assert effect["content_b64"] in real and effect["sha256"] in real
        assert "shared-agent-1" not in real
        assert real.count("P149_TEST_EFFECT_OK") == 2
        default = sandbox(tmp, index=1)._init_script()
        assert "shared-agent-1-unit" in default
        final = sandbox(
            tmp,
            expected={"/base.txt": "base"},
            expected_digests={"/tests/real.py": effect["sha256"]},
        )._init_script()
        assert "sha256sum $V/tests/real.py" in final
        assert "cat $V/base.txt" in final
    print("test_collaboration_mixed: all assertions passed")


if __name__ == "__main__":
    main()
