"""agentvfs Python SDK.

A stdlib-only client for the resident repository authority sidecar
(`agentvfs-repo serve --store S --socket X`). One Unix-socket connection per
request, one line-JSON request, one line-JSON response:

    success  {"ok": true,  "result": ...}
    failure  {"ok": false, "error": {"kind": ..., "message": ...}}

The client is deliberately framework-free: it never imports an LLM SDK and
speaks only the authority's wire protocol.
"""

from .client import (
    DEFAULT_TIMEOUT,
    MAX_WATCH_TIMEOUT_MS,
    AgentVfsError,
    CapabilityMissing,
    ProtocolError,
    RepoClient,
    Turn,
)

__all__ = [
    "AgentVfsError",
    "CapabilityMissing",
    "DEFAULT_TIMEOUT",
    "MAX_WATCH_TIMEOUT_MS",
    "ProtocolError",
    "RepoClient",
    "Turn",
]

__version__ = "0.1.0"
