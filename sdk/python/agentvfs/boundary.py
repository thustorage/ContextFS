"""Automatic commit boundaries built on the WorkspaceSession publication protocol."""

from __future__ import annotations

import threading
import time
from typing import Any, Dict, List, Optional

from .client import AgentVfsError, RepoClient

__all__ = ["AutoCommitSession"]


class AutoCommitSession:
    """Debounce edit notifications into durable session commits.

    ``notify`` marks one editing boundary. The worker commits after ``idle_ms``
    without another notification, while ``flush`` and ``close`` provide explicit
    synchronous boundaries. A CAS conflict is reported rather than resolved by
    discarding edits. Closing after an exception suppresses generations that
    have not started. An in-flight publication or durable intent is NOT rolled
    back or implicitly aborted: the owner must explicitly recover or abort it.
    """

    def __init__(
        self,
        client: RepoClient,
        workspace: str,
        idle_ms: int = 250,
        agent: Optional[str] = None,
        task: Optional[str] = None,
        turn: Optional[int] = None,
    ) -> None:
        if isinstance(idle_ms, bool) or not isinstance(idle_ms, int) or not 1 <= idle_ms <= 60_000:
            raise AgentVfsError("invalid_input", "idle_ms must be in 1..=60000")
        self.client = client
        self.workspace = workspace
        self.agent = agent
        self.task = task
        self.turn = turn
        self.idle_s = idle_ms / 1000.0
        self._condition = threading.Condition(threading.RLock())
        self._generation = 0
        self._completed_generation = 0
        self._last_edit = 0.0
        self._force = False
        self._flushing = False
        self._closed = False
        self._publish_on_close = True
        self._error: Optional[BaseException] = None
        self._pending_edit_ops: List[Dict[str, Any]] = []
        self._tool_call: Optional[str] = None
        self._successful_commits = 0
        self._last_result: Optional[Dict[str, Any]] = None
        self._thread = threading.Thread(
            target=self._run,
            name=f"agentvfs-quiesce-{workspace}",
            daemon=True,
        )
        self._thread.start()

    def __enter__(self) -> "AutoCommitSession":
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> bool:
        try:
            self.close(publish=exc_type is None)
        except BaseException:
            if exc_type is None:
                raise
        return False

    @property
    def last_result(self) -> Optional[Dict[str, Any]]:
        with self._condition:
            return self._last_result

    def _check_open_locked(self) -> None:
        if self._error is not None:
            raise self._error
        if self._closed:
            raise AgentVfsError("would_block", "quiesce session is closed")

    def notify(
        self,
        tool_call: Optional[str] = None,
        edit_ops: Optional[List[Dict[str, Any]]] = None,
    ) -> int:
        """Record a completed edit and return its monotonically increasing generation."""
        with self._condition:
            self._check_open_locked()
            self._generation += 1
            self._last_edit = time.monotonic()
            if tool_call is not None:
                self._tool_call = tool_call
            if edit_ops:
                self._pending_edit_ops.extend(edit_ops)
            self._condition.notify_all()
            return self._generation

    def flush(self) -> Optional[Dict[str, Any]]:
        """Synchronously publish all edits observed before this call returns."""
        with self._condition:
            if self._closed:
                if self._error is not None:
                    raise self._error
                return self._last_result
            self._check_open_locked()
            self._force = True
            self._condition.notify_all()
            while self._flushing or self._completed_generation < self._generation:
                if self._error is not None:
                    raise self._error
                self._condition.wait()
            if self._error is not None:
                raise self._error
            return self._last_result

    def close(self, publish: bool = True) -> Optional[Dict[str, Any]]:
        """Stop the worker, optionally publishing the final pending generation.

        With ``publish=False``, only work that has not started is suppressed;
        in-flight intents remain available for explicit recover/abort.
        """
        with self._condition:
            if not self._closed:
                self._closed = True
                self._publish_on_close = publish
                self._force = True
                self._condition.notify_all()
        if threading.current_thread() is not self._thread:
            self._thread.join()
        with self._condition:
            if self._error is not None:
                raise self._error
            return self._last_result

    def _run(self) -> None:
        while True:
            with self._condition:
                while True:
                    if self._closed and (
                        not self._publish_on_close
                        or self._completed_generation == self._generation
                    ):
                        return
                    if self._completed_generation == self._generation:
                        self._condition.wait()
                        continue
                    remaining = 0.0 if self._force or self._closed else (
                        self._last_edit + self.idle_s - time.monotonic()
                    )
                    if remaining > 0:
                        self._condition.wait(timeout=remaining)
                        continue
                    target = self._generation
                    target_turn = (
                        self.turn + self._successful_commits
                        if self.turn is not None
                        else None
                    )
                    target_tool_call = self._tool_call
                    target_edit_ops = self._pending_edit_ops
                    self._pending_edit_ops = []
                    self._tool_call = None
                    self._force = False
                    self._flushing = True
                    break
            try:
                result = self.client._commit_workspace_session(
                    self.workspace,
                    agent=self.agent,
                    task=self.task,
                    turn=target_turn,
                    tool_call=target_tool_call,
                    edit_ops=target_edit_ops or None,
                )
            except BaseException as error:
                with self._condition:
                    self._error = error
                    self._flushing = False
                    self._condition.notify_all()
                return
            with self._condition:
                self._last_result = result
                self._successful_commits += 1
                self._completed_generation = target
                self._flushing = False
                self._condition.notify_all()
