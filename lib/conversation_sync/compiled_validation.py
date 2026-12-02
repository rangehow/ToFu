"""Compile generated conversation-sync schemas via the pure-Rust validator.

All JSON-Schema compilation, tagged-union dispatch, Unicode code-point bounds,
regex pattern matching, and strict JSON equality execute inside
`packages/tofu-conversation-sync`.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb

SuccessPredicate = Callable[[Any], bool]


class RustSchemaHandle:
    """Lazy, restart-resilient handle to a compiled Rust schema set."""

    __slots__ = ("_encoded_schemas", "_names", "_epoch", "_set_id")

    def __init__(self, schemas: Mapping[str, Any]) -> None:
        self._encoded_schemas = _rb.encode_for_validation(dict(schemas))
        self._names = tuple(schemas.keys())
        self._epoch = -1
        self._set_id = 0

    def set_id(self) -> int:
        epoch = _rb.daemon_epoch()
        if self._epoch != epoch or not self._set_id:
            self._set_id = int(_rb.call("schema", {
                "action": "register",
                "schemas": self._encoded_schemas,
            }))
            self._epoch = _rb.daemon_epoch()
        return self._set_id

    @property
    def names(self) -> tuple[str, ...]:
        return self._names


def json_values_equal(left: Any, right: Any) -> bool:
    """Compare JSON values without Python's ``True == 1`` coercion."""
    return bool(_rb.call("schema", {
        "action": "json_values_equal",
        "left": _rb.encode_for_validation(left),
        "right": _rb.encode_for_validation(right),
    }))


def predicates_for_handle(handle: RustSchemaHandle) -> dict[str, SuccessPredicate]:
    """Build per-schema predicate callables backed by one Rust schema set."""
    predicates: dict[str, SuccessPredicate] = {}
    for schema_name in handle.names:
        def _check(value: Any, *, _name: str = schema_name, _h: RustSchemaHandle = handle) -> bool:
            return bool(_rb.call("schema", {
                "action": "check",
                "set_id": _h.set_id(),
                "schema_name": _name,
                "value": _rb.encode_for_validation(value),
            }))
        predicates[schema_name] = _check
    return predicates


def compile_success_predicates(
    schemas: Mapping[str, Any],
) -> dict[str, SuccessPredicate]:
    """Return one compiled predicate table backed by the Rust validator."""
    return predicates_for_handle(RustSchemaHandle(schemas))


__all__ = [
    "RustSchemaHandle",
    "SuccessPredicate",
    "compile_success_predicates",
    "json_values_equal",
    "predicates_for_handle",
]
