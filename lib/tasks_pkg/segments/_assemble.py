"""lib/tasks_pkg/segments/_assemble.py — build the ordered typed-segment list (Rust-backed)."""

from __future__ import annotations

from contextlib import nullcontext
from typing import Any

from lib.conversation_sync.settled_rows import (
    SettledDict,
    UnsettleableValue,
    is_settled,
    memo_get,
    memo_put,
    settle,
)
from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.segments._types import (
    CONTINUATION_PROSE_FIELD,
    INJECTED_NOTES_FIELD,
    LIVE_ROUND_STATUSES,
    NOTE_ACTIONS,
    NOTE_KINDS,
    NOTE_REASON_LIMIT,
    NOTE_TEXT_LIMIT,
    SEG_TOOL_USE,
    is_synthetic_inbox_round,
)

logger = get_logger(__name__)

_LIVE_TEXT_HOLD = 'liveTextHold'
_LIVE_TEXT_CHANNELS = ('content', 'thinking')
_ROUND_SEGMENTS_MEMO = ('assemble-segments', 'round')


def _round_block_suffix(round_dict: dict[str, Any], position: int) -> str:
    return str(
        _rust_bridge.call(
            'segments.round_block_suffix',
            {'round_dict': round_dict, 'position': position},
            sanitize=True,
        )
    )


def _tool_block_id(round_dict: dict[str, Any], position: int) -> str:
    return str(
        _rust_bridge.call(
            'segments.tool_block_id',
            {'round_dict': round_dict, 'position': position},
            sanitize=True,
        )
    )


def tool_use_segment_from_round(
    round_dict: dict[str, Any],
    position: int,
) -> dict[str, Any]:
    """Build one tool block without applying finished-turn ordering."""
    seg = _rust_bridge.call(
        'segments.tool_use_segment_from_round',
        {'round_dict': round_dict, 'position': position, 'include_round': False},
        sanitize=True,
    )
    seg['_round'] = round_dict
    return seg


def record_continuation_prose(
    task: dict[str, Any],
    *,
    llm_round: Any,
    content: Any,
    thinking: Any = '',
) -> dict[str, Any] | None:
    """Snapshot a prose-only round whose stop a continuation enforcer vetoed."""
    if not isinstance(task, dict):
        return None
    with task.get('content_lock') or nullcontext():
        entry = _rust_bridge.call(
            'segments.build_continuation_prose_entry',
            {
                'llm_round': llm_round,
                'content': content if isinstance(content, str) else '',
                'thinking': thinking if isinstance(thinking, str) else '',
                'attempt_id': str(task.get('_attemptId') or task.get('attemptId') or ''),
                'task_id': str(task.get('id') or task.get('taskId') or ''),
                'live_content': task.get('content') if isinstance(task.get('content'), str) else None,
                'live_thinking': (
                    task.get('thinking') if isinstance(task.get('thinking'), str) else None
                ),
            },
            sanitize=True,
        )
        if not isinstance(entry, dict):
            return None
        task.setdefault(CONTINUATION_PROSE_FIELD, []).append(entry)
    return entry


def release_continuation_prose(
    task: dict[str, Any],
    *,
    content: Any,
    thinking: Any,
) -> bool:
    """Hand vetoed prose that a live-text replacement drops to its record."""
    entries = task.get(CONTINUATION_PROSE_FIELD)
    if not isinstance(entries, list):
        return False
    released = False
    replacement = {
        'content': content if isinstance(content, str) else '',
        'thinking': thinking if isinstance(thinking, str) else '',
    }
    for entry in entries:
        hold = entry.get(_LIVE_TEXT_HOLD) if isinstance(entry, dict) else None
        if not isinstance(hold, dict):
            continue
        for channel, end in list(hold.items()):
            live = task.get(channel)
            live = live if isinstance(live, str) else ''
            if replacement.get(channel, '')[:end] != live[:end]:
                del hold[channel]
                released = True
        if not hold:
            del entry[_LIVE_TEXT_HOLD]
    return released


def _live_text_snapshot(
    task: dict[str, Any],
) -> tuple[Any, Any, list[tuple[int, dict[str, Any], frozenset[str]]]]:
    with task.get('content_lock') or nullcontext():
        entries = task.get(CONTINUATION_PROSE_FIELD)
        records = [
            (position, entry, frozenset(entry.get(_LIVE_TEXT_HOLD) or ()))
            for position, entry in enumerate(entries)
            if isinstance(entry, dict)
        ] if isinstance(entries, list) else []
        return task.get('content'), task.get('thinking'), records


