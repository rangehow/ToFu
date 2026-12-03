"""Pure helpers for compact, UI-safe persistence projections (Rust-backed)."""

from __future__ import annotations

import os

from lib.conversation_sync.settled_rows import (
    SettledDict, SettledList, memo_get, memo_put,
    run_memo_get, run_memo_put, settle, settle_unless_same,
)
from lib.server_boot._tail_bridge import call as _tail_call
from lib.tools.result_envelope import tool_result_observation

_USAGE_TRANSIENT_KEYS = ('_wire_fp', '_wire_static', '_wire_routing')
_API_ROUND_FIELDS = ('apiRounds', '_continueApiRounds')
_SANITIZED_API_ROUND_KEY = ('persist-sanitized-api-round',)
_SANITIZED_RUN_KEY = ('persist-sanitized-api-round-run',)
_TRIMMED_TOOL_ROUND_KEY = ('persist-trimmed-tool-round',)
_PAYLOAD_CHARS_KEY = ('persist-payload-chars',)
_FRAME_ELISION_KEY = ('persist-frame-elision',)

TOOL_ROUNDS_FRAME_BUDGET_BYTES = int(os.environ.get(
    'TOFU_TOOL_ROUNDS_FRAME_BUDGET_BYTES', str(16 * 1024 * 1024)))
_TOOL_ROUNDS_KEEP_TAIL_INTACT = 24


def sanitize_usage_for_persist(usage):
    """Copy *usage* only when transient wire diagnostics must be removed."""
    if not isinstance(usage, dict):
        return usage
    drop = _tail_call(
        'task_replay.usage_transient_keys',
        {'keys': [k for k in usage if isinstance(k, str)]},
    )
    if not drop:
        return usage
    drop_set = set(drop)
    return {k: v for k, v in usage.items() if k not in drop_set}


def _sanitized_api_round(round_item):
    if isinstance(round_item, dict) and isinstance(round_item.get('usage'), dict):
        clean_usage = sanitize_usage_for_persist(round_item['usage'])
        if clean_usage is not round_item['usage']:
            return {**round_item, 'usage': clean_usage}
    return round_item


def _sanitized_settled_round(round_item):
    clean = memo_get(round_item, _SANITIZED_API_ROUND_KEY)
    if clean is None:
        clean = memo_put(round_item, _SANITIZED_API_ROUND_KEY, settle_unless_same(
            round_item, _sanitized_api_round(round_item)))
    return clean


def sanitize_api_rounds_for_persist(api_rounds):
    """Remove wire diagnostics while retaining public round/cost/token data."""
    if not isinstance(api_rounds, list):
        return api_rounds
    rows = tuple(api_rounds)
    start, run_outputs = run_memo_get(rows, _SANITIZED_RUN_KEY)
    out = None if run_outputs is None else [_sanitized_settled_round(rows[0]), *run_outputs]
    run_end = None
    for position in range(start, len(rows)):
        round_item = rows[position]
        if type(round_item) is SettledDict:
            clean = _sanitized_settled_round(round_item)
        else:
            if run_end is None:
                run_end, run_outputs = position, (None if out is None else tuple(out[1:position]))
            clean = _sanitized_api_round(round_item)
        if out is not None:
            out.append(clean)
        elif clean is not round_item:
            out = list(rows[:position])
            out.append(clean)
    if run_end is None:
        run_end, run_outputs = len(rows), None if out is None else tuple(out[1:])
    if run_end > start:
        run_memo_put(rows, run_end, _SANITIZED_RUN_KEY, run_outputs)
    return api_rounds if out is None else out


def project_usage_container_for_storage(container):
    """Project every persisted usage-bearing field on one mapping."""
    if not isinstance(container, dict):
        return container
    projected = container
    usage = container.get('usage')
    clean_usage = sanitize_usage_for_persist(usage)
    if clean_usage is not usage:
        projected = dict(container)
        projected['usage'] = clean_usage
    for field in _API_ROUND_FIELDS:
        rounds = container.get(field)
        clean_rounds = sanitize_api_rounds_for_persist(rounds)
        if clean_rounds is rounds:
            continue
        if projected is container:
            projected = dict(container)
        projected[field] = clean_rounds
    return projected


def project_event_usage_for_storage(event):
    return project_usage_container_for_storage(event) if isinstance(event, dict) else event


def project_task_result_metadata_for_storage(metadata):
    return project_usage_container_for_storage(metadata)


def trim_tool_round_for_persist(round_item):
    """Drop process-local publication state and redundant completed output."""
    if not isinstance(round_item, dict):
        return round_item
    drop = _tail_call(
        'task_replay.trim_tool_round_drop_keys',
        {
            'status': round_item.get('status') if isinstance(round_item.get('status'), str) else None,
            'keys': [k for k in round_item if isinstance(k, str)],
        },
    )
    if not drop:
        return round_item
    drop_set = set(drop)
    return {k: v for k, v in round_item.items() if k not in drop_set}


