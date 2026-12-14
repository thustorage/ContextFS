"""agentvfs Python SDK.

A stdlib-only client for the resident repository authority sidecar
(`agentvfs-repo serve --store S --socket X`). A pooled Unix-socket connection
per client carries one line-JSON request and one line-JSON response at a time:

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
from .resolver import AgentResolutionLoop, ResolutionDecision
from .boundary import AutoCommitSession

__all__ = [
    "AgentResolutionLoop",
    "AgentVfsError",
    "AutoCommitSession",
    "CapabilityMissing",
    "ConflictTask",
    "DEFAULT_TIMEOUT",
    "IntegrationCoordinator",
    "MAX_WATCH_TIMEOUT_MS",
    "Member",
    "ProtocolError",
    "RepoClient",
    "ResolutionDecision",
    "Turn",
]

__version__ = "0.1.0"
