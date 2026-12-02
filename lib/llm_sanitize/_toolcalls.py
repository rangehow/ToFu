"""Tool-call wire-shape healing and orphan/adjacency repair via `tofu-core-utils`."""

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)
_UNNAMED_TOOL_NAME = 'unnamed_tool_call'


def _mint_tool_call_id(msg_idx: int, call_idx: int, tc: dict) -> str:
    """Deterministic id ``call_<sha1[:12]>`` for an id-less tool_call."""
    return _rust_call('ls_mint_tool_call_id', {
        'msg_idx': msg_idx, 'call_idx': call_idx, 'tc': tc,
    })


def _mint_unique_tool_call_id(
    msg_idx: int, call_idx: int, tc: dict, claimed_ids: set[str],
) -> str:
    """Mint one deterministic call id that cannot collide on this wire."""
    return _rust_call('ls_mint_tool_call_id', {
        'msg_idx': msg_idx, 'call_idx': call_idx, 'tc': tc,
        'claimed_ids': sorted(claimed_ids),
    })


def _fix_tool_call_wire_shape(messages: list) -> list:
    """Heal OpenAI-style tool_call protocol violations on the wire."""
    if not messages:
        return messages
    res = _rust_call('ls_fix_tool_call_wire_shape', {'messages': messages})
    st = res['stats']
    total = (st['fixed_name'] + st['fixed_type'] + st['fixed_args']
             + st['fixed_id'] + st['paired_tid'] + st['dropped_entry']
             + st['dropped_message'] + st['dropped_tool'])
    if total:
        locs = st['name_locations']
        name_suffix = (
            ' (name fixes at msg ' + ', '.join(locs) + ')' if locs else ''
        )
        logger.warning(
            '[build_body] Healed tool_call wire shape: name=%d type=%d '
            'args=%d id=%d paired_tool_id=%d dropped_entries=%d '
            'dropped_messages=%d dropped_tool_msgs=%d%s — strict vendors '
            'hard-400 the whole '
            'request on these (Kimi "tokenization failed", 2026-08-07)',
            st['fixed_name'], st['fixed_type'], st['fixed_args'],
            st['fixed_id'], st['paired_tid'], st['dropped_entry'],
            st['dropped_message'], st['dropped_tool'], name_suffix)
    return res['messages']


def _repair_adjacent_tool_runs(messages: list) -> list:
    """Occurrence-pair assistant calls with their adjacent result run."""
    if not messages:
        return messages
    res = _rust_call('ls_repair_adjacent_tool_runs', {'messages': messages})
    if res['stripped_calls']:
        logger.warning(
            '[build_body] Stripped %d orphaned/non-adjacent tool_call(s); '
            'correlation is occurrence-local', res['stripped_calls'])
    if res['dropped_results']:
        logger.warning(
            '[build_body] Removed %d orphaned/duplicate tool_result(s); '
            'no cross-round ID borrowing', res['dropped_results'])
    if res['dropped_messages']:
        logger.warning(
            '[build_body] Removed %d malformed non-object message carrier(s)',
            res['dropped_messages'])
    return res['messages']


def _fix_orphaned_tool_calls(messages: list) -> list:
    """Remove orphaned calls/results without guessing across message runs."""
    return _repair_adjacent_tool_runs(messages)


def _fix_tool_call_adjacency(messages: list) -> list:
    """Compatibility entry point for occurrence-local adjacency repair."""
    return _repair_adjacent_tool_runs(messages)
