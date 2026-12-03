"""Focused one-of-many routing boundary for orchestration graphs (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from typing import Protocol

from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call

logger = get_logger(__name__)


class OrchestrationBranchNavigatorPort(Protocol):
    def node_label(self, node_id: str) -> str: ...


class OrchestrationBranchRuntime:
    """Select one successor for a branch control node."""

    @staticmethod
    def _classifier_choice(verdict: str, labels: dict[str, str]) -> str | None:
        return _rust_call('runtime.classifier_choice', {
            'verdict': str(verdict or ''), 'labels': dict(labels or {}),
        })

    def __init__(
        self, *, navigator: OrchestrationBranchNavigatorPort, nodes: dict[str, dict],
        successors: Callable[[str], list[str]],
        run_classifier: Callable[[dict, str], str], emit: Callable[[dict], None],
    ) -> None:
        self._navigator, self._nodes = navigator, nodes
        self._successors, self._run_classifier, self._emit = successors, run_classifier, emit

    def run(self, branch_id: str, context: str) -> str | None:
        native_branch = getattr(self._navigator, 'supports_native_branch', lambda: False)()
        node = self._nodes[branch_id]
        classifier_role = (node.get('params') or {}).get('classifier')
        if native_branch:
            next_nodes, needs_classifier = self._navigator.branch_plan(branch_id, bool(classifier_role))
        else:
            next_nodes = list(self._successors(branch_id))
            needs_classifier = bool(classifier_role and len(next_nodes) > 1)
        if not next_nodes:
            self._emit({'type': 'branch_pick', 'node_id': branch_id, 'chosen': None, 'options': 0})
            return None

        chosen, how, labels, verdict = (None if native_branch else next_nodes[0]), 'first-edge', {}, ''
        if needs_classifier:
            labels = {target: self._navigator.node_label(target) for target in next_nodes}
            classifier = _rust_call('engine.branch_classifier_spec', {
                'branch_id': branch_id, 'node': node, 'context': context, 'labels': labels,
            })
            verdict = self._run_classifier(classifier, context)
            if not native_branch:
                choice = self._classifier_choice(verdict, labels)
                if choice is not None:
                    chosen, how = choice, 'classifier'
        if native_branch:
            chosen, classifier_selected = self._navigator.branch_choose(branch_id, verdict, labels)
            how = 'classifier' if classifier_selected else 'first-edge'
        self._emit({
            'type': 'branch_pick', 'node_id': branch_id,
            'chosen': chosen, 'options': len(next_nodes), 'how': how,
        })
        return chosen


__all__ = ['OrchestrationBranchNavigatorPort', 'OrchestrationBranchRuntime']
