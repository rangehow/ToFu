"""Runtime decoding against the generated conversation-sync schemas in Rust."""

from __future__ import annotations

from typing import Any

from lib.conversation_sync import _rust_bridge as _rb
from lib.conversation_sync.compiled_validation import RustSchemaHandle, predicates_for_handle
from lib.conversation_sync.generated_contract import OPENAPI_SCHEMAS

_SCHEMA_HANDLE = RustSchemaHandle(OPENAPI_SCHEMAS)
_SUCCESS_PREDICATES = predicates_for_handle(_SCHEMA_HANDLE)
_sc, _enc = _rb.op("schema"), _rb.encode_for_validation


class ContractViolation(ValueError):
    def __init__(self, schema_name: str, violations: list[str]):
        self.schema_name, self.violations = schema_name, tuple(violations)
        super().__init__(f"{schema_name} contract violation: " + "; ".join(violations[:3]))


def _validate(schema_value: Any, value: Any, path: str) -> list[str]:
    return list(_sc("validate_inline", set_id=_SCHEMA_HANDLE.set_id(), schema=_enc(schema_value), value=_enc(value), path=path))


def decode(schema_name: str, value: Any) -> Any:
    if schema_name not in OPENAPI_SCHEMAS:
        raise ContractViolation(schema_name, ["schema is not registered"])
    outcome = _sc("decode", set_id=_SCHEMA_HANDLE.set_id(), schema_name=schema_name, value=_enc(value))
    if not outcome["valid"]:
        raise ContractViolation(schema_name, list(outcome["violations"]))
    return value


__all__ = ["ContractViolation", "decode"]
