"""Resumable multi-agent integration built on durable fan-in and merge plans."""

from __future__ import annotations

import hashlib
import os
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Any, Callable, Dict, List, Optional, Sequence

from .client import AgentVfsError, RepoClient

__all__ = ["ConflictTask", "IntegrationCoordinator", "Member"]


@dataclass(frozen=True)
class Member:
    name: str
    workspace: str
    branch: str
    head: Optional[str]
    root: Optional[str] = None


@dataclass(frozen=True)
class ConflictTask:
    operation_id: str
    source: str
    source_commit: str
    plan: Dict[str, Any]


class IntegrationCoordinator:
    """Coordinate explicit members without adding another persistent control plane.

    Fan-in reports pin source commits and own recovery. Resolution callbacks
    return a host workspace containing custom content at every conflict path.
    """

    def __init__(
        self,
        client: RepoClient,
        target_workspace: str,
        agent: str = "coordinator",
        task: str = "collaboration",
    ) -> None:
        self.client = client
        self.target_workspace = target_workspace
        self.agent = agent
        self.task = task

    def enroll(
        self,
        name: str,
        from_head: str,
        root: Optional[str] = None,
        branch: Optional[str] = None,
        workspace: Optional[str] = None,
    ) -> Member:
        branch = branch or f"agents/{name}/main"
        workspace = workspace or f"agent-{name}"
        info = self.client.workspace_create(
            workspace, branch, from_head=from_head, root=root
        )
        return Member(name, workspace, branch, info["head"], root)

    def _watch_slot(self, member: Member) -> str:
        identity = f"{self.target_workspace}\0{member.workspace}\0{member.branch}"
        digest = hashlib.sha256(identity.encode("utf-8")).hexdigest()[:20]
        return f"watch-{digest}"

    def wait_heads(
        self,
        members: Sequence[Member],
        known_heads: Optional[Dict[str, Optional[str]]] = None,
        timeout_ms: int = 30000,
        overall_timeout: float = 120.0,
        on_watching: Optional[Callable[[], None]] = None,
    ) -> Dict[str, str]:
        """Wait until every member moves, resuming watches after coalescing/timeouts."""
        if not members:
            return {}
        known = (
            known_heads
            if known_heads is not None
            else {member.name: member.head for member in members}
        )
        attached = {item["id"]: item for item in self.client.workspace_list()}
        slots = {member.name: self._watch_slot(member) for member in members}
        for member in members:
            if member.name not in known:
                raise AgentVfsError(
                    "invalid_input", f"no known head for member '{member.name}'"
                )
            current = attached.get(slots[member.name])
            if current is not None and current["branch"] != member.branch:
                raise AgentVfsError(
                    "invalid_input",
                    f"watch slot '{slots[member.name]}' is attached to "
                    f"'{current['branch']}', not '{member.branch}'",
                )

        created: List[str] = []
        try:
            for member in members:
                slot = slots[member.name]
                if slot not in attached:
                    self.client.workspace_attach(slot, branch=member.branch)
                    created.append(slot)
            if on_watching is not None:
                on_watching()
            deadline = time.monotonic() + overall_timeout

            def wait_one(member: Member) -> tuple[str, str]:
                watcher = RepoClient(self.client.socket_path, timeout=self.client.timeout)
                head = known[member.name]
                while True:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise AgentVfsError(
                            "timeout", f"member '{member.name}' did not advance in time"
                        )
                    wait_ms = min(timeout_ms, max(0, int(remaining * 1000)))
                    result = watcher.watch(
                        slots[member.name], known_head=head, timeout_ms=wait_ms
                    )
                    head = result["head"]
                    if result["changed"]:
                        if head is None:
                            raise AgentVfsError(
                                "protocol",
                                f"member '{member.name}' changed to an unborn head",
                            )
                        return member.name, head

            with ThreadPoolExecutor(max_workers=len(members)) as pool:
                return dict(pool.map(wait_one, members))
        finally:
            for slot in reversed(created):
                self.client.workspace_detach(slot)

    def integrate(
        self,
        operation_id: str,
        members: Sequence[Member],
        continue_on_conflict: bool = True,
        turn: Optional[int] = None,
        tool_call: Optional[str] = None,
        label: Optional[str] = None,
    ) -> Dict[str, Any]:
        return self.client.fan_in(
            self.target_workspace,
            operation_id,
            [member.branch for member in members],
            continue_on_conflict=continue_on_conflict,
            agent=self.agent,
            task=self.task,
            turn=turn,
            tool_call=tool_call,
            label=label,
        )

    def recover(self, operation_id: str) -> Dict[str, Any]:
        """Repair published plans and resume any resolved conflict steps."""
        return self.client.fan_in_continue(self.target_workspace, operation_id)

    def open_conflicts(self, report: Dict[str, Any]) -> List[ConflictTask]:
        tasks: List[ConflictTask] = []
        for step in report["steps"]:
            status = step["status"]
            if not isinstance(status, dict):
                continue
            conflicted = status.get("Conflicted")
            if conflicted is None:
                continue
            plan_id = conflicted["plan"]["id"]
            plan = self.client.merge_status(plan_id)
            tasks.append(
                ConflictTask(
                    report["operation_id"],
                    step["source"],
                    step["source_commit"],
                    plan,
                )
            )
        return tasks

    def resolution_workspace(
        self,
        task: ConflictTask,
        workspace: str,
        root: str,
        branch: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Create or reattach a host workspace at the plan's exact ours commit.

        A replanned conflict needs a new slot/root: its default branch changes
        with the plan id, and an older plan's slot is deliberately rejected.
        """
        branch = branch or f"resolutions/{task.plan['id']}"
        attached = {item["id"]: item for item in self.client.workspace_list()}
        current = attached.get(workspace)
        if current is not None:
            if current["branch"] != branch:
                raise AgentVfsError(
                    "invalid_input",
                    f"resolution slot '{workspace}' is attached to "
                    f"'{current['branch']}', not '{branch}'",
                )
            current_root = current.get("root")
            if current_root is None or os.path.realpath(current_root) != os.path.realpath(
                root
            ):
                raise AgentVfsError(
                    "invalid_input",
                    f"resolution slot '{workspace}' is attached to "
                    f"'{current_root}', not host root '{root}'",
                )
            return current
        metadata = os.path.join(root, ".agentvfs", "workspace.json")
        if os.path.exists(metadata):
            return self.client.workspace_attach(workspace, root=root)
        return self.client.workspace_create(
            workspace,
            branch,
            from_head=task.plan["ours"],
            root=root,
        )

    def resolve_conflicts(
        self,
        report: Dict[str, Any],
        resolver: Callable[[ConflictTask], str],
        max_rounds: int = 4,
    ) -> Dict[str, Any]:
        """Resolve custom content and continue until no conflict remains or progress stops.

        The callback runs only for an open plan and returns its resolution
        workspace. A ready plan is continued without calling the callback,
        which is the crash-recovery path. Changed conflicts after replan are
        presented as new tasks and must be resolved again.
        """
        report = self.recover(report["operation_id"])
        for _ in range(max_rounds):
            tasks = self.open_conflicts(report)
            if not tasks:
                return report
            for task in tasks:
                if task.plan["status"] != "open":
                    continue
                workspace = resolver(task)
                if not workspace:
                    raise AgentVfsError(
                        "invalid_input", "conflict resolver returned no workspace"
                    )
                for conflict in task.plan["conflicts"]:
                    if conflict.get("resolution") is not None:
                        continue
                    self.client.merge_resolve(
                        task.plan["id"],
                        path_hex=conflict["path_hex"],
                        resolution="workspace",
                        workspace=workspace,
                    )
            report = self.client.fan_in_continue(
                self.target_workspace, report["operation_id"]
            )
        remaining = self.open_conflicts(report)
        if remaining:
            raise AgentVfsError(
                "would_block",
                f"{len(remaining)} conflict step(s) still need resolution after "
                f"{max_rounds} rounds",
            )
        return report
