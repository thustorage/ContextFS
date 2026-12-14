"""RepoClient: the agentvfs repository-authority wire client.

Transport contract (mirrors the authority's fixed protocol):

- Unix socket, one line-JSON request, one line-JSON response. The client
  sends a keepalive flag, so the authority keeps the connection open and
  the client reuses it; a request without the flag (or against an older
  authority) gets one request per connection, with the server closing
  after answering.
- Success ``{"ok": true, "result": ...}``; failure ``{"ok": false, "error":
  {"kind": ..., "message": ...}}``. Wire failure kinds are stable strings
  (``would_block``, ``not_found``, ``invalid_input``, ``conflict``,
  ``permission_denied``, ``io``) and surface verbatim as
  :attr:`AgentVfsError.kind`. Client-side failures use ``timeout``,
  ``protocol``, and ``capability``.

Method results are the authority's JSON ``result`` payloads passed through
as dicts, with these unwraps called out in the docstrings: ``fan_in`` /
``fan_in_status`` / ``fan_in_continue`` return ``result.report``, and the list-shaped ops
(``workspace_list``, ``remote_list``) return the list directly.

Capability gating: ``ping`` caches the authority's advertised
``capabilities``; ops that need a capability the authority does not
advertise raise :class:`CapabilityMissing` instead of silently degrading
(for example an old authority would otherwise ignore provenance fields it
does not know).
"""

from __future__ import annotations

import contextlib
import json
import os
import socket
import threading
from typing import Any, Dict, Iterator, List, Optional

__all__ = [
    "DEFAULT_TIMEOUT",
    "MAX_WATCH_TIMEOUT_MS",
    "SOCKET_PATH_ENV",
    "AgentVfsError",
    "CapabilityMissing",
    "ProtocolError",
    "RepoClient",
    "Turn",
]

#: Default per-request socket timeout, in seconds.
DEFAULT_TIMEOUT = 30.0
#: ``watch`` wait bound on the wire: the authority's default and maximum.
MAX_WATCH_TIMEOUT_MS = 30000
#: Environment variable supplying the default socket path.
SOCKET_PATH_ENV = "AGENTVFS_SOCKET"

#: The authority rejects request lines above 1 MiB before parsing; the
#: client pre-checks so oversized payloads fail locally with the same kind.
_MAX_REQUEST_BYTES = 1 << 20
#: Safety net against a peer that streams without ever closing.
_MAX_RESPONSE_BYTES = 64 << 20


class AgentVfsError(Exception):
    """One failed request or transport failure.

    ``kind`` is the wire error kind verbatim for authority failures, or a
    client-side kind (``timeout``, ``protocol``, ``capability``, ``io``).
    """

    def __init__(self, kind: str, message: str) -> None:
        super().__init__(f"{kind}: {message}")
        self.kind = kind
        self.message = message


class ProtocolError(AgentVfsError):
    """The peer broke the envelope contract (unparseable or misframed)."""

    def __init__(self, message: str) -> None:
        super().__init__("protocol", message)
        self.message = message


class CapabilityMissing(AgentVfsError):
    """The authority's ping does not advertise a required capability."""

    def __init__(self, capability: str, available: Any) -> None:
        super().__init__(
            "capability",
            "authority does not advertise capability "
            f"'{capability}' (advertised: {sorted(available)})",
        )
        self.capability = capability
        self.available = frozenset(available)


