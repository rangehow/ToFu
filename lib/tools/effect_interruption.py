"""Close lost-worker file calls with an interruption observation, never success.

Entry: record_interrupted_file_effects, called inside the existing Turn retirement
transaction before settlement. The stored occurrence remains the only evidence
owner. Pure-Rust `tofu_tools::effect_interruption` owns the observation rule;
native storage implements the same contract in turn_effect_interruption.rs.
"""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge


def record_interrupted_file_effects(projection, *, conversation_id, turn_id, attempt_id, task_id):
    """Mutate only exact current-attempt occurrences with no captured tool result.

    This observation closes the model protocol pair, not the invocation or file
    operation. No filesystem query, retry, approval, worker or new journal runs.
    """
    if not isinstance(projection, dict):
        return 0
    rounds = projection.get('toolRounds')
    if not isinstance(rounds, list):
        return 0
    changes = _bridge.call(
        'interrupted_file_effect_changes',
        {
            'projection': projection,
            'conversation_id': str(conversation_id or ''),
            'turn_id': str(turn_id or ''),
            'attempt_id': str(attempt_id or ''),
            'task_id': str(task_id or ''),
        },
        sanitize=True,
    )
    changed = 0
    for change in changes or ():
        index = change.get('index')
        if type(index) is not int or not 0 <= index < len(rounds):
            continue
        row = rounds[index]
        effect = row.get('executionEffect') if isinstance(row, dict) else None
        if not isinstance(effect, dict):
            continue
        row['toolContent'] = change['toolContent']
        row['status'] = change['status']
        effect['state'] = change['state']
        changed += 1
    return changed


__all__ = ['record_interrupted_file_effects']
