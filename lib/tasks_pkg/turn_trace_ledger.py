"""Pure bounded-priority timing ledger (single-path Rust delegation)."""
from __future__ import annotations

from lib.tasks_pkg._core_rust_bridge import call as _rust_call


def disjoint_summary(spans, t0, t1, priorities):
    return _rust_call('turn_trace.disjoint_summary', {
        'spans': list(spans),
        't0': int(t0),
        't1': int(t1),
        'priorities': [[k, b] for k, b in priorities],
    })
