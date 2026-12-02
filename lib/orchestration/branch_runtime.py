"""Focused one-of-many routing boundary for orchestration graphs.

The graph interpreter decides when a branch control is entered.  This module
owns candidate projection, optional classifier execution, deterministic
fallback and the canonical ``branch_pick`` event.  Agent lifecycle details
remain behind the injected classifier port.
"""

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
    def _classifier_choice(
        verdict: str, labels: dict[str, str],
    ) -> str | None:
        """Return one unambiguous label mention from classifier output."""
        return _rust_call('runtime.classifier_choice', {
            'verdict': str(verdict or ''),
            'labels': dict(labels or {}),
        })

    def __init__(
        self,
        *,
        navigator: OrchestrationBranchNavigatorPort,
        nodes: dict[str, dict],
        successors: Callable[[str], list[str]],
        run_classifier: Callable[[dict, str], str],
        emit: Callable[[dict], None],
    ) -> None:
        self._navigator = navigator
        self._nodes = nodes
        self._successors = successors
        self._run_classifier = run_classifier
        self._emit = emit

    def run(self, branch_id: str, context: str) -> str | None:
        """Return the selected successor, falling back to edge order."""
        native_branch = getattr(self._navigator, 'supports_native_branch', lambda: False)()
        if native_branch:
            configured_classifier = (self._nodes[branch_id].get('params') or {}).get('classifier')
            next_nodes, needs_classifier = self._navigator.branch_plan(branch_id, bool(configured_classifier))
        else:
            next_nodes = list(self._successors(branch_id))
        if not next_nodes:
            self._emit({
                'type': 'branch_pick',
                'node_id': branch_id,
                'chosen': None,
                'options': 0,
            })
            return None

        node = self._nodes[branch_id]
        params = node.get('params') or {}
        classifier_role = params.get('classifier')
        chosen = None if native_branch else next_nodes[0]
        how = 'first-edge'

        labels = {}
        verdict = ''
        if (needs_classifier if native_branch else (classifier_role and len(next_nodes) > 1)):
            labels = {
                target: self._navigator.node_label(target)
                for target in next_nodes
            }
            prompt = (
                f'{context}\n\n## Routing decision\n'
                'Choose exactly ONE next step by replying with its label.\n'
                'Options: '
                + ', '.join(f'{label!r}' for label in labels.values())
            )
            classifier = {
                'id': f'{branch_id}__classifier',
                'type': 'role',
                'role': classifier_role,
                'name': f'{node.get("name") or "branch"} classifier',
                'params': {
                    'objective': prompt,
                    'tier': params.get('tier') or 'light',
                },
            }
            verdict = self._run_classifier(classifier, context)
            if not native_branch:
                classifier_choice = self._classifier_choice(verdict, labels)
                if classifier_choice is not None:
                    chosen, how = classifier_choice, 'classifier'

        if native_branch:
            chosen, classifier_selected = self._navigator.branch_choose(branch_id, verdict, labels)
            how = 'classifier' if classifier_selected else 'first-edge'

        self._emit({
            'type': 'branch_pick',
            'node_id': branch_id,
            'chosen': chosen,
            'options': len(next_nodes),
            'how': how,
        })
        logger.info(
            '[FlowBranch] %s → %s (of %d, %s)',
            branch_id, chosen, len(next_nodes), how,
        )
        return chosen


__all__ = [
    'OrchestrationBranchNavigatorPort',
    'OrchestrationBranchRuntime',
]
