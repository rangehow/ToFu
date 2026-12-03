"""Definition validation for optional Typed-I/O port declarations (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.validation_issues import report_validation_issue


def _validate_node_io(node: dict, where: str, params: dict, ids: set, id_to_node: dict,
                      errors: list, warnings: list, path: str = '') -> None:
    del node
    res = _rust_call('io.validate_node_io', {
        'where': where, 'params': params, 'ids': list(ids), 'id_to_node': id_to_node, 'path': path,
    })
    for target, key in ((errors, 'errors'), (warnings, 'warnings')):
        for d in res[key]:
            report_validation_issue(target, d['message'], code=d['code'], path=d['path'])


__all__ = ['_validate_node_io']
