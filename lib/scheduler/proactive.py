"""lib/scheduler/proactive.py — Thin delegate to pure-Rust `tofu-scheduler-cli` proactive engine."""

from __future__ import annotations

import time
from datetime import datetime, timezone
from typing import Any

from lib.log import audit_log, get_logger, log_context, task_log_tag
from lib.scheduler._shared import (
    ReconcileOutcome,
    build_poll_system_prompt,
    evaluate_predicate,
    fallback_streak_threshold,
    predicate_audit_fields,
    promotion_streak_threshold,
)

from ._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_POLL_SYSTEM_PROMPT = build_poll_system_prompt(
    'act', tools_available=False,
    extra_rules=(
        "\n- act=true means conditions appear met (or it's time for a scheduled action); act=false means wait for the next poll"
        "\n- If unsure but conditions seem close, prefer act=true (better to check than miss)"
        "\n- This is poll-only — you cannot use tools here"))


def _scheduler_client(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def gather_system_status(task: dict[str, Any]) -> str:
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    running = [
        {'task_id': t['id'][:12], 'conv_id': t.get('convId', '?')[:12], 'status': t['status'],
         'elapsed': round(time.time() - t.get('created_at', time.time()))}
        for t in chat_task_runtime.snapshot_owned(user_id=int(task['user_id']))
        if t.get('status') == 'running'
    ]
    target_conv_id, target_conv, conv_error = str(task.get('target_conv_id') or ''), None, False
    if target_conv_id:
        try:
            from lib.conversations.repository import get_conversation
            row = get_conversation(target_conv_id, user_id=int(task['user_id']), message_window=2)
            if row is not None:
                target_conv = {
                    'title': row['title'] or '', 'msg_count': row['msg_count'] or 0,
                    'messages': [
                        {'role': m.get('role', '?'),
                         'content': m.get('content') if isinstance(m.get('content'), str) else (None if m.get('content') is None else '[multimodal]')}
                        for m in row.messages[-2:]
                    ],
                }
        except Exception as e:
            logger.debug('[Proactive] Failed to gather conv status: %s', e)
            conv_error = True
    return str(_rust_call('proactive.build_status_report', {
        'task': {k: task.get(k) for k in ('name', 'poll_count', 'last_poll_at', 'last_poll_decision', 'execution_count', 'max_executions')},
        'running': running, 'target_conv_id': target_conv_id, 'target_conv': target_conv,
        'conv_error': conv_error, 'now_display': datetime.now().strftime('%Y-%m-%d %H:%M:%S'),
    }))


def poll_decision(task: dict[str, Any], *, status_snapshot: str | None = None) -> tuple[bool, str, int]:
    from lib.llm_dispatch import smart_chat
    status = gather_system_status(task) if status_snapshot is None else status_snapshot
    messages = _rust_call('proactive.build_poll_messages', {'instruction': task.get('command', ''), 'status': status})
    try:
        with log_context('proactive_poll', logger=logger):
            content, usage = smart_chat(
                messages, max_tokens=256, temperature=0, capability='cheap',
                owner_user_id=int(task['user_id']), log_prefix=f'[Proactive:{task_log_tag(task["id"])}]')
    except Exception as e:
        logger.error('[Proactive:%s] Poll LLM call failed: %s', task_log_tag(task['id']), e, exc_info=True)
        return False, f'LLM error: {e}', 0
    res = _rust_call('proactive.finalize_poll_llm_response', {
        'content': content if isinstance(content, str) else None,
        'usage': usage if isinstance(usage, dict) else {}, 'key': 'act',
    })
    if not res['ok']:
        logger.warning('[Proactive:%s] Failed to parse poll response: %s — raw: %.500s', task_log_tag(task['id']), res['error'], content)
    return bool(res['flag']), str(res['reason']), int(res['tokens_used'])


def record_poll(task_id: str, decision: str, reason: str, model: str, tokens_used: int, status_snapshot: str,
                execution_task_id: str = '', tier: str = 'llm', predicate_matched: int = -1,
                llm_agreed: int = -1, *, user_id: int) -> None:
    try:
        op, payload, cmd_id = _rust_call('proactive.poll_append_request', {
            'task_id': task_id, 'decision': decision, 'reason': reason, 'model': model,
            'tokens_used': int(tokens_used), 'status_snapshot': status_snapshot,
            'execution_task_id': execution_task_id, 'tier': tier,
            'predicate_matched': int(predicate_matched), 'llm_agreed': int(llm_agreed),
            'user_id': int(user_id), 'now_text': datetime.now().isoformat(),
        })
        _scheduler_client(write=True).command(op, payload, cmd_id)
    except Exception as e:
        logger.warning('[Proactive] Failed to record poll for task %s: %s', task_id, e, exc_info=True)


def _count_trailing_ambiguous_code_polls(task_id: str, *, user_id: int, lookback: int = 20) -> int:
    try:
        rows = _scheduler_client().query('scheduler.poll.log', {'task_id': task_id, 'user_id': int(user_id), 'limit': lookback})
    except Exception as e:
        logger.warning('[Proactive:%s] Failed to reconstruct ambiguity streak: %s', task_log_tag(task_id), e, exc_info=True)
        return 0
    return int(_rust_call('proactive.count_trailing_ambiguous', {'rows': [dict(r) for r in rows]}))


def evaluate_condition_predicate(task: dict[str, Any]):
    return evaluate_predicate(task.get('condition_command', '') or '', task.get('condition_regex', '') or '', log_id=task['id'])


def predicate_status(result) -> str:
    return str(_rust_call('proactive.predicate_status', {
        'matched': result.matched, 'exit_code': int(result.exit_code),
        'error_note': result.error_note or '', 'output': result.output or '',
    }))


def apply_reconcile_poll(task: dict[str, Any], predicate_result, llm_ready, llm_available: bool):
    task_id, kind, user_id = task['id'], task.get('condition_kind', 'llm'), int(task['user_id'])
    poll_rows: list[dict] = []
    if kind == 'code':
        try:
            poll_rows = [dict(r) for r in _scheduler_client().query('scheduler.poll.log', {'task_id': task_id, 'user_id': user_id, 'limit': 20})]
        except Exception as e:
            logger.warning('[Proactive:%s] Failed to reconstruct ambiguity streak: %s', task_log_tag(task_id), e, exc_info=True)
    now = datetime.now().isoformat()
    pred_payload = None if predicate_result is None else {
        'matched': None if predicate_result.matched is None else bool(predicate_result.matched),
        'exit_code': int(getattr(predicate_result, 'exit_code', -1)),
        'error_note': str(getattr(predicate_result, 'error_note', '') or ''),
    }
    rec = _rust_call('proactive.reconcile_poll', {
        'id_key': 'task_id', 'id_val': task_id, 'user_id': user_id, 'kind': kind,
        'current_streak': int(task.get('promotion_streak', 0) or 0), 'poll_log_rows': poll_rows,
        'predicate': pred_payload, 'llm_ready': None if llm_ready is None else bool(llm_ready),
        'llm_available': bool(llm_available), 'promotion_threshold': promotion_streak_threshold(),
        'fallback_threshold': fallback_streak_threshold(), 'allow_promotion': True, 'allow_demotion': True,
        'now_iso': now, 'cmd_prefix': 'scheduler.reconcile', 'cmd_suffix': now,
    })
    outcome = ReconcileOutcome(**rec['outcome'])
    try:
        if rec['update_fields'] is not None:
            _scheduler_client(write=True).command('scheduler.task.update', rec['update_fields'], rec['command_id'])
        if outcome.promoted:
            audit_log('proactive_predicate_promoted', task_id=task_id, **predicate_audit_fields(task), streak=outcome.new_streak)
            logger.info('[Proactive:%s] Predicate promoted to code (streak=%d)', task_log_tag(task_id), outcome.new_streak)
        elif outcome.demoted:
            audit_log('proactive_predicate_demoted', task_id=task_id, **predicate_audit_fields(task), reason=rec['demote_reason_200'])
            logger.warning('[Proactive:%s] Predicate demoted to hybrid: %s', task_log_tag(task_id), outcome.note)
    except Exception as e:
        logger.error('[Proactive:%s] Failed to persist reconcile transition: %s', task_log_tag(task_id), e, exc_info=True)
    return outcome


def get_poll_log(task_id: str, *, user_id: int, limit: int = 30) -> list[dict]:
    try:
        return _scheduler_client().query('scheduler.poll.log', {'task_id': task_id, 'user_id': int(user_id), 'limit': limit})
    except Exception as e:
        logger.warning('[Proactive] Failed to get poll log for task %s: %s', task_id, e, exc_info=True)
        return []


def execute_proactive_task(task: dict[str, Any]) -> str | None:
    from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn
    log_prefix = f'[Proactive:{task_log_tag(task["id"])}]'
    req = _rust_call('proactive.turn_request', {'task': task, 'now_text': datetime.now().isoformat()})
    if req is None:
        logger.error('%s Missing target_conv_id or instruction — cannot execute', log_prefix)
        return None
    logger.info('%s 🚀 Executing agent task in conv=%s (poll #%d triggered)', log_prefix, req['target_conv_id'], task.get('poll_count', 0))
    try:
        dispatch = dispatch_scheduled_turn(
            conversation_id=req['target_conv_id'], user_message=req['user_message'],
            tools_config=req['tools_config'], user_id=req['user_id'],
            command_id=req['command_id'], log_prefix=log_prefix)
    except Exception as exc:
        logger.error('%s Scheduled turn dispatch failed: %s', log_prefix, exc, exc_info=True)
        return None
    if dispatch.disposition != 'started':
        logger.info('%s Scheduled turn not started (%s)', log_prefix, dispatch.disposition)
        return None
    return dispatch.task_id


def is_task_executing(task: dict[str, Any]) -> bool:
    last_id = task.get('last_execution_task_id', '')
    if not last_id:
        return False
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    running = chat_task_runtime.get_owned(last_id, user_id=int(task['user_id']))
    return bool(running and running.get('status') == 'running')


def should_auto_disable(task: dict[str, Any]) -> bool:
    res = _rust_call('proactive.should_auto_disable', {
        'task': {k: task.get(k) for k in ('max_executions', 'execution_count', 'expires_at')},
        'now_local_naive': datetime.now().isoformat(), 'now_utc_rfc3339': datetime.now(timezone.utc).isoformat(),
    })
    if res['disable']:
        logger.info('[Proactive:%s] Auto-disabling: %s', task_log_tag(task['id']), res['reason'])
        return True
    return False


__all__ = [
    'gather_system_status', 'poll_decision', 'record_poll', 'get_poll_log',
    'execute_proactive_task', 'is_task_executing', 'should_auto_disable',
    'evaluate_condition_predicate', 'apply_reconcile_poll', 'predicate_status',
]
