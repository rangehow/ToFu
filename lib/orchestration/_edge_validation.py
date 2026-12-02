"""Edge-level structural validation for orchestration definitions (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.validation_issues import report_validation_issue


def validate_edges(
    edges: list,
    ids: set[str],
    id_to_node: dict,
    errors: list,
    warnings: list,
) -> None:
    """Validate graph edges against the node indexes from the first pass."""
    res = _rust_call('validate.edges', {
        'edges': edges,
        'ids': list(ids),
        'id_to_node': id_to_node,
    })
    for diag in res['errors']:
        report_validation_issue(
            errors, diag['message'], code=diag['code'], path=diag['path'])
    for diag in res['warnings']:
        report_validation_issue(
            warnings, diag['message'], code=diag['code'], path=diag['path'])


__all__ = ['validate_edges']
