"""Pure inspection and canonicalization of orchestration definitions (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.orchestration._execution_projection import initial_phase_for_flow as _initial_phase_for_flow
from lib.orchestration._rust_bridge import call as _rust_call


@dataclass(frozen=True)
class PreparedDefinition:
    definition: dict | None
    inspection: dict

    @property
    def valid(self) -> bool: return bool(self.inspection.get('ok'))


def inspect_definition(definition: dict, *, include_plan: bool = False) -> dict:
    result = _rust_call('validate.inspect_definition', {'definition': definition, 'include_plan': False})
    if include_plan:
        from lib.orchestration.plan import compile_plan
        result['plan'] = compile_plan(definition)
    return result


def prepare_definition(definition: dict, *, include_plan: bool = False) -> PreparedDefinition:
    res = _rust_call('validate.prepare_definition', {'definition': definition, 'include_plan': include_plan})
    return PreparedDefinition(res['definition'], res['inspection'])


__all__ = ['PreparedDefinition', 'inspect_definition', 'prepare_definition']
