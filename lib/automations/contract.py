"""Lightweight reader of the one automation schema and lifecycle vocabulary (Rust-backed)."""

from functools import lru_cache
import json
import math
from types import MappingProxyType, SimpleNamespace

from lib.billing import _rust_bridge

_ALLOWED_STORAGE_KINDS = frozenset({
    'admit', 'advance', 'cancel', 'approve', 'definitionUpdate',
    'clockJob', 'taskStartedContext', 'taskStartedJob',
    'eventDeliveryCursor', 'eventSettle', 'projectUpdate',
})


def _is_py_json_compatible(value, max_depth: int = 128) -> bool:
    stack = [(value, 0)]
    while stack:
        item, depth = stack.pop()
        if depth > max_depth:
            return False
        t = type(item)
        if t is dict:
            for k, v in item.items():
                if type(k) is not str:
                    return False
                stack.append((v, depth + 1))
        elif t is list:
            for v in item:
                stack.append((v, depth + 1))
        elif t is float:
            if not math.isfinite(item):
                return False
        elif item is not None and t not in (str, int, bool):
            return False
    return True


@lru_cache(maxsize=1)
def _schema_json() -> str:
    return json.dumps(_rust_bridge.call('auto_definition_schema'), ensure_ascii=False)


def definition_schema() -> dict:
    return json.loads(_schema_json())


LIMITS = MappingProxyType(definition_schema()['x-limits'])
SCHEDULE = MappingProxyType(definition_schema()['x-schedule'])
RUNTIME = MappingProxyType({
    key: tuple(value) if isinstance(value, list) else value
    for key, value in definition_schema()['x-runtime'].items()
})


@lru_cache(maxsize=1)
def _storage_schema_json() -> str:
    return json.dumps(_rust_bridge.call('auto_storage_schema'), ensure_ascii=False)


def storage_schema() -> dict:
    return json.loads(_storage_schema_json())


STORAGE_NAMESPACES = MappingProxyType(storage_schema()['x-namespaces'])
RESERVED_WORKER_TASK_KINDS = MappingProxyType(storage_schema()['x-reservedTaskKinds'])


def _supports_small_context_schema(schema: dict) -> bool:
    if not isinstance(schema, dict) or not _is_py_json_compatible(schema):
        return False
    return bool(_rust_bridge.call('auto_supports_small_context_schema', {'schema': schema}, strict=True))


def _matches_small_context_schema(value, schema: dict) -> bool:
    if not _is_py_json_compatible(value):
        return False
    return bool(_rust_bridge.call('auto_matches_small_context_schema', {'value': value, 'schema': schema}, strict=True))


@lru_cache(maxsize=1)
def _task_started_context_schema() -> tuple[dict, bool]:
    schema = storage_schema()['$defs']['taskStartedContext']
    return schema, _supports_small_context_schema(schema)


def task_started_context_is_valid(value) -> bool:
    schema, supported = _task_started_context_schema()
    if supported:
        return _matches_small_context_schema(value, schema)
    return next(storage_input_validator('taskStartedContext').iter_errors(value), None) is None


class _RustStorageValidator:
    __slots__ = ('_kind',)

    def __init__(self, kind: str) -> None:
        self._kind = kind

    def iter_errors(self, value):
        if not _is_py_json_compatible(value):
            yield SimpleNamespace(message='Invalid JSON value', absolute_path=[])
            return
        res = _rust_bridge.call('auto_validate_storage_input', {'kind': self._kind, 'value': value}, strict=True)
        if not res.get('valid'):
            path_str = str(res.get('path') or '').lstrip('/')
            yield SimpleNamespace(
                message=str(res.get('message') or 'Validation failed'),
                absolute_path=path_str.split('/') if path_str else [],
            )

    def is_valid(self, value) -> bool:
        return next(self.iter_errors(value), None) is None


@lru_cache(maxsize=12)
def storage_input_validator(kind: str):
    if kind not in _ALLOWED_STORAGE_KINDS:
        raise ValueError('Unknown automation storage input')
    return _RustStorageValidator(kind)
