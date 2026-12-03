"""Edge-level structural validation for orchestration definitions (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.validation_issues import report_validation_issue


def validate_edges(edges: list, ids: set[str], id_to_node: dict, errors: list, warnings: list) -> None:
    res = _rust_call('validate.edges', {'edges': edges, 'ids': list(ids), 'id_to_node': id_to_node})
    for target, key in ((errors, 'errors'), (warnings, 'warnings')):
        for d in res[key]:
            report_validation_issue(target, d['message'], code=d['code'], path=d['path'])


__all__ = ['validate_edges']
