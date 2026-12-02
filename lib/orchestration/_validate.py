"""Whole-definition orchestration validator (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration._subflow_contract import validate_subflow_node
from lib.orchestration.validation_issues import ValidationIssueList


def _validate_subflow_node(node: dict, where: str, params: dict,
                           errors: list, warnings: list,
                           depth: int, seen_refs: frozenset[str],
                           path: str = '') -> None:
    """Compatibility wrapper around the focused subflow contract."""
    validate_subflow_node(
        node, where, params, errors, warnings, depth, seen_refs,
        lambda child, child_depth, child_seen_refs: validate_definition(
            child, _depth=child_depth, _seen_refs=child_seen_refs),
        path=path,
    )


def validate_definition(defn: Any, *, _depth: int = 0,
                        _seen_refs: frozenset[str] = frozenset()) \
        -> dict[str, Any]:
    """Validate a definition without I/O or input mutation."""
    verdict = _rust_call('validate.definition', {
        'definition': defn,
        'depth': _depth,
        'seen_refs': list(_seen_refs),
    })
    errors = ValidationIssueList('error')
    warnings = ValidationIssueList('warning')
    for diag in verdict.get('diagnostics') or []:
        target = errors if diag.get('severity') == 'error' else warnings
        target.add(
            diag.get('message', ''),
            code=diag.get('code', ''),
            path=diag.get('path', ''),
        )
    return {
        'ok': bool(verdict['ok']),
        'errors': errors,
        'warnings': warnings,
        'diagnostics': list(verdict.get('diagnostics') or []),
    }


__all__ = ['_validate_subflow_node', 'validate_definition']
