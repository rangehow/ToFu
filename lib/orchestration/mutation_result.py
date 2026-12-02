"""Framework-neutral result model for orchestration mutations (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, replace
from typing import Final

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.wire_formats import MUTATION_FORMAT

MUTATION_ACCEPTED: Final = 'accepted'
MUTATION_NOT_FOUND: Final = 'not_found'
MUTATION_TERMINAL: Final = 'terminal'
MUTATION_ACTIVE: Final = 'active'
MUTATION_CONFLICT: Final = 'conflict'
MUTATION_PERSISTENCE_FAILED: Final = 'persistence_failed'
MUTATION_TRANSPORT_FAILED: Final = 'transport_failed'

MUTATION_ACTION_ABORT_RUN: Final = 'abort_run'
MUTATION_ACTION_DELETE_RUN: Final = 'delete_run'
MUTATION_ACTION_APPROVE_GATE: Final = 'approve_gate'
MUTATION_ACTION_INPUT_GATE: Final = 'input_gate'
MUTATION_ACTION_TRANSITION_RUN: Final = 'transition_run'

MUTATION_RETRYABLE_REASONS: Final = frozenset({MUTATION_PERSISTENCE_FAILED})


@dataclass(frozen=True)
class OrchestrationMutationResult:
    """Canonical result for one state-changing operation."""

    ok: bool
    reason: str = ''
    run_status: str = ''
    action: str = ''
    target_id: str = ''

    def _wire(self) -> dict:
        return {
            'ok': bool(self.ok),
            'reason': str(self.reason or ''),
            'run_status': str(self.run_status or ''),
            'action': str(self.action or ''),
            'target_id': str(self.target_id or ''),
        }

    @property
    def canonical_reason(self) -> str:
        return self.payload()['reason']

    @property
    def retryable(self) -> bool:
        return bool(self.payload()['retryable'])

    @property
    def reconcile_required(self) -> bool:
        return bool(self.payload()['reconcile_required'])

    @property
    def target_exists(self) -> bool | None:
        return self.payload()['target_exists']

    @property
    def resource_terminal(self) -> bool | None:
        return self.payload()['resource_terminal']

    def scoped(
        self,
        action: str,
        target_id: str = '',
    ) -> OrchestrationMutationResult:
        return replace(
            self,
            action=str(action or self.action),
            target_id=str(target_id or self.target_id),
        )

    def payload(self) -> dict:
        return _rust_call('lifecycle.mutation_payload', {'mutation': self._wire()})


RunMutationResult = OrchestrationMutationResult

__all__ = [
    'MUTATION_ACCEPTED', 'MUTATION_ACTION_ABORT_RUN',
    'MUTATION_ACTION_APPROVE_GATE', 'MUTATION_ACTION_DELETE_RUN',
    'MUTATION_ACTION_INPUT_GATE', 'MUTATION_ACTION_TRANSITION_RUN',
    'MUTATION_ACTIVE', 'MUTATION_CONFLICT', 'MUTATION_FORMAT',
    'MUTATION_NOT_FOUND', 'MUTATION_PERSISTENCE_FAILED',
    'MUTATION_RETRYABLE_REASONS', 'MUTATION_TERMINAL',
    'MUTATION_TRANSPORT_FAILED', 'OrchestrationMutationResult',
    'RunMutationResult',
]
