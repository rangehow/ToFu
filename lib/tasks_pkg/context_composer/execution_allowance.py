"""Bounded chronological observations of the existing execution allowance (Rust-backed)."""
from __future__ import annotations

import hashlib
import uuid
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ._models import ComposeRequest

from lib.agent_core.execution_budget import ModelBudgetExceeded, execution_allowance_snapshot
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call


_MAX_JSON_INT = 10**18


def _clamp_int(value):
    if type(value) is int:
        if value > _MAX_JSON_INT:
            return _MAX_JSON_INT
        if value < -_MAX_JSON_INT:
            return -_MAX_JSON_INT
    return value


def _clamp_snapshot(snapshot: dict) -> dict:
    return {k: _clamp_int(v) for k, v in snapshot.items()}


def render_allowance(snapshot: dict, round_num: int, *, prompt_input_tokens=None) -> str:
    """Pure, bounded rendering; no identities, paths, credentials or transcripts."""
    pit = _clamp_int(prompt_input_tokens) if type(prompt_input_tokens) is int else None
    return str(_rust_call('context.render_allowance', {
        'snapshot': _clamp_snapshot(snapshot),
        'round_num': _clamp_int(int(round_num)),
        'prompt_input_tokens': pit,
    }))


def _compact_allowance(snapshot: dict, round_num: int, *, prompt_input_tokens=None) -> str:
    pit = _clamp_int(prompt_input_tokens) if type(prompt_input_tokens) is int else None
    return str(_rust_call('context.compact_allowance', {
        'snapshot': _clamp_snapshot(snapshot),
        'round_num': _clamp_int(int(round_num)),
        'prompt_input_tokens': pit,
    }))


def notice_decision(task: dict, messages: list[dict], round_num: int, *,
                    prompt_input_tokens=None) -> dict | None:
    """Compute the pending allowance notice WITHOUT appending it."""
    from . import can_append_injection
    if (task.get('aborted')
            or (task.get('abort_event') and task['abort_event'].is_set())
            or not can_append_injection(messages)):
        return None
    try:
        snapshot = execution_allowance_snapshot(task)
    except ModelBudgetExceeded:
        return None
    if snapshot is None:
        return None
    pit = _clamp_int(prompt_input_tokens) if type(prompt_input_tokens) is int else None
    decision = _rust_call('context.allowance_notice_decision', {
        'snapshot': _clamp_snapshot(snapshot),
        'round_num': _clamp_int(int(round_num)),
        'prompt_input_tokens': pit,
        'prior': task.get('_executionAllowanceNotice') or {},
    })
    if decision is None:
        return None
    # Keep module-level render_allowance hookable for tests that monkeypatch it.
    decision['text'] = render_allowance(
        snapshot, round_num, prompt_input_tokens=prompt_input_tokens)
    return decision


def inject_execution_allowance(task: dict, messages: list[dict], round_num: int, *,
                               prompt_input_tokens=None, decision: dict | None = None) -> None:
    if decision is None:
        decision = notice_decision(task, messages, round_num,
                                   prompt_input_tokens=prompt_input_tokens)
        if decision is None:
            return
    elif not isinstance(decision, dict):
        raise TypeError('decision must come from notice_decision')
    snapshot = decision['snapshot']
    level = decision['level']
    initial_seconds = decision['initial_seconds']
    from ._render import _count_tokens
    from .registry import injection_spec
    spec = injection_spec('execution_allowance')
    ceiling = spec.max_tokens
    model = str(task.get('model') or (task.get('config') or {}).get('model') or '')
    text = decision['text']
    if _count_tokens(text, model) > ceiling:
        text = _compact_allowance(snapshot, round_num, prompt_input_tokens=prompt_input_tokens)
    cost = _count_tokens(text, model)
    if cost > ceiling:
        from . import record_manifest_rows
        record_manifest_rows(task, [{'id': spec.id, 'source': spec.source,
            'authority': spec.authority, 'placement': 'tail',
            'stability': spec.stability, 'lifecycle': spec.lifecycle, 'appended': False,
            'injected': False, 'reason': 'notice_token_ceiling', 'tokens': cost,
            'chars': len(text), 'appendedTokens': 0, 'round': round_num}])
        return
    commit_allowance_notice(task, messages, text, level=level,
        initial_seconds=initial_seconds, round_num=round_num)


