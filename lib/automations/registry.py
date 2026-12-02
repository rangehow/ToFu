"""Explicit action-contract catalogue; never resolves payloads to Python names (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
import json
from types import MappingProxyType
from typing import Any, Iterable

from lib.billing import _rust_bridge
from .conditions import check_json_bounds
from .errors import AutomationError


@dataclass(frozen=True, slots=True)
class ActionContract:
    id: str
    version: int
    input_schema_json: str
    output_schema_json: str
    effect: str
    recovery: str
    required_scopes: tuple[str, ...]

    @property
    def input_schema(self) -> dict:
        return json.loads(self.input_schema_json)

    @property
    def output_schema(self) -> dict:
        return json.loads(self.output_schema_json)

    @classmethod
    def from_document(cls, value: dict) -> ActionContract:
        check_json_bounds(value)
        res = _rust_bridge.call('auto_action_contract_validate_doc', {'value': value}, strict=True)
        return cls(
            res['id'],
            res['version'],
            res['input_schema_json'],
            res['output_schema_json'],
            res['effect'],
            res['recovery'],
            tuple(res['required_scopes']),
        )

    def validate(self, value: Any, *, output: bool = False) -> None:
        check_json_bounds(value)
        schema = self.output_schema if output else self.input_schema
        _rust_bridge.call(
            'auto_action_contract_validate_value',
            {'schema': schema, 'value': value, 'output': output},
            strict=True,
        )

    def document(self) -> dict:
        return {
            'id': self.id,
            'version': self.version,
            'input': self.input_schema,
            'output': self.output_schema,
            'effect': self.effect,
            'recovery': self.recovery,
            'requiredScopes': list(self.required_scopes),
        }


class ActionRegistry:
    """Closed, immutable catalogue assembled at the application boundary."""

    def __init__(self, contracts: Iterable[ActionContract]):
        catalogue = {}
        for contract in contracts:
            if not isinstance(contract, ActionContract) or contract.id in catalogue:
                raise AutomationError('duplicate_action', 'Action registrations must be unique contracts')
            try:
                catalogue[contract.id] = ActionContract.from_document(contract.document())
            except (json.JSONDecodeError, TypeError) as exc:
                raise AutomationError('invalid_action_contract', 'Malformed action registration') from exc
        self._catalogue = MappingProxyType(catalogue)

    def get(self, action_id: str) -> ActionContract:
        try:
            return self._catalogue[action_id]
        except KeyError as exc:
            raise AutomationError('unknown_action', f'Unregistered action: {action_id}') from exc

    def documents(self) -> list[dict]:
        return [self._catalogue[key].document() for key in sorted(self._catalogue)]


@lru_cache(maxsize=1)
def builtin_registry() -> ActionRegistry:
    actions = _rust_bridge.call('auto_builtin_actions')
    return ActionRegistry(
        ActionContract(
            item['id'],
            item['version'],
            item['input_schema_json'],
            item['output_schema_json'],
            item['effect'],
            item['recovery'],
            tuple(item['required_scopes']),
        )
        for item in actions
    )