class RepoClient:
    """Small synchronous client for one authority socket.

    Args:
        socket_path: authority Unix-socket path; defaults to the
            ``AGENTVFS_SOCKET`` environment variable.
        timeout: per-request socket timeout in seconds. ``watch`` extends it
            by the requested server-side wait so the request timeout never
            fires before the authority's own timeout.
    """

    def __init__(
        self,
        socket_path: Optional[str] = None,
        timeout: float = DEFAULT_TIMEOUT,
    ) -> None:
        self.socket_path = socket_path or os.environ.get(SOCKET_PATH_ENV)
        if not self.socket_path:
            raise AgentVfsError(
                "io",
                "no authority socket: pass socket_path or set "
                f"the {SOCKET_PATH_ENV} environment variable",
            )
        self.timeout = float(timeout)
        self._capabilities: Optional[frozenset] = None
        # One pooled connection per client, guarded so a client shared by
        # threads still exchanges one request at a time.
        self._lock = threading.Lock()
        self._connection: Optional[socket.socket] = None

    # ------------------------------------------------------------------
    # transport
    # ------------------------------------------------------------------

    def __enter__(self) -> "RepoClient":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> bool:
        self.close()
        return False

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            self._drop()

    def call(self, op: str, timeout: Optional[float] = None, **params: Any) -> Any:
        """Send one request on the pooled connection and return the ``result``.

        ``None`` parameters are omitted from the wire request. Raises
        :class:`AgentVfsError` on the failure envelope and on any transport
        or framing problem.
        """
        # keepalive: the authority keeps this connection open after the
        # reply, so the client reuses it (an older authority ignores the
        # field and closes after one request, which the reader also handles).
        request: Dict[str, Any] = {"op": op, "keepalive": True}
        for key, value in params.items():
            if value is not None:
                request[key] = value
        line = json.dumps(request, separators=(",", ":"), ensure_ascii=False)
        payload = line.encode("utf-8")
        if len(payload) > _MAX_REQUEST_BYTES:
            raise AgentVfsError(
                "invalid_input",
                f"request of {len(payload)} bytes exceeds the "
                f"{_MAX_REQUEST_BYTES}-byte wire limit",
            )
        reply = self._roundtrip(payload, self.timeout if timeout is None else timeout)
        return self._unpack(op, reply)

    def _roundtrip(self, payload: bytes, timeout: float) -> bytes:
        """Send one request and read its one-line reply on the pooled
        connection.

        The authority keeps the connection open because the request carries
        a keepalive flag, so a client that issues many requests pays one
        connect instead of one per request. A pooled connection the
        authority already closed fails on the send — before any byte of
        this request left the process — so it is retried once on a fresh
        connection. A failure after the send is never retried: the request
        may already have been executed.
        """
        with self._lock:
            for attempt in (0, 1):
                pooled = self._connection is not None
                connection = self._connection
                if connection is None:
                    connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    try:
                        connection.settimeout(timeout)
                        connection.connect(self.socket_path)
                    except OSError as error:
                        connection.close()
                        raise AgentVfsError(
                            "io",
                            f"cannot connect to authority socket "
                            f"{self.socket_path}: {error}",
                        ) from None
                    self._connection = connection
                try:
                    connection.settimeout(timeout)
                    connection.sendall(payload + b"\n")
                except OSError as error:
                    self._drop()
                    if not pooled or attempt == 1:
                        raise AgentVfsError(
                            "io",
                            f"cannot exchange a request with authority socket "
                            f"{self.socket_path}: {error}",
                        ) from None
                    continue
                try:
                    return self._read_reply(connection)
                except socket.timeout:
                    self._drop()
                    raise AgentVfsError(
                        "timeout",
                        f"authority at {self.socket_path} did not answer "
                        f"within {timeout}s",
                    ) from None
                except OSError as error:
                    self._drop()
                    raise AgentVfsError(
                        "io",
                        f"cannot exchange a request with authority socket "
                        f"{self.socket_path}: {error}",
                    ) from None
        raise AgentVfsError("io", "authority request retry loop exhausted")

    def _read_reply(self, connection: socket.socket) -> bytes:
        chunks: List[bytes] = []
        size = 0
        while True:
            chunk = connection.recv(65536)
            if not chunk:
                raise ProtocolError("authority closed the connection before answering")
            newline = chunk.find(b"\n")
            if newline >= 0:
                chunks.append(chunk[:newline])
                break
            size += len(chunk)
            if size > _MAX_RESPONSE_BYTES:
                raise ProtocolError(
                    f"response exceeds the {_MAX_RESPONSE_BYTES}-byte safety limit"
                )
            chunks.append(chunk)
        return b"".join(chunks)

    def _drop(self) -> None:
        connection, self._connection = self._connection, None
        if connection is not None:
            with contextlib.suppress(OSError):
                connection.close()

    def close(self) -> None:
        """Close the pooled connection, if any."""
        with self._lock:
            self._drop()

    @staticmethod
    def _unpack(op: str, data: bytes) -> Any:
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            raise ProtocolError(f"{op} response is not valid UTF-8") from None
        text = text.strip()
        if not text or "\n" in text:
            raise ProtocolError(
                f"{op} response is not exactly one line-JSON reply: {text[:120]!r}"
            )
        try:
            envelope = json.loads(text)
        except json.JSONDecodeError as error:
            raise ProtocolError(f"{op} response is not JSON: {error}") from None
        if not isinstance(envelope, dict) or not isinstance(envelope.get("ok"), bool):
            raise ProtocolError(
                f"{op} response is not an ok/result envelope: {text[:120]!r}"
            )
        if envelope["ok"]:
            if "result" not in envelope:
                raise ProtocolError(f"{op} success envelope carries no result")
            return envelope["result"]
        error = envelope.get("error")
        if not isinstance(error, dict) or not isinstance(error.get("kind"), str):
            raise ProtocolError(f"{op} failure envelope carries no error kind")
        message = error.get("message")
        if not isinstance(message, str):
            message = json.dumps(error)
        raise AgentVfsError(error["kind"], message)

    # ------------------------------------------------------------------
    # capabilities
    # ------------------------------------------------------------------

    def ping(self) -> Dict[str, Any]:
        """Send ``ping`` and cache the advertised ``capabilities``."""
        result = self.call("ping")
        self._capabilities = frozenset(result.get("capabilities", ()))
        return result

    @property
    def capabilities(self) -> frozenset:
        """Capabilities advertised by ``ping`` (fetches it on first use)."""
        if self._capabilities is None:
            self.ping()
        return self._capabilities

    def require_capability(self, name: str) -> None:
        """Raise :class:`CapabilityMissing` unless ``name`` is advertised."""
        if name not in self.capabilities:
            raise CapabilityMissing(name, self.capabilities)

    # ------------------------------------------------------------------
    # authority lifecycle
    # ------------------------------------------------------------------

    def shutdown(self) -> Dict[str, Any]:
        """Ask the resident authority to drain and exit cleanly."""
        try:
            return self.call("shutdown")
        finally:
            self.close()

    def checkpoint(self) -> Dict[str, Any]:
        """Flush (fsync) the authority's pending object set."""
        return self.call("checkpoint")

    def gc(self) -> Dict[str, Any]:
        """Run store garbage collection (refuses dirty workspaces)."""
        return self.call("gc")

    # ------------------------------------------------------------------
    # workspace lifecycle
    # ------------------------------------------------------------------

    def workspace_create(
        self,
        workspace: str,
        branch: str,
        from_head: Optional[str] = None,
        root: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Create a workspace slot on a fresh branch.

        ``from_head`` forks the branch at that commit (64-hex, CAS-published
        only if the branch is unborn); omit it for an unborn branch.
        ``root`` makes it a host-directory workspace whose plain files are
        the editing surface; otherwise the workspace is API-only.
        """
        return self.call(
            "workspace-create",
            workspace=workspace,
            branch=branch,
            **{"from": from_head, "root": root},
        )

    def workspace_attach(
        self,
        workspace: str,
        root: Optional[str] = None,
        branch: Optional[str] = None,
        allow_stale: bool = False,
    ) -> Dict[str, Any]:
        """Attach an existing branch (``branch``) or host directory (``root``).

        Exactly one of ``root`` / ``branch``: a root attach reads branch and
        head from the directory metadata; ``allow_stale`` admits a directory
        whose materialized head is behind the branch (pair it with
        :meth:`refresh`).
        """
        return self.call(
            "workspace-attach",
            workspace=workspace,
            root=root,
            branch=branch,
            allow_stale=allow_stale,
        )

    def workspace_list(self) -> List[Dict[str, Any]]:
        """List attached workspaces (unwrapped from ``result.workspaces``)."""
        return self.call("workspace-list")["workspaces"]

    def workspace_detach(self, workspace: str, discard: bool = False) -> Dict[str, Any]:
        """Detach a workspace slot; ``discard`` drops a dirty API slot."""
        return self.call("workspace-detach", workspace=workspace, discard=discard)

    def refresh(self, workspace: str) -> Dict[str, Any]:
        """Rebuild a workspace from its branch head, discarding its delta.

        Host directories are never refreshed implicitly by the authority:
        after another slot advanced the branch, this is the explicit
        "my directory may be discarded" step (and re-materializes the files).
        """
        return self.call("refresh", workspace=workspace)

    def status(self, workspace: str, harvest: bool = False) -> Dict[str, Any]:
        """Workspace status; ``harvest`` ingests host-directory edits first."""
        return self.call("status", workspace=workspace, harvest=harvest)

    def diff(self, workspace: str, harvest: bool = False) -> List[Dict[str, Any]]:
        """Dirty-op list for a workspace (unwrapped from ``result.dirty``)."""
        return self.call("diff", workspace=workspace, harvest=harvest)["dirty"]

    def commit(
        self,
        workspace: str,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        tool_call: Optional[str] = None,
        label: Optional[str] = None,
        edit_ops: Optional[List[Dict[str, Any]]] = None,
    ) -> Dict[str, Any]:
        """Harvest (host) and publish the workspace delta as one commit.

        Provenance keeps the AVC1 fields for compatibility: ``turn`` becomes
        ``session_id`` and the label derives ``turn=N tool_call=X``. When
        structured turn/tool fields are requested, the authority also writes
        AVC2 metadata and exposes it through the DTO; those requests require
        the ``commit-metadata-v2`` capability. Non-empty ``edit_ops`` uses
        AVC3 and requires ``edit-ops-v1``.
        """
        params = dict(
            agent=agent,
            task=task,
            turn=turn,
            tool_call=tool_call,
            label=label,
            edit_ops=edit_ops,
        )
        if turn is not None or tool_call is not None:
            self.require_capability("commit-metadata-v2")
        if edit_ops:
            self.require_capability("edit-ops-v1")
        return self.call("commit", workspace=workspace, **params)

    def workspace_prepare(
        self,
        workspace: str,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        tool_call: Optional[str] = None,
        label: Optional[str] = None,
        edit_ops: Optional[List[Dict[str, Any]]] = None,
    ) -> Dict[str, Any]:
        """Durably prepare one commit without advancing the branch ref."""
        self.require_capability("workspace-session-v1")
        params = dict(
            agent=agent,
            task=task,
            turn=turn,
            tool_call=tool_call,
            label=label,
            edit_ops=edit_ops,
        )
        if turn is not None or tool_call is not None:
            self.require_capability("commit-metadata-v2")
        if edit_ops:
            self.require_capability("edit-ops-v1")
        return self.call("workspace-prepare", workspace=workspace, **params)

    def workspace_publish(self, workspace: str, intent: Optional[str] = None) -> Dict[str, Any]:
        """CAS-publish a prepared intent, idempotently."""
        self.require_capability("workspace-session-v1")
        return self.call("workspace-publish", workspace=workspace, intent=intent)

    def workspace_adopt(self, workspace: str, intent: Optional[str] = None) -> Dict[str, Any]:
        """Adopt a published intent into the workspace surface, idempotently."""
        self.require_capability("workspace-session-v1")
        return self.call("workspace-adopt", workspace=workspace, intent=intent)

    def workspace_abort(self, workspace: str, intent: str) -> Dict[str, Any]:
        """Abort an unpublished durable intent."""
        self.require_capability("workspace-session-v1")
        return self.call("workspace-abort", workspace=workspace, intent=intent)

    def workspace_recover(self, workspace: str) -> Dict[str, Any]:
        """Settle an interrupted prepare/publish/adopt sequence."""
        self.require_capability("workspace-session-v1")
        return self.call("workspace-recover", workspace=workspace)

    def _commit_workspace_session(
        self,
        workspace: str,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        tool_call: Optional[str] = None,
        label: Optional[str] = None,
        edit_ops: Optional[List[Dict[str, Any]]] = None,
    ) -> Dict[str, Any]:
        self.require_capability("workspace-session-v1")
        for _ in range(4):
            intent = self.workspace_prepare(
                workspace,
                agent=agent,
                task=task,
                turn=turn,
                tool_call=tool_call,
                label=label,
                edit_ops=edit_ops,
            )
            publication = self.workspace_publish(workspace, intent=intent["id"])
            if publication.get("status") == "conflicted":
                raise AgentVfsError(
                    "would_block",
                    f"workspace '{workspace}' advanced before its prepared commit: "
                    f"{publication.get('current')}",
                )
            adopted = self.workspace_adopt(workspace, intent=intent["id"])
            publication = adopted["publication"]
            if publication.get("status") == "conflicted":
                raise AgentVfsError(
                    "would_block",
                    f"workspace '{workspace}' advanced during adoption: "
                    f"{publication.get('current')}",
                )
            adoption = adopted["adopt"]
            if adoption.get("status") in ("adopted", "already_adopted"):
                result = dict(publication)
                result["commit"] = publication.get("commit") or adoption.get("head")
                result["adopt"] = adoption
                return result
            if adoption.get("status") != "needs_recovery":
                raise ProtocolError(
                    f"workspace-adopt returned an unknown status: {adoption.get('status')}"
                )
        raise AgentVfsError(
            "would_block",
            f"workspace '{workspace}' kept changing during four publication rounds",
        )

    def log(self, workspace: str, limit: Optional[int] = None) -> List[Dict[str, Any]]:
        """Recent commits of the workspace branch (unwrapped
        ``result.commits``): ``{"id", "commit"}`` entries."""
        return self.call("log", workspace=workspace, limit=limit)["commits"]

    def show(self, target: str) -> Dict[str, Any]:
        """One commit's details (metadata, entries, diff) by 64-hex id."""
        return self.call("show", target=target)

    # ------------------------------------------------------------------
    # network distribution
    # ------------------------------------------------------------------

    def fetch_remote(
        self,
        url: str,
        source_ref: str,
        remote_ref: Optional[str] = None,
        expected_old: Optional[str] = None,
        proxy: Optional[str] = None,
        min_run_bytes: Optional[int] = None,
        scheduling_policy: Optional[str] = None,
        timeout: Optional[float] = None,
        bundle: bool = False,
    ) -> Dict[str, Any]:
        """Fetch a remote branch into a remote-tracking ref.

        The local authority performs the HTTP/Dragonfly artifact transfer;
        this client still talks only to its Unix socket. ``proxy`` is the
        optional dfdaemon HTTP proxy. The remote-tracking ref advances by
        expected-old CAS and never moves a workspace branch implicitly.
        """
        self.require_capability("artifact-fetch-v1")
        if bundle:
            self.require_capability("runtime-bundle-v1")
        return self.call(
            "fetch-remote",
            timeout=300.0 if timeout is None else timeout,
            url=url,
            source_ref=source_ref,
            remote_ref=remote_ref or f"remotes/origin/{source_ref}",
            expected_old=expected_old,
            proxy=proxy,
            min_run_bytes=min_run_bytes,
            scheduling_policy=scheduling_policy,
            bundle=True if bundle else None,
        )

    def clone(
        self,
        url: str,
        source_ref: str,
        remote_ref: Optional[str] = None,
        **kwargs: Any,
    ) -> Dict[str, Any]:
        """Clone history into a remote-tracking ref (no workspace checkout).

        Create or attach a workspace separately from the returned commit.
        Keyword arguments match :meth:`fetch_remote`.
        """
        return self.fetch_remote(url, source_ref, remote_ref, **kwargs)

    def push(
        self,
        url: str,
        source_ref: str,
        target_ref: str,
        operation_id: str,
        expected_old: Optional[str] = None,
        timeout: Optional[float] = None,
        bundle: bool = False,
    ) -> Dict[str, Any]:
        """Upload one exact commit and CAS-publish it on the remote branch.

        The remote verifies the complete closure and rejects non-fast-forward
        updates. Omitting ``expected_old`` snapshots the remote head first;
        final publication is still CAS-checked. Repeating an already applied
        commit is idempotent. Requires ``remote-push-v1``.
        """
        self.require_capability("remote-push-v1")
        if bundle:
            self.require_capability("runtime-bundle-v1")
        return self.call(
            "push",
            timeout=300.0 if timeout is None else timeout,
            url=url,
            source_ref=source_ref,
            target_ref=target_ref,
            expected_old=expected_old,
            operation_id=operation_id,
            bundle=True if bundle else None,
        )

    def pull(
        self,
        workspace: str,
        url: str,
        source_ref: str,
        remote_ref: Optional[str] = None,
        expected_old: Optional[str] = None,
        proxy: Optional[str] = None,
        min_run_bytes: Optional[int] = None,
        scheduling_policy: Optional[str] = None,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        tool_call: Optional[str] = None,
        label: Optional[str] = None,
        timeout: Optional[float] = None,
        bundle: bool = False,
    ) -> Dict[str, Any]:
        """Fetch then run the existing merge-plan/commit lifecycle.

        A clean plan publishes a merge commit. Conflicts return ``merged:
        false`` plus a durable open plan and leave the target head unchanged.
        Host directories still require an explicit :meth:`refresh` before
        their materialized contents may be discarded and rebuilt.
        """
        self.require_capability("artifact-fetch-v1")
        if bundle:
            self.require_capability("runtime-bundle-v1")
        if turn is not None or tool_call is not None:
            self.require_capability("commit-metadata-v2")
        return self.call(
            "pull",
            timeout=300.0 if timeout is None else timeout,
            workspace=workspace,
            url=url,
            source_ref=source_ref,
            remote_ref=remote_ref or f"remotes/origin/{source_ref}",
            expected_old=expected_old,
            proxy=proxy,
            min_run_bytes=min_run_bytes,
            scheduling_policy=scheduling_policy,
            agent=agent,
            task=task,
            turn=turn,
            tool_call=tool_call,
            label=label,
            bundle=True if bundle else None,
        )

    # ------------------------------------------------------------------
    # fan-in
    # ------------------------------------------------------------------

    def fan_in(
        self,
        workspace: str,
        operation_id: str,
        sources: List[str],
        continue_on_conflict: bool = False,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        tool_call: Optional[str] = None,
        label: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Integrate source branches into the workspace branch, in order.

        Returns the durable fan-in report (unwrapped from
        ``result.report``). ``operation_id`` makes the operation idempotent
        and restart-safe: re-sending it replays the stored report instead of
        re-running, and ``fan_in_status`` recovers it after an authority
        restart. Requires the ``fan-in`` capability.
        """
        self.require_capability("fan-in")
        return self.call(
            "fan-in",
            workspace=workspace,
            operation_id=operation_id,
            sources=sources,
            continue_on_conflict=continue_on_conflict,
            agent=agent,
            task=task,
            turn=turn,
            tool_call=tool_call,
            label=label,
        )["report"]

    def fan_in_status(self, operation_id: str) -> Dict[str, Any]:
        """Fetch a durable fan-in report (unwrapped ``result.report``)."""
        self.require_capability("fan-in")
        return self.call("fan-in-status", operation_id=operation_id)["report"]

    def fan_in_continue(self, workspace: str, operation_id: str) -> Dict[str, Any]:
        """Resume an operation after its conflict resolutions are recorded.

        Ordinary ``fan_in`` retries only replay a terminal report. This
        explicit operation adopts ready plans, replans stale resolutions, and
        writes the resulting progress back to the same durable report.
        """
        self.require_capability("fan-in")
        return self.call(
            "fan-in-continue", workspace=workspace, operation_id=operation_id
        )["report"]

    # ------------------------------------------------------------------
    # watch
    # ------------------------------------------------------------------

    def watch(
        self,
        workspace: str,
        known_head: Optional[str] = None,
        timeout_ms: Optional[int] = None,
    ) -> Dict[str, Any]:
        """Wait for the workspace branch head to move past ``known_head``.

        ``known_head`` omitted/``None`` means the branch is expected unborn.
        ``timeout_ms`` is clamped to the wire default/maximum of 30000. The
        reply is ``{"workspace", "branch", "head", "changed"}``:
        ``changed`` is false only when the timeout elapsed without any
        movement. Events may be coalesced — watch is a resync point, not a
        reliable per-event queue: reconnecting with the returned head is the
        defined way to keep following. Requires the ``watch-v1`` capability.
        """
        self.require_capability("watch-v1")
        if timeout_ms is not None:
            if timeout_ms < 0:
                raise AgentVfsError("invalid_input", f"timeout_ms {timeout_ms} is negative")
            timeout_ms = min(timeout_ms, MAX_WATCH_TIMEOUT_MS)
        wait_ms = MAX_WATCH_TIMEOUT_MS if timeout_ms is None else timeout_ms
        return self.call(
            "watch",
            # The wait can consume the whole server-side timeout, so the
            # socket deadline must exceed it.
            timeout=self.timeout + wait_ms / 1000.0 + 5.0,
            workspace=workspace,
            known_head=known_head,
            timeout_ms=timeout_ms,
        )

    # ------------------------------------------------------------------
    # merge plans
    # ------------------------------------------------------------------

    def merge_plan(self, workspace: str, source: str) -> Dict[str, Any]:
        """Plan merging ``source`` into the workspace branch.

        Returns the durable PlanDto verbatim: ``id`` (64-hex plan handle),
        ``kind`` (``up_to_date`` | ``fast_forward`` | ``merge``), ``status``
        (``open`` while conflicts are unresolved, ``ready`` once
        publishable), ``conflicts`` with base/ours/theirs snapshots.
        """
        return self.call("merge-plan", workspace=workspace, source=source)

    def merge_status(self, plan: str) -> Dict[str, Any]:
        """Fetch one durable merge plan, including conflicts and resolutions."""
        return self.call("merge-status", plan=plan)

    def merge_report(self, plan: str) -> Dict[str, Any]:
        """Return the deterministic layer/policy/plugin decision report."""
        self.require_capability("merge-report-v1")
        return self.call("merge-report", plan=plan)

    def merge_replan(self, plan: str) -> Dict[str, Any]:
        """Rebuild a stale plan against the current target head.

        The original source commit stays pinned. A resolution is carried over
        only when its path and all base/ours/theirs inputs are unchanged.
        """
        self.require_capability("merge-replan-v1")
        return self.call("merge-replan", plan=plan)

    def merge_resolve(
        self,
        plan: str,
        path: Optional[str] = None,
        path_hex: Optional[str] = None,
        resolution: str = "",
        workspace: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Resolve one conflicted path of a durable plan.

        Exactly one of ``path`` (UTF-8) / ``path_hex`` (lowercase hex bytes).
        ``resolution`` is one of ``ours|theirs|base|delete|workspace``.
        ``workspace`` resolution harvests the same path from that host
        workspace and uses its live entry as custom merged content. Returns
        the updated PlanDto (``ready`` once every conflict is resolved).
        """
        if resolution == "workspace":
            if not workspace:
                raise AgentVfsError(
                    "invalid_input",
                    "resolution='workspace' requires a host workspace id",
                )
            self.require_capability("merge-resolve-entry-v1")
        elif workspace is not None:
            raise AgentVfsError(
                "invalid_input",
                "workspace is only valid with resolution='workspace'",
            )
        return self.call(
            "merge-resolve",
            plan=plan,
            path=path,
            path_hex=path_hex,
            resolution=resolution,
            workspace=workspace,
        )

    def merge_abort(self, plan: str) -> Dict[str, Any]:
        """Delete a durable merge plan."""
        return self.call("merge-abort", plan=plan)

    def merge_commit(
        self,
        plan: str,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        tool_call: Optional[str] = None,
        label: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Publish a ready plan; ``would_block`` if it is stale or unresolved.

        Plans are durable and fail closed: if the target branch advanced
        after the plan was built, publishing it refuses with ``would_block``
        (use :meth:`merge_replan` to retain compatible resolutions).
        Provenance gates the same way as :meth:`commit`.
        """
        params = dict(
            agent=agent, task=task, turn=turn, tool_call=tool_call, label=label
        )
        if turn is not None or tool_call is not None:
            self.require_capability("commit-metadata-v2")
        return self.call("merge-commit", plan=plan, **params)

    # ------------------------------------------------------------------
    # explicit linear rebase
    # ------------------------------------------------------------------

    def rebase_start(
        self,
        workspace: str,
        onto: str,
        expected_head: str,
        allow_rewrite: bool = False,
    ) -> Dict[str, Any]:
        """Start an explicit linear rebase, preserving the branch on conflict."""
        self.require_capability("rebase-linear-v1")
        result = self.call(
            "rebase-start",
            workspace=workspace,
            onto=onto,
            expected_head=expected_head,
            allow_rewrite=allow_rewrite,
        )
        return result["outcome"]

    def rebase_status(self, plan: str) -> Dict[str, Any]:
        self.require_capability("rebase-linear-v1")
        return self.call("rebase-status", plan=plan)

    def rebase_continue(self, plan: str) -> Dict[str, Any]:
        self.require_capability("rebase-linear-v1")
        result = self.call("rebase-continue", plan=plan)
        return result["outcome"]

    def rebase_abort(self, plan: str) -> Dict[str, Any]:
        self.require_capability("rebase-linear-v1")
        return self.call("rebase-abort", plan=plan)

    # ------------------------------------------------------------------
    # remote refs
    # ------------------------------------------------------------------

    def remote_list(self, prefix: Optional[str] = None) -> List[Dict[str, Any]]:
        """Remote refs, optionally filtered (unwrapped ``result.refs``)."""
        self.require_capability("remote-lifecycle")
        return self.call("remote-list", prefix=prefix)["refs"]

    def remote_prune(self, remote_ref: str, expected_old: str) -> Dict[str, Any]:
        """CAS-prune a remote ref that still sits at ``expected_old``."""
        self.require_capability("remote-lifecycle")
        return self.call(
            "remote-prune", remote_ref=remote_ref, expected_old=expected_old
        )

    def remote_forget(self, remote_ref: str, head: str) -> Dict[str, Any]:
        """Forget a pruned remote ref whose head is exactly ``head``."""
        self.require_capability("remote-lifecycle")
        return self.call("remote-forget", remote_ref=remote_ref, head=head)

    # ------------------------------------------------------------------
    # turn / tool-call provenance context
    # ------------------------------------------------------------------

    def turn(
        self,
        workspace: str,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        label: Optional[str] = None,
        boundary: str = "legacy",
    ) -> "Turn":
        """Context manager that auto-commits the workspace on clean exit.

        ``boundary="legacy"`` retains the original one-shot commit. ``"session"``
        uses durable prepare→publish→adopt with drift recovery instead.
        """
        if turn is not None:
            self.require_capability("commit-metadata-v2")
        return Turn(
            self,
            workspace,
            agent=agent,
            task=task,
            turn=turn,
            label=label,
            boundary=boundary,
        )

    def tool_call(
        self,
        workspace: str,
        name: str,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        label: Optional[str] = None,
        boundary: str = "session",
    ) -> "Turn":
        """Commit one explicitly named tool call on clean exit."""
        self.require_capability("commit-metadata-v2")
        context = self.turn(
            workspace,
            agent=agent,
            task=task,
            turn=turn,
            label=label,
            boundary=boundary,
        )
        context._last_tool_call = name
        return context

    def quiesce(
        self,
        workspace: str,
        idle_ms: int = 250,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
    ) -> "AutoCommitSession":
        """Commit after an idle window, with explicit flush/close boundaries."""
        self.require_capability("workspace-session-v1")
        from .boundary import AutoCommitSession

        return AutoCommitSession(
            self,
            workspace,
            idle_ms=idle_ms,
            agent=agent,
            task=task,
            turn=turn,
        )


class Turn:
    """One auto-committing turn; enter via :meth:`RepoClient.turn`.

    After a clean exit, ``result`` holds the commit reply and ``commit_id``
    its 64-hex commit. ``turn.tool_call("name")`` scopes a nested tool call:
    the commit label records the most recently entered tool call (as the
    derived ``turn=N tool_call=X`` label unless an explicit ``label`` was
    given).
    """

    def __init__(
        self,
        client: RepoClient,
        workspace: str,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
        label: Optional[str] = None,
        boundary: str = "legacy",
    ) -> None:
        if boundary not in ("legacy", "session"):
            raise AgentVfsError("invalid_input", f"unknown commit boundary {boundary!r}")
        if boundary == "session":
            client.require_capability("workspace-session-v1")
        self.client = client
        self.workspace = workspace
        self.agent = agent
        self.task = task
        self.turn = turn
        self.label = label
        self.boundary = boundary
        self.result: Optional[Dict[str, Any]] = None
        self.commit_id: Optional[str] = None
        self._last_tool_call: Optional[str] = None
        self._committed = False
        self._edit_ops: List[Dict[str, Any]] = []
        self._edit_originals: Dict[str, bytes] = {}

    def __enter__(self) -> "Turn":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> bool:
        if exc_type is None and not self._committed:
            if self.boundary == "session":
                self.result = self.client._commit_workspace_session(
                    self.workspace,
                    agent=self.agent,
                    task=self.task,
                    turn=self.turn,
                    tool_call=self._last_tool_call,
                    label=self.label,
                    edit_ops=self._edit_ops or None,
                )
            else:
                self.result = self.client.commit(
                    self.workspace,
                    agent=self.agent,
                    task=self.task,
                    turn=self.turn,
                    tool_call=self._last_tool_call,
                    label=self.label,
                    edit_ops=self._edit_ops or None,
                )
            self.commit_id = self.result.get("commit")
            self._committed = True
        return False

    def replace_bytes(
        self,
        root: str,
        path: str,
        start: int,
        end: int,
        replacement: bytes,
    ) -> Dict[str, Any]:
        """Replace an original-file byte range and record it for AVC3.

        ``start``/``end`` always address the file as it was at this turn's
        first edit of ``path``. Multiple edits must use increasing,
        non-overlapping original ranges; the on-disk offsets are adjusted
        automatically. The merge authority still verifies the replay against
        both commits and falls back to snapshot merging on any mismatch.
        """
        self.client.require_capability("edit-ops-v1")
        if (
            not isinstance(start, int)
            or isinstance(start, bool)
            or not isinstance(end, int)
            or isinstance(end, bool)
            or start < 0
            or end < start
        ):
            raise AgentVfsError("invalid_input", "invalid byte range")
        if not isinstance(replacement, (bytes, bytearray, memoryview)):
            raise AgentVfsError("invalid_input", "replacement must be bytes-like")
        replacement = bytes(replacement)
        components = path.split("/")[1:] if path.startswith("/") else []
        if (
            path == "/"
            or not components
            or "\x00" in path
            or any(part in ("", ".", "..", ".agentvfs") for part in components)
        ):
            raise AgentVfsError("invalid_input", "unsafe workspace path")
        path_hex = path.encode("utf-8").hex()
        original = self._edit_originals.get(path)
        filename = os.path.join(os.path.abspath(root), *components)
        with open(filename, "rb") as stream:
            current = stream.read()
        if original is None:
            original = current
            self._edit_originals[path] = original
        if end > len(original):
            raise AgentVfsError("invalid_input", "byte range exceeds original file")
        previous = [op for op in self._edit_ops if op["path_hex"] == path_hex]
        if any(op["end"] > start for op in previous):
            raise AgentVfsError(
                "invalid_input", "edit ranges must increase and not overlap"
            )
        delta = sum(
            len(bytes.fromhex(op["replacement_hex"])) - (op["end"] - op["start"])
            for op in previous
        )
        adjusted_start = start + delta
        adjusted_end = end + delta
        if adjusted_end > len(current):
            raise AgentVfsError("invalid_input", "byte range exceeds current file")
        updated = current[:adjusted_start] + replacement + current[adjusted_end:]
        with open(filename, "r+b") as stream:
            stream.seek(0)
            stream.write(updated)
            stream.truncate()
            stream.flush()
            os.fsync(stream.fileno())
        op = {
            "path_hex": path_hex,
            "start": start,
            "end": end,
            "replacement_hex": replacement.hex(),
        }
        self._edit_ops.append(op)
        return dict(op)

    @contextlib.contextmanager
    def tool_call(self, name: str) -> Iterator["Turn"]:
        """Mark edits made inside the block with tool-call provenance."""
        self.client.require_capability("commit-metadata-v2")
        self._last_tool_call = name
        yield self
