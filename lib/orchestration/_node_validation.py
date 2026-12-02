"""Node-level structural validation for orchestration definitions (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.validation_issues import report_validation_issue

SubflowValidator = Callable[..., None]


def validate_nodes(
    nodes: list,
    errors: list,
    warnings: list,
    *,
    depth: int,
    seen_refs: frozenset[str],
    validate_subflow: SubflowValidator,
) -> tuple[set[str], dict[str, int], int, dict]:
    """Validate all nodes and return graph indexes for later passes."""
    del validate_subflow
    res = _rust_call('validate.nodes', {
        'nodes': nodes,
        'depth': depth,
        'seen_refs': list(seen_refs),
    })
    for diag in res['errors']:
        report_validation_issue(
            errors, diag['message'], code=diag['code'], path=diag['path'])
    for diag in res['warnings']:
        report_validation_issue(
            warnings, diag['message'], code=diag['code'], path=diag['path'])
    return (
        set(res['ids']),
        dict(res['kind_counts']),
        int(res['role_count']),
        dict(res['id_to_node']),
    )


__all__ = ['validate_nodes']