def _allowance_compose_request(task: dict) -> 'ComposeRequest':
    from ._models import ComposeRequest
    model = str(task.get('model') or (task.get('config') or {}).get('model') or '')
    return ComposeRequest(task=task, model=model)


def commit_allowance_notice(task: dict, messages: list[dict], text: str, *,
                            level: int, initial_seconds,
                            round_num: int) -> dict | None:
    from . import append_context_blocks
    from .registry import context_block, injection_spec
    from ._render import _count_tokens
    spec = injection_spec('execution_allowance')
    model = str(task.get('model') or (task.get('config') or {}).get('model') or '')
    result = append_context_blocks(
        messages, [context_block('execution_allowance', text)],
        _allowance_compose_request(task))
    row = next((r for r in result.manifest
                if r.get('id') == 'execution_allowance'), None)
    carrier = None
    if row is not None and row.get('appended'):
        for message in reversed(messages):
            blocks = message.get('_contextBlocks') if isinstance(message, dict) else None
            if blocks and any(b.get('id') == 'execution_allowance' for b in blocks):
                carrier = message
                break
        if carrier is not None:
            tokens = _count_tokens(text, model)
            receipt = {
                'id': spec.id, 'source': spec.source, 'authority': spec.authority,
                'placement': 'tail', 'stability': spec.stability,
                'lifecycle': spec.lifecycle, 'injected': True, 'appended': True,
                'delivery': 'appended_not_acknowledged', 'chars': len(text),
                'tokens': tokens,
                'hash': hashlib.sha256(text.encode('utf-8')).hexdigest()[:16],
                'reason': spec.trigger, 'round': round_num,
                'eventId': uuid.uuid4().hex, 'appendedTokens': tokens,
            }
            carrier['_contextInjectionId'] = 'execution_allowance'
            carrier['_contextInjection'] = receipt
    if carrier is not None:
        task['_executionAllowanceNotice'] = {'level': level,
                                             'initial_seconds': initial_seconds}
    return carrier


def _rerender_allowance_block(messages: list[dict], text: str, *,
                              model: str) -> dict | None:
    from ._render import _count_tokens, _envelope
    from ._models import ContextBlock
    from .registry import injection_spec
    spec = injection_spec('execution_allowance')
    for message in reversed(messages):
        blocks = message.get('_contextBlocks') if isinstance(message, dict) else None
        if not (blocks and any(b.get('id') == 'execution_allowance' for b in blocks)):
            continue
        envelope_block = ContextBlock(
            id='execution_allowance', source=spec.source, content=text,
            authority=spec.authority, placement=spec.placement,
            stability=spec.stability, lifecycle=spec.lifecycle,
            priority=spec.priority, max_tokens=spec.max_tokens,
            layer=spec.layer, required=spec.required)
        message['content'] = _envelope(envelope_block, text)
        tokens = _count_tokens(text, model)
        message['_contextInjection'] = {
            **(message.get('_contextInjection') or {}),
            'chars': len(text), 'tokens': tokens, 'appendedTokens': tokens,
            'hash': hashlib.sha256(text.encode('utf-8')).hexdigest()[:16],
        }
        return message
    return None


def _rollback_allowance_notice(task: dict, messages: list[dict], *,
                               notice_len_before: int,
                               watermark_before,
                               budget_before,
                               lock_before,
                               manifest_before,
                               notes_before) -> None:
    del messages[notice_len_before:]
    task.pop('_executionAllowanceNotice', None)
    if watermark_before is not None:
        task['_executionAllowanceNotice'] = watermark_before
    task.pop('_executionBudget', None)
    if budget_before is not None:
        task['_executionBudget'] = budget_before
    task.pop('_executionBudgetLock', None)
    if lock_before is not None:
        task['_executionBudgetLock'] = lock_before
    task['_contextManifest'] = manifest_before
    task['_injectedNotes'] = notes_before
