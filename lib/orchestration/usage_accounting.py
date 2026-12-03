"""Flow child accounting: settled invocation -> phase -> distinct run summary (Rust-backed)."""

from __future__ import annotations

from copy import deepcopy

from lib.orchestration._rust_bridge import call as _rust_call


def project_child_accounting(source: dict, *, invocation_id: str = '') -> dict:
    return _rust_call('usage.project_child_accounting', {
        'source': source if isinstance(source, dict) else {}, 'invocation_id': str(invocation_id or ''),
    })


class FlowUsageLedger:
    def __init__(self):
        self._receipts: dict[str, dict] = {}

    def record(self, projection: dict) -> None:
        accounting = projection.get('usageAccounting') or {}
        identity = accounting.get('invocationId')
        if not identity:
            return
        receipt = deepcopy({'usageAccounting': accounting, **{k: projection[k] for k in ('usage', 'cost') if k in projection}})
        prev = self._receipts.get(identity)
        if prev is not None and prev != receipt:
            raise ValueError('Conflicting Flow child accounting receipt')
        self._receipts[identity] = receipt

    def summary(self) -> dict:
        return _rust_call('usage.summarize_receipts', {'receipts': list(self._receipts.values())})