def record_injected_note(
    task: dict[str, Any],
    *,
    llm_round: Any,
    kind: Any,
    text: Any,
    action: str = 'prompt',
    reason: str | None = None,
) -> dict[str, Any] | None:
    """Record a display-only intervention without mutating provider messages."""
    if not isinstance(task, dict):
        return None
    existing = task.get(INJECTED_NOTES_FIELD)
    if existing is not None and not isinstance(existing, list):
        return None
    plan = _rust_bridge.call(
        'segments.prepare_injected_note_entry',
        {
            'llm_round': llm_round,
            'kind': kind if isinstance(kind, str) else '',
            'text': text if isinstance(text, str) else None,
            'action': action if isinstance(action, str) else '',
            'reason': reason if isinstance(reason, str) else None,
            'attempt_id': str(task.get('_attemptId') or task.get('attemptId') or ''),
            'task_id': str(task.get('id') or task.get('taskId') or ''),
            'note_kinds': sorted(NOTE_KINDS),
            'note_actions': sorted(NOTE_ACTIONS),
            'text_limit': NOTE_TEXT_LIMIT,
            'reason_limit': NOTE_REASON_LIMIT,
            'existing': existing or [],
        },
        sanitize=True,
    )
    outcome = plan.get('kind')
    if outcome == 'invalid':
        return None
    if outcome == 'duplicate' and isinstance(existing, list):
        return existing[int(plan['index'])]
    entries = task.setdefault(INJECTED_NOTES_FIELD, [])
    entry = settle(plan['entry'])
    entries.append(entry)
    return entry


