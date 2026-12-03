"""Pure definition admission and dependency compilation (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import json

from lib.billing import _rust_bridge
from .conditions import check_json_bounds
from .contract import LIMITS
from .errors import AutomationError
from .registry import ActionRegistry, builtin_registry

MAX_DEFINITION_BYTES = LIMITS['definitionBytes']


@dataclass(frozen=True, slots=True)
class PreparedDefinition:
    """Serialized immutable executable data; properties return owned copies."""

    definition_json: str
    ordered_step_ids: tuple[str, ...]
    action_contracts_json: str
    digest: str

    @property
    def definition(self) -> dict:
        return json.loads(self.definition_json)

    @property
    def action_contracts(self) -> dict:
        return json.loads(self.action_contracts_json)


def prepare_definition(value: dict, registry: ActionRegistry | None = None) -> PreparedDefinition:
    check_json_bounds(value)
    reg = registry or builtin_registry()
    payload = {'value': value, 'registry_docs': {doc['id']: doc for doc in reg.documents()}}
    res = _rust_bridge.call('auto_prepare_definition', payload, strict=True)
    if value['trigger']['kind'] == 'schedule':
        from lib.scheduler.calendar import CronSchedule
        try:
            CronSchedule(value['trigger']['schedule'], value['trigger']['timezone'])
        except ValueError as exc:
            raise AutomationError('invalid_schedule', str(exc), path='/trigger/schedule') from exc
    return PreparedDefinition(
        res['definition_json'],
        tuple(res['ordered_step_ids']),
        res['action_contracts_json'],
        res['digest'],
    )
