"""Agent-driven merge, conflict-report, and explicit-rebase decisions."""

from __future__ import annotations

import json
import os
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, Mapping, Optional

from .client import AgentVfsError, RepoClient

__all__ = ["AgentResolutionLoop", "ResolutionDecision"]

VerifyCallback = Callable[[], Any]
ResolverCallback = Callable[[Dict[str, Any]], "ResolutionDecision"]


@dataclass(frozen=True)
class ResolutionDecision:
    action: str
    resolution: str = "workspace"
    workspace: Optional[str] = None
    choices: Mapping[str, str] = field(default_factory=dict)
    analysis: str = ""
    verify: Optional[VerifyCallback] = None

    @classmethod
    def merge(
        cls,
        resolution: str = "workspace",
        workspace: Optional[str] = None,
        choices: Optional[Mapping[str, str]] = None,
        analysis: str = "",
        verify: Optional[VerifyCallback] = None,
    ) -> "ResolutionDecision":
        return cls("merge", resolution, workspace, choices or {}, analysis, verify)

    @classmethod
    def report(cls, analysis: str) -> "ResolutionDecision":
        return cls("report", analysis=analysis)

    @classmethod
    def rebase(cls, analysis: str = "") -> "ResolutionDecision":
        return cls("rebase", analysis=analysis)


class AgentResolutionLoop:
    def __init__(
        self,
        client: RepoClient,
        workspace: str,
        agent: str = "agent-resolver",
        task: str = "merge-resolution",
        allow_rebase: bool = False,
        report_path: Optional[str] = None,
    ) -> None:
        self.client = client
        self.workspace = workspace
        self.agent = agent
        self.task = task
        self.allow_rebase = allow_rebase
        self.report_path = report_path

    def _emit(self, report: Dict[str, Any]) -> Dict[str, Any]:
        if self.report_path is not None:
            root = os.path.dirname(os.path.abspath(self.report_path))
            os.makedirs(root, exist_ok=True)
            temporary = f"{self.report_path}.tmp-{os.getpid()}"
            with open(temporary, "w", encoding="utf-8") as handle:
                json.dump(report, handle, indent=2, sort_keys=True)
                handle.write("\n")
                handle.flush()
                os.fsync(handle.fileno())
            os.replace(temporary, self.report_path)
            directory = os.open(root, os.O_RDONLY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
        return report

    def _verify(self, decision: ResolutionDecision) -> bool:
        return decision.verify is None or decision.verify() is not False

    def _apply(self, plan: Dict[str, Any], decision: ResolutionDecision) -> Dict[str, Any]:
        for conflict in plan["conflicts"]:
            if conflict.get("resolution") is not None:
                continue
            resolution = decision.choices.get(conflict["path_hex"], decision.resolution)
            if resolution == "regenerate":
                if conflict["file_kind"] != "binary":
                    raise AgentVfsError(
                        "invalid_input",
                        "regenerate is only valid for binary conflicts; use workspace for text",
                    )
                wire_resolution = "workspace"
            else:
                wire_resolution = resolution
            if wire_resolution == "workspace" and not decision.workspace:
                raise AgentVfsError(
                    "invalid_input", "workspace or regenerate resolution requires a workspace id"
                )
            plan = self.client.merge_resolve(
                plan["id"],
                path_hex=conflict["path_hex"],
                resolution=wire_resolution,
                workspace=decision.workspace if wire_resolution == "workspace" else None,
            )
        return plan

    def _merge(self, plan: Dict[str, Any], decision: ResolutionDecision) -> Dict[str, Any]:
        plan = self._apply(plan, decision)
        if not self._verify(decision):
            return self._emit({
                "status": "verification_failed",
                "plan": plan,
                "analysis": decision.analysis,
                "head_unchanged": True,
            })
        publication = self.client.merge_commit(plan["id"], agent=self.agent, task=self.task)
        return self._emit({
            "status": "merged",
            "plan": plan,
            "publication": publication,
            "analysis": decision.analysis,
            "file_kinds": sorted({item["file_kind"] for item in plan["conflicts"]}),
        })

    def _rebase(
        self,
        original_plan: Dict[str, Any],
        decision: ResolutionDecision,
        resolver: ResolverCallback,
    ) -> Dict[str, Any]:
        if not self.allow_rebase:
            raise AgentVfsError(
                "invalid_input",
                "rebase requires allow_rebase=True and an owned, explicitly rewritten branch",
            )
        outcome = self.client.rebase_start(
            self.workspace,
            onto=original_plan["theirs"],
            expected_head=original_plan["ours"],
            allow_rewrite=True,
        )
        while outcome["status"] != "completed":
            rebase = outcome["rebase"]
            plan = rebase["plan"]
            if outcome["status"] == "open":
                step_decision = resolver(plan)
                if step_decision.action == "report":
                    return self._emit({
                        "status": "conflicted",
                        "plan": plan,
                        "rebase": rebase,
                        "analysis": step_decision.analysis,
                        "head_unchanged": True,
                    })
                if step_decision.action != "merge":
                    raise AgentVfsError(
                        "invalid_input", "nested rebase decisions are not supported"
                    )
                plan = self._apply(plan, step_decision)
                if not self._verify(step_decision):
                    return self._emit({
                        "status": "verification_failed",
                        "plan": plan,
                        "rebase": rebase,
                        "analysis": step_decision.analysis,
                        "head_unchanged": True,
                    })
            outcome = self.client.rebase_continue(rebase["id"])
        self.client.merge_abort(original_plan["id"])
        return self._emit({
            "status": "rebased",
            "completion": outcome,
            "analysis": decision.analysis,
            "original_plan": original_plan["id"],
        })

    def resolve(self, plan_id: str, resolver: ResolverCallback) -> Dict[str, Any]:
        plan = self.client.merge_status(plan_id)
        if plan["status"] == "ready":
            publication = self.client.merge_commit(plan_id, agent=self.agent, task=self.task)
            return self._emit({
                "status": "merged",
                "plan": plan,
                "publication": publication,
                "analysis": "deterministic merge required no agent resolution",
            })
        self.client.require_capability("merge-file-kind-v1")
        decision = resolver(plan)
        if decision.action == "report":
            return self._emit({
                "status": "conflicted",
                "plan": plan,
                "analysis": decision.analysis,
                "head_unchanged": True,
            })
        if decision.action == "rebase":
            return self._rebase(plan, decision, resolver)
        if decision.action != "merge":
            raise AgentVfsError("invalid_input", f"unknown resolution action {decision.action!r}")
        return self._merge(plan, decision)
