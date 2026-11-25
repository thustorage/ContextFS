"""Discovery shim: the dogfood itself lives in ``sdk/python/dogfood.py``.

Importing it here makes ``python3 -m unittest discover -s sdk/python/tests``
run the three-agent, edit-operation, and network dogfoods whenever
``AGENTVFS_REPO_BIN`` (or the default ``target/debug/agentvfs-repo``) exists,
and skip cleanly otherwise.
"""

import os
import sys

_HERE = os.path.dirname(os.path.abspath(__file__))
for _path in (os.path.dirname(_HERE), _HERE):
    if _path not in sys.path:
        sys.path.insert(0, _path)

from dogfood import EditOperationDogfood, NetworkDogfood, ThreeAgentDogfood  # noqa: E402,F401
