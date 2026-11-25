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
from .coordinator import ConflictTask, IntegrationCoordinator, Member

__all__ = [
    "AgentVfsError",
    "CapabilityMissing",
    "ConflictTask",
    "DEFAULT_TIMEOUT",
    "IntegrationCoordinator",
    "MAX_WATCH_TIMEOUT_MS",
    "Member",
    "ProtocolError",
    "RepoClient",
    "Turn",
]

__version__ = "0.1.0"
