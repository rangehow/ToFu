"""Shared progress/no-progress ledger for every agent runner (Rust-backed)."""

from __future__ import annotations

from dataclasses import asdict, dataclass, field
from typing import Any, Iterable

from lib.agent_core import _rust_bridge
from lib.agent_core.progress_evidence import _json_default_str


@dataclass
class ProgressLedgerV2:
    """Bounded in-memory detector keyed by calls, world state, and evidence."""

    maximum_evidence_ids: int = 2048
    last_call_signature: str = ''
    last_world_version: str = ''
    last_evidence_signature: str = ''
    no_progress_streak: int = 0
    observed_evidence_ids: set[str] = field(default_factory=set)
    last_nonretryable_failure_signature: str = ''
    nonretryable_failure_streak: int = 0

    def snapshot(self) -> dict[str, Any]:
        """Detached bounded state for a completed-round checkpoint."""
        value = asdict(self)
        value['observed_evidence_ids'] = sorted(self.observed_evidence_ids)
        return {'schema_version': 1, **value}

    def _apply_state(self, state: dict[str, Any]) -> None:
        self.maximum_evidence_ids = int(state['maximum_evidence_ids'])
        self.last_call_signature = str(state['last_call_signature'])
        self.last_world_version = str(state['last_world_version'])
        self.last_evidence_signature = str(state['last_evidence_signature'])
        self.no_progress_streak = int(state['no_progress_streak'])
        self.observed_evidence_ids = set(state['observed_evidence_ids'])
        self.last_nonretryable_failure_signature = str(state['last_nonretryable_failure_signature'])
        self.nonretryable_failure_streak = int(state['nonretryable_failure_streak'])

    @classmethod
    def from_snapshot(cls, value: dict[str, Any]) -> 'ProgressLedgerV2':
        validated = _rust_bridge.call(
            'progress_ledger_from_snapshot',
            {'snapshot': value},
        )
        fields = {k: v for k, v in validated.items() if k != 'schema_version'}
        fields['observed_evidence_ids'] = set(fields['observed_evidence_ids'])
        return cls(**fields)

    def observe(
        self,
        tool_calls: Iterable[Any],
        *,
        world_version: str = '',
        evidence_ids: Iterable[str] = (),
        verification: str = '',
        evidence_complete: bool = False,
    ) -> dict[str, Any]:
        calls = [_json_default_str(c) for c in (tool_calls or ()) if isinstance(c, dict)]
        res = _rust_bridge.call(
            'progress_ledger_observe',
            {
                'state': self.snapshot(),
                'tool_calls': calls,
                'world_version': str(world_version or ''),
                'evidence_ids': [str(v) for v in evidence_ids if str(v)],
                'verification': str(verification or ''),
                'evidence_complete': bool(evidence_complete),
            },
        )
        self._apply_state(res['state'])
        return res['verdict']

    def observe_nonretryable_failures(
        self,
        failure_signatures: Iterable[str] = (),
    ) -> dict[str, Any]:
        """Count rounds where every tool ended in the same terminal failure via Rust."""
        res = _rust_bridge.call(
            'progress_ledger_observe_failures',
            {
                'state': self.snapshot(),
                'failure_signatures': [str(v) for v in failure_signatures],
            },
        )
        self._apply_state(res['state'])
        return res['verdict']


__all__ = ['ProgressLedgerV2']
