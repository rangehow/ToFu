"""Whole-definition orchestration validator (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration._subflow_contract import validate_subflow_node
from lib.orchestration.validation_issues import ValidationIssueList


def _validate_subflow_node(node: dict, where: str, params: dict, errors: list, warnings: list,
                           depth: int, seen_refs: frozenset[str], path: str = '') -> None:
    validate_subflow_node(
        node, where, params, errors, warnings, depth, seen_refs,
        lambda child, d, s: validate_definition(child, _depth=d, _seen_refs=s), path=path,
    )


def validate_definition(defn: Any, *, _depth: int = 0,
                        _seen_refs: frozenset[str] = frozenset()) -> dict[str, Any]:
    verdict = _rust_call('validate.definition', {'definition': defn, 'depth': _depth, 'seen_refs': list(_seen_refs)})
    errors, warnings = ValidationIssueList('error'), ValidationIssueList('warning')
    for d in verdict.get('diagnostics') or []:
        (errors if d.get('severity') == 'error' else warnings).add(
            d.get('message', ''), code=d.get('code', ''), path=d.get('path', ''))
    return {'ok': bool(verdict['ok']), 'errors': errors, 'warnings': warnings,
            'diagnostics': list(verdict.get('diagnostics') or [])}


__all__ = ['_validate_subflow_node', 'validate_definition']