def trim_tool_round_copy(round_item):
    """``trim_tool_round_for_persist(dict(row))``, once per settled row."""
    if type(round_item) is SettledDict:
        trimmed = memo_get(round_item, _TRIMMED_TOOL_ROUND_KEY)
        if trimmed is None:
            candidate = dict(round_item)
            result = trim_tool_round_for_persist(candidate)
            trimmed = memo_put(round_item, _TRIMMED_TOOL_ROUND_KEY, (
                round_item if result is candidate else settle(result)))
        return trimmed
    return trim_tool_round_for_persist(dict(round_item)) if isinstance(round_item, dict) else round_item


def _string_payload_chars(value):
    if isinstance(value, str):
        return len(value)
    kind = type(value)
    if kind is SettledDict or kind is SettledList:
        chars = memo_get(value, _PAYLOAD_CHARS_KEY)
        if chars is None:
            chars = memo_put(value, _PAYLOAD_CHARS_KEY, _tail_call(
                'task_replay.string_payload_chars', {'value': value}, sanitize=True, strict=False))
        return chars
    return _tail_call('task_replay.string_payload_chars', {'value': value}, sanitize=True, strict=False)


def tool_round_payload_chars(round_item):
    return _string_payload_chars(round_item)


def _swarm_stub_snapshot_from_handle(round_item):
    if not isinstance(round_item, dict):
        return None
    existing = round_item.get('_swarmSnapshot')
    raw = round_item.get('toolContent')
    req = {
        'tool_name': round_item.get('toolName'),
        'has_existing_agents': bool(isinstance(existing, dict) and existing.get('agents')),
        'raw_content': raw if isinstance(raw, str) else None,
    }
    res = _tail_call('task_replay.swarm_stub_snapshot', req, sanitize=True, strict=False)
    if res.get('needs_observation'):
        obs = tool_result_observation(raw, round_item.get('toolResultEvidence'))
        if obs is None:
            return None
        res = _tail_call('task_replay.swarm_stub_snapshot', {**req, 'parsed_handle': obs}, sanitize=True, strict=False)
    return res.get('snapshot')


def _elide_string_field(container, field):
    res = _tail_call('task_replay.elide_string_field', {'value': container.get(field)}, sanitize=True, strict=False)
    if res['changed']:
        container[field] = res['value']
    return int(res['reclaimed'])


def _elide_results_payloads(round_item):
    results = round_item.get('results')
    if not isinstance(results, list):
        return 0
    res = _tail_call('task_replay.elide_results_payloads', {'results': results}, sanitize=True, strict=False)
    if res['changed']:
        for dst, src in zip(results, res['results']):
            if isinstance(dst, dict) and isinstance(src, dict):
                dst.update(src)
    return int(res['reclaimed'])


def _frame_elision(item):
    res = _tail_call(
        'task_replay.elide_tool_round',
        {'item': item, 'stub_snapshot': _swarm_stub_snapshot_from_handle(item)},
        sanitize=True,
        strict=False,
    )
    return res['clone'], res['reclaimed'], res['stub_chars']


def compact_tool_rounds_for_frame_budget(
    rounds, *, budget_bytes=None, keep_tail=_TOOL_ROUNDS_KEEP_TAIL_INTACT, payload_chars=None,
):
    """Elide oldest settled rounds' heavy payloads when toolRounds crosses frame budget."""
    if not isinstance(rounds, list) or not rounds:
        return rounds
    budget = TOOL_ROUNDS_FRAME_BUDGET_BYTES if budget_bytes is None else budget_bytes
    total = sum(_string_payload_chars(item) for item in rounds) if payload_chars is None else payload_chars
    if total <= budget:
        return rounds
    compacted = list(rounds)
    for position in range(max(0, len(compacted) - keep_tail)):
        if total <= budget:
            break
        item = compacted[position]
        if not isinstance(item, dict) or item.get('status') in ('running', 'pending'):
            continue
        if type(item) is SettledDict:
            elision = memo_get(item, _FRAME_ELISION_KEY)
            if elision is None:
                clone, reclaimed, stub_chars = _frame_elision(item)
                elision = memo_put(item, _FRAME_ELISION_KEY, (
                    None if clone is None else settle(clone), reclaimed, stub_chars))
            clone, reclaimed, stub_chars = elision
        else:
            clone, reclaimed, stub_chars = _frame_elision(item)
        if reclaimed <= 0:
            continue
        total += stub_chars - reclaimed
        compacted[position] = clone
    return compacted


def project_message_for_window(message):
    """Return the compact, UI-complete first-paint projection of a message."""
    if not isinstance(message, dict):
        return message
    res = _tail_call('task_replay.project_message_for_window', {'message': message}, sanitize=True, strict=False)
    return res['message'] if res['changed'] else message


__all__ = [
    '_USAGE_TRANSIENT_KEYS', 'sanitize_usage_for_persist', 'sanitize_api_rounds_for_persist',
    'project_usage_container_for_storage', 'project_event_usage_for_storage',
    'project_task_result_metadata_for_storage', 'tool_round_payload_chars',
    'trim_tool_round_for_persist', 'trim_tool_round_copy', 'project_message_for_window',
]
