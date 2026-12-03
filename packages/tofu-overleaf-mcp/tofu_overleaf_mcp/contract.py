"""Packaged wire schema, bounded validation and stable export error codes."""
from __future__ import annotations

from functools import cache
import json
from pathlib import Path
from typing import Any

from . import _ops_rust_bridge as _ops_bridge


class ExportError(ValueError):
    """Public code only: never include URLs, cookies or upstream response bodies."""


def _export_rpc(op: str, payload: dict[str, Any] | None = None) -> Any:
    try:
        return _ops_bridge.call(op, payload)
    except _ops_bridge.RustRpcError as exc:
        if exc.error_type == 'ExportError':
            raise ExportError(exc.message) from None
        raise


@cache
def schema() -> dict:
    return json.loads(Path(__file__).with_name('paper_build.generated.json').read_text())


def limit(name: str) -> int:
    return schema()['x-resource-limits'][name]


def definition(name: str) -> dict:
    return _export_rpc('overleaf_mcp.contract_definition', {'name': name})


@cache
def validator(name: str):
    from jsonschema import Draft202012Validator
    return Draft202012Validator(definition(name))


def validate(value: dict, name: str) -> dict:
    try:
        return _export_rpc('overleaf_mcp.contract_validate', {'value': value, 'name': name})
    except ExportError:
        raise
    except (ValueError, TypeError, RecursionError) as exc:
        raise ExportError('export_contract') from exc
