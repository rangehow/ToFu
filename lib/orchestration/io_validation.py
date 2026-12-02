"""Definition validation for optional Typed-I/O port declarations (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.validation_issues import report_validation_issue


def _validate_node_io(node: dict, where: str, params: dict, ids: set,
                      id_to_node: dict, errors: list, warnings: list,
                      path: str = '') -> None:
    """Validate one node's optional ``params.io`` contract."""
    del node
    res = _rust_call('io.validate_node_io', {
        'where': where,
        'params': params,
        'ids': list(ids),
        'id_to_node': id_to_node,
        'path': path,
    })
    for diag in res['errors']:
        report_validation_issue(
            errors, diag['message'], code=diag['code'], path=diag['path'])
    for diag in res['warnings']:
        report_validation_issue(
            warnings, diag['message'], code=diag['code'], path=diag['path'])


__all__ = ['_validate_node_io']
