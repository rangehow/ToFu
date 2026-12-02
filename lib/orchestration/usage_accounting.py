"""Flow child accounting: settled invocation -> phase -> distinct run summary (Rust-backed)."""

from __future__ import annotations

from copy import deepcopy

from lib.orchestration._rust_bridge import call as _rust_call


def project_child_accounting(source: dict, *, invocation_id: str = '') -> dict:
    """Copy settled facts, preserving absent usage vs explicit numeric zero."""
    return _rust_call('usage.project_child_accounting', {
        'source': source if isinstance(source, dict) else {},
        'invocation_id': str(invocation_id or ''),
    })


class FlowUsageLedger:
    """One immutable terminal receipt per child, O(invocations), no raw rows."""

    def __init__(self):
        self._receipts: dict[str, dict] = {}

    def record(self, projection: dict) -> None:
        accounting = projection.get('usageAccounting') or {}
        identity = accounting.get('invocationId')
        if not identity:
            return
        receipt = deepcopy({
            'usageAccounting': accounting,
            **{key: projection[key] for key in ('usage', 'cost') if key in projection},
        })
        previous = self._receipts.get(identity)
        if previous is not None and previous != receipt:
            raise ValueError('Conflicting Flow child accounting receipt')
        self._receipts[identity] = receipt

    def summary(self) -> dict:
        return _rust_call('usage.summarize_receipts', {
            'receipts': list(self._receipts.values()),
        })