def _rebind_settled_and_rounds(
    source_segments: list[dict[str, Any]],
    rust_segments: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    """Preserve original block objects, `SettledDict` instances, and `_round` identities."""
    block_pool: dict[tuple[Any, Any], list[dict[str, Any]]] = {}
    settled_note_pool: dict[tuple[Any, Any], list[dict[str, Any]]] = {}
    round_pool: dict[tuple[Any, Any], list[Any]] = {}
    for seg in source_segments:
        if not isinstance(seg, dict):
            continue
        seg_type = dict.get(seg, 'type')
        seg_bid = dict.get(seg, 'blockId')
        key = (seg_type, seg_bid)
        if seg_type == 'system_note':
            if type(seg) is SettledDict:
                settled_note_pool.setdefault(key, []).append(seg)
        else:
            block_pool.setdefault(key, []).append(seg)
        if seg_type == SEG_TOOL_USE and '_round' in seg:
            rkey = (seg_bid, dict.get(seg, 'id'))
            round_pool.setdefault(rkey, []).append(dict.__getitem__(seg, '_round'))
    if not block_pool and not settled_note_pool and not round_pool:
        return rust_segments
    out: list[dict[str, Any]] = []
    for seg in rust_segments:
        if isinstance(seg, dict):
            seg_type = seg.get('type')
            skey = (seg_type, seg.get('blockId'))
            pool = settled_note_pool if seg_type == 'system_note' else block_pool
            bucket = pool.get(skey)
            matched = None
            if bucket:
                if seg_type == 'system_note':
                    for i, orig in enumerate(bucket):
                        if orig == seg:
                            matched = bucket.pop(i)
                            break
                else:
                    matched = bucket.pop(0)
            if matched is not None:
                out.append(matched)
                continue
            if seg_type == SEG_TOOL_USE and round_pool:
                rkey = (seg.get('blockId'), seg.get('id'))
                rbucket = round_pool.get(rkey)
                if rbucket:
                    seg['_round'] = rbucket.pop(0)
        out.append(seg)
    return out


def _serialize_continuation_records(
    records: list[tuple[int, dict[str, Any], frozenset[str]]],
) -> list[dict[str, Any]]:
    return [
        {'position': position, 'entry': entry, 'held': sorted(held)}
        for position, entry, held in records
    ]


def _insert_continuation_prose_segments(
    segments: list[dict[str, Any]],
    records: list[tuple[int, dict[str, Any], frozenset[str]]],
) -> None:
    if not records:
        return
    updated = _rust_bridge.call(
        'segments.insert_continuation_prose',
        {'segments': segments, 'records': _serialize_continuation_records(records)},
        sanitize=True,
    )
    segments[:] = _rebind_settled_and_rounds(segments, updated)


def merge_injected_note_segments(
    segments: list[dict[str, Any]],
    notes: Any,
) -> list[dict[str, Any]]:
    """Project pending notes through the same owner as checkpoint assembly."""
    if not isinstance(notes, list) or not notes:
        return segments
    updated = _rust_bridge.call(
        'segments.merge_injected_notes',
        {
            'segments': list(segments),
            'notes': notes,
            'note_kinds': sorted(NOTE_KINDS),
            'note_actions': sorted(NOTE_ACTIONS),
            'reason_limit': NOTE_REASON_LIMIT,
        },
        sanitize=True,
    )
    return _rebind_settled_and_rounds(list(segments), updated)


def _insert_injected_note_segments(
    segments: list[dict[str, Any]],
    task: dict[str, Any],
) -> None:
    entries = task.get(INJECTED_NOTES_FIELD)
    if not isinstance(entries, list) or not entries:
        return
    segments[:] = merge_injected_note_segments(segments, entries)


def _merged_rounds(task: dict[str, Any], merged: list | None) -> list:
    if merged is not None:
        return merged
    from lib.tasks_pkg.manager._persist import _merge_tool_rounds
    return _merge_tool_rounds(task)


def assemble_segments(
    task: dict[str, Any],
    merged: list | None = None,
) -> list[dict[str, Any]]:
    """Build the ordered typed-segment list for a finished assistant turn."""
    rounds = _merged_rounds(task, merged)
    raw_term_content, raw_term_think, continuation_records = _live_text_snapshot(task)
    segments: list[dict[str, Any]] = []
    previous_batch_key: Any = None
    ordered_batch_keys = (
        _rust_bridge.call('segments.execution_batch_keys', {'values': rounds}, sanitize=True)
        if rounds
        else []
    )
    trailing_first_tool_index: int | None = None
    trailing_batch_live = False
    trailing_batch_prose = False

    for idx, r in enumerate(rounds):
        if not isinstance(r, dict):
            continue
        if is_synthetic_inbox_round(r):
            continue
        batch_key = tuple(ordered_batch_keys[idx])
        new_batch = batch_key != previous_batch_key
        if new_batch:
            previous_batch_key = batch_key
        round_segments, batch_emitted_prose = _round_segments(r, idx, batch_key, new_batch)
        segments.extend(round_segments)
        if new_batch:
            trailing_first_tool_index = len(segments) - 1
            trailing_batch_live = False
            trailing_batch_prose = batch_emitted_prose
        if r.get('status') in LIVE_ROUND_STATUSES:
            trailing_batch_live = True

    _place_turn_tail(
        task,
        segments,
        continuation_records,
        raw_term_content,
        raw_term_think,
        trailing_first_tool_index,
        trailing_batch_live,
        trailing_batch_prose,
    )
    return segments


def _round_segments(
    r: dict[str, Any],
    idx: int,
    batch_key: Any,
    new_batch: bool,
) -> tuple[Any, bool]:
    settled = is_settled(r)
    if settled:
        held = memo_get(r, _ROUND_SEGMENTS_MEMO)
        if held is not None and held[0] == idx and held[1] == batch_key and held[2] == new_batch:
            return held[3], held[4]
    produced, emitted = _build_round_segments(r, idx, batch_key, new_batch)
    if settled:
        try:
            produced = tuple(settle(segment) for segment in produced)
        except UnsettleableValue:
            return produced, emitted
        memo_put(r, _ROUND_SEGMENTS_MEMO, (idx, batch_key, new_batch, produced, emitted))
    return produced, emitted


def _build_round_segments(
    r: dict[str, Any],
    idx: int,
    batch_key: Any,
    new_batch: bool,
) -> tuple[list[dict[str, Any]], bool]:
    occurrence = int(batch_key[-1]) if isinstance(batch_key, (tuple, list)) and len(batch_key) >= 4 else 0
    res = _rust_bridge.call(
        'segments.build_round_segments',
        {
            'round_dict': r,
            'idx': idx,
            'occurrence': occurrence,
            'new_batch': new_batch,
            'include_round': False,
        },
        sanitize=True,
    )
    segs = list(res.get('segments') or [])
    if segs and segs[-1].get('type') == SEG_TOOL_USE:
        segs[-1]['_round'] = r
    return segs, bool(res.get('has_prose'))


def _place_turn_tail(
    task: dict[str, Any],
    segments: list[dict[str, Any]],
    continuation_records: list[tuple[int, dict[str, Any], frozenset[str]]],
    raw_term_content: Any,
    raw_term_think: Any,
    trailing_first_tool_index: int | None,
    trailing_batch_live: bool,
    trailing_batch_prose: bool,
) -> None:
    term_content = raw_term_content if isinstance(raw_term_content, str) else ''
    term_think = raw_term_think if isinstance(raw_term_think, str) else ''
    injected_notes = task.get(INJECTED_NOTES_FIELD)
    notes_list = injected_notes if isinstance(injected_notes, list) else []
    if not (continuation_records or notes_list or term_content or term_think):
        return
    updated = _rust_bridge.call(
        'segments.place_turn_tail',
        {
            'segments': segments,
            'continuation_records': _serialize_continuation_records(continuation_records),
            'injected_notes': notes_list,
            'term_content': term_content,
            'term_think': term_think,
            'finish_reason': str(task.get('finishReason') or ''),
            'trailing_first_tool_index': trailing_first_tool_index,
            'trailing_batch_live': trailing_batch_live,
            'trailing_batch_prose': trailing_batch_prose,
            'note_kinds': sorted(NOTE_KINDS),
            'note_actions': sorted(NOTE_ACTIONS),
            'reason_limit': NOTE_REASON_LIMIT,
        },
        sanitize=True,
    )
    segments[:] = _rebind_settled_and_rounds(segments, updated)
