"""Subflow authoring and recursive-validation contract (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.validation_issues import report_validation_issue

#: Shared nesting cap consumed by authoring, validation and execution.
MAX_SUBFLOW_DEPTH = 5

ChildValidator = Callable[[Any, int, frozenset[str]], dict[str, Any]]


def validate_subflow_node(
    node: dict, where: str, params: dict, errors: list, warnings: list,
    depth: int, seen_refs: frozenset[str], validate_child: ChildValidator,
    path: str = '',
) -> None:
    """Validate one embedded/referenced subflow node via Rust + child callback."""
    del node
    header = _rust_call('validate.subflow_node_header', {
        'where': where,
        'params': params,
        'depth': depth,
        'seen_refs': sorted(seen_refs),
        'path': path,
    })
    for issue in header.get('errors') or ():
        report_validation_issue(
            errors, issue['message'], code=issue['code'], path=issue['path'])
    if not header.get('validate_child'):
        return
    verdict = validate_child(
        params.get('definition'), header['child_depth'], seen_refs)
    merged = _rust_call('validate.merge_nested_verdict', {
        'verdict': verdict,
        'message_prefix': header['message_prefix'],
        'path_prefix': header['path_prefix'],
        'fallback_code_prefix': 'subflow.child',
    })
    for issue in merged.get('errors') or ():
        report_validation_issue(
            errors, issue['message'], code=issue['code'], path=issue['path'])
    for issue in merged.get('warnings') or ():
        report_validation_issue(
            warnings, issue['message'], code=issue['code'], path=issue['path'])
