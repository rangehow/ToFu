"""Focused structural re-plan boundary for orchestration loops (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable, Collection
from typing import Protocol

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.progress import REPLAN_SUMMARY_CHARS


class OrchestrationReplanProgressPort(Protocol):
    def build_replan_summary(self, transcript: list[dict], *, verifier_roles: Collection[str], limit: int) -> str: ...


class OrchestrationReplanTranscriptPort(Protocol):
    def snapshot(self) -> list[dict]: ...


class OrchestrationReplanRuntime:
    """Build and run one bounded Planner delta for a structural defect."""

    def __init__(
        self, *, nodes: dict[str, dict], progress: OrchestrationReplanProgressPort,
        transcript: OrchestrationReplanTranscriptPort, run_role: Callable[[dict, str], str],
        verifier_roles: Collection[str], summary_limit: int = REPLAN_SUMMARY_CHARS,
    ) -> None:
        self._nodes, self._progress, self._transcript = nodes, progress, transcript
        self._run_role = run_role
        self._verifier_roles = frozenset(verifier_roles)
        self._summary_limit = max(1, int(summary_limit))

    def progress_summary(self) -> str:
        return self._progress.build_replan_summary(
            self._transcript.snapshot(), verifier_roles=self._verifier_roles, limit=self._summary_limit,
        )

    def run(self, planner_id: str, context: str, defect: str | None, replan: int) -> str:
        built = _rust_call('runtime.build_replan_payload', {
            'planner_node': self._nodes[planner_id], 'context': context or '',
            'defect': defect, 'progress': self.progress_summary(), 'replan': int(replan),
        })
        return self._run_role(built['planner_node'], built['context'])


__all__ = ['OrchestrationReplanProgressPort', 'OrchestrationReplanRuntime', 'OrchestrationReplanTranscriptPort']
