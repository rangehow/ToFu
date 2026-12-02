"""Logical round frontier for one resumed conversation Turn.

Entry point: continuation_round_counters. Retained receipts are evidence, not
work to execute. Producer identities keep their audit meaning; legacy local
counter resets are folded in chronological order without rewriting history.
"""
from __future__ import annotations

from collections.abc import Mapping, Sequence

from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tool_results.tool_round_identity import execution_identity, tool_round_batches


def continuation_round_counters(rounds: Sequence[Mapping]) -> tuple[int, int]:
    """Return (next zero-based model round, last allocated root tool ordinal)."""
    batch_llm_rows = []
    for batch in tool_round_batches(rounds):
        row = next((r for r in batch if isinstance(r, Mapping)
                    and type(r.get('llmRound')) is int
                    and r['llmRound'] >= 0), None)
        if row is not None:
            batch_llm_rows.append({
                'llmRound': row['llmRound'],
                'scope': execution_identity(row),
            })
    tool_rows = [
        {
            'toolCallId': row.get('toolCallId'),
            'source': row.get('source'),
            'roundNum': row.get('roundNum'),
            'scope': execution_identity(row),
        }
        for row in rounds
        if isinstance(row, Mapping)
    ]
    res = _bridge.call('execution_and_rounds.continuation_round_counters', {
        'batch_llm_rows': batch_llm_rows,
        'tool_rows': tool_rows,
    })
    return int(res[0]), int(res[1])
