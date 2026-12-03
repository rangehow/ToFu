"""Compile generated conversation-sync schemas via the pure-Rust validator."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb

SuccessPredicate = Callable[[Any], bool]
_sc, _enc = _rb.op("schema"), _rb.encode_for_validation


class RustSchemaHandle:
    __slots__ = ("_encoded_schemas", "_names", "_epoch", "_set_id")

    def __init__(self, schemas: Mapping[str, Any]) -> None:
        self._encoded_schemas = _enc(dict(schemas))
        self._names = tuple(schemas.keys())
        self._epoch, self._set_id = -1, 0

    def set_id(self) -> int:
        epoch = _rb.daemon_epoch()
        if self._epoch != epoch or not self._set_id:
            self._set_id = int(_sc("register", schemas=self._encoded_schemas))
            self._epoch = _rb.daemon_epoch()
        return self._set_id

    @property
    def names(self) -> tuple[str, ...]:
        return self._names


def json_values_equal(left: Any, right: Any) -> bool:
    return bool(_sc("json_values_equal", left=_enc(left), right=_enc(right)))


def predicates_for_handle(handle: RustSchemaHandle) -> dict[str, SuccessPredicate]:
    return {
        name: (lambda value, _n=name, _h=handle: bool(_sc("check", set_id=_h.set_id(), schema_name=_n, value=_enc(value))))
        for name in handle.names
    }


def compile_success_predicates(schemas: Mapping[str, Any]) -> dict[str, SuccessPredicate]:
    return predicates_for_handle(RustSchemaHandle(schemas))


__all__ = ["RustSchemaHandle", "SuccessPredicate", "compile_success_predicates", "json_values_equal", "predicates_for_handle"]
