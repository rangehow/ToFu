"""lib/scheduler/proactive.py — Proactive Agent: poll → decide → execute.

All pure formatting, prompt building, poll/turn request shaping, ambiguity
streak counting, reconcile patch derivation, and auto-disable evaluation execute
exclusively in Rust (`tofu-scheduler-cli`).
"""

from __future__ import annotations

import json
import time
from datetime import datetime, timezone
from typing import Any

from lib.log import audit_log, get_logger, log_context, task_log_tag
from lib.scheduler._shared import (
    build_poll_system_prompt,
    evaluate_predicate,
    parse_json_decision,
    predicate_audit_fields,
    reconcile_and_decide,
)

from ._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def _scheduler_client(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def gather_system_status(task: dict[str, Any]) -> str:
    """Build a compact status report for the poll LLM."""
    from lib.tasks_pkg.manager.runtime import chat_task_runtime

    running = [
        {
            'task_id': t['id'][:12],
            'conv_id': t.get('convId', '?')[:12],
            'status': t['status'],
            'elapsed': round(time.time() - t.get('created_at', time.time())),
        }
        for t in chat_task_runtime.snapshot_owned(user_id=int(task['user_id']))
        if t.get('status') == 'running'
    ]

    target_conv_id = str(task.get('target_conv_id') or '')
    target_conv = None
    conv_error = False
    if target_conv_id:
        try:
            from lib.conversations.repository import get_conversation
            row = get_conversation(
                target_conv_id,
                user_id=int(task['user_id']),
                message_window=2,
            )
            if row is not None:
                target_conv = {
                    'title': row['title'] or '',
                    'msg_count': row['msg_count'] or 0,
                    'messages': [
                        {'role': m.get('role', '?'),
                         'content': m.get('content') if isinstance(m.get('content'), str)
                         else (None if m.get('content') is None else '[multimodal]')}
                        for m in row.messages[-2:]
                    ],
                }
        except Exception as e:
            logger.debug('[Proactive] Failed to gather conv status: %s', e)
            conv_error = True

    return str(_rust_call('proactive.build_status_report', {
        'task': {
            'name': task.get('name', ''),
            'poll_count': task.get('poll_count', 0),
            'last_poll_at': task.get('last_poll_at'),
            'last_poll_decision': task.get('last_poll_decision'),
            'execution_count': task.get('execution_count', 0),
            'max_executions': task.get('max_executions', 0),
        },
        'running': running,
        'target_conv_id': target_conv_id,
        'target_conv': target_conv,
        'conv_error': conv_error,
        'now_display': datetime.now().strftime('%Y-%m-%d %H:%M:%S'),
    }))


_POLL_SYSTEM_PROMPT = build_poll_system_prompt(
    'act', tools_available=False,
    extra_rules=(
        "\n- act=true means conditions appear met (or it's time for a "
        "scheduled action); act=false means wait for the next poll"
        "\n- If unsure but conditions seem close, prefer act=true "
        "(better to check than miss)"
        "\n- This is poll-only — you cannot use tools here"))


def poll_decision(
    task: dict[str, Any],
    *,
    status_snapshot: str | None = None,
) -> tuple[bool, str, int]:
    """Run a lightweight LLM poll to decide whether to act."""
    from lib.llm_dispatch import smart_chat

    instruction = task.get('command', '')
    status = gather_system_status(task) if status_snapshot is None else status_snapshot
    messages = _rust_call('proactive.build_poll_messages', {
        'instruction': instruction,
        'status': status,
    })

    try:
        with log_context('proactive_poll', logger=logger):
            content, usage = smart_chat(
                messages,
                max_tokens=256,
                temperature=0,
                capability='cheap',
                owner_user_id=int(task['user_id']),
                log_prefix=f'[Proactive:{task_log_tag(task["id"])}]',
            )
    except Exception as e:
        logger.error('[Proactive:%s] Poll LLM call failed: %s', task_log_tag(task['id']), e, exc_info=True)
        return False, f'LLM error: {e}', 0

    tokens_used = usage.get('total_tokens', 0) if isinstance(usage, dict) else 0
    try:
        should_act, reason = parse_json_decision(content, key='act')
    except (json.JSONDecodeError, TypeError, AttributeError) as e:
        logger.warning('[Proactive:%s] Failed to parse poll response: %s — raw: %.500s',
                       task_log_tag(task['id']), e, content)
        should_act = False
        reason = f'Parse error: {(content or "")[:100]}'
    return should_act, reason, tokens_used


def record_poll(task_id: str, decision: str, reason: str, model: str,
                tokens_used: int, status_snapshot: str,
                execution_task_id: str = '', tier: str = 'llm',
                predicate_matched: int = -1, llm_agreed: int = -1, *,
                user_id: int) -> None:
    """Write a poll decision to the proactive_poll_log table."""
    try:
        now = datetime.now().isoformat()
        operation, payload, command_id = _rust_call('proactive.poll_append_request', {
            'task_id': task_id,
            'decision': decision,
            'reason': reason,
            'model': model,
            'tokens_used': int(tokens_used),
            'status_snapshot': status_snapshot,
            'execution_task_id': execution_task_id,
            'tier': tier,
            'predicate_matched': int(predicate_matched),
            'llm_agreed': int(llm_agreed),
            'user_id': int(user_id),
            'now_text': now,
        })
        _scheduler_client(write=True).command(operation, payload, command_id)
    except Exception as e:
        logger.warning('[Proactive] Failed to record poll for task %s: %s', task_id, e, exc_info=True)


def _count_trailing_ambiguous_code_polls(
    task_id: str, *, user_id: int, lookback: int = 20,
) -> int:
    try:
        rows = _scheduler_client().query(
            'scheduler.poll.log', {
                'task_id': task_id, 'user_id': int(user_id),
                'limit': lookback})
    except Exception as e:
        logger.warning('[Proactive:%s] Failed to reconstruct ambiguity streak: %s',
                       task_log_tag(task_id), e, exc_info=True)
        return 0
    return int(_rust_call('proactive.count_trailing_ambiguous', {
        'rows': [dict(r) for r in rows],
    }))


def evaluate_condition_predicate(task: dict[str, Any]):
    """Run this task's shell predicate (code/hybrid tiers)."""
    return evaluate_predicate(task.get('condition_command', '') or '',
                              task.get('condition_regex', '') or '',
                              log_id=task['id'])


def predicate_status(result) -> str:
    """Status lines for one predicate evaluation: verdict, note, fenced output."""
    return str(_rust_call('proactive.predicate_status', {
        'matched': result.matched,
        'exit_code': int(result.exit_code),
        'error_note': result.error_note or '',
        'output': result.output or '',
    }))


def apply_reconcile_poll(task: dict[str, Any], predicate_result, llm_ready,
                         llm_available: bool):
    """Reconcile predicate vs LLM for a code/hybrid proactive task and persist."""
    task_id = task['id']
    kind = task.get('condition_kind', 'llm')
    current_streak = int(task.get('promotion_streak', 0) or 0)
    user_id = int(task['user_id'])
    fallback_streak = (_count_trailing_ambiguous_code_polls(task_id, user_id=user_id)
                       if kind == 'code' else 0)

    outcome = reconcile_and_decide(
        kind=kind, predicate=predicate_result, llm_ready=llm_ready,
        llm_available=llm_available, current_streak=current_streak,
        fallback_streak=fallback_streak)

    try:
        now = datetime.now().isoformat()
        fields = _rust_call('proactive.reconcile_update_fields', {
            'id_key': 'task_id',
            'id_val': task_id,
            'user_id': user_id,
            'now_text': now,
            'kind': kind,
            'current_streak': current_streak,
            'outcome': outcome.__dict__,
        })
        if fields is not None:
            _scheduler_client(write=True).command(
                'scheduler.task.update', fields,
                f'scheduler.reconcile:{task_id}:{now}')
        if outcome.promoted:
            audit_log('proactive_predicate_promoted', task_id=task_id,
                      **predicate_audit_fields(task), streak=outcome.new_streak)
            logger.info('[Proactive:%s] Predicate promoted to code (streak=%d)',
                        task_log_tag(task_id), outcome.new_streak)
        elif outcome.demoted:
            audit_log('proactive_predicate_demoted', task_id=task_id,
                      **predicate_audit_fields(task), reason=outcome.note[:200])
            logger.warning('[Proactive:%s] Predicate demoted to hybrid: %s',
                           task_log_tag(task_id), outcome.note)
    except Exception as e:
        logger.error('[Proactive:%s] Failed to persist reconcile transition: %s',
                     task_log_tag(task_id), e, exc_info=True)
    return outcome


def get_poll_log(task_id: str, *, user_id: int, limit: int = 30) -> list[dict]:
    """Retrieve recent poll log entries for a task."""
    try:
        return _scheduler_client().query(
            'scheduler.poll.log', {
                'task_id': task_id, 'user_id': int(user_id), 'limit': limit})
    except Exception as e:
        logger.warning('[Proactive] Failed to get poll log for task %s: %s', task_id, e, exc_info=True)
        return []


def execute_proactive_task(task: dict[str, Any]) -> str | None:
    """Create a real agentic task in the target conversation and run it."""
    from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn

    task_tag = task_log_tag(task['id'])
    log_prefix = f'[Proactive:{task_tag}]'
    if not task.get('target_conv_id'):
        logger.error('%s No target_conv_id — cannot execute', log_prefix)
        return None
    if not task.get('command'):
        logger.error('%s No instruction (command) — cannot execute', log_prefix)
        return None

    logger.info('%s 🚀 Executing agent task in conv=%s (poll #%d triggered)',
                log_prefix, task.get('target_conv_id'), task.get('poll_count', 0))
    req = _rust_call('proactive.turn_request', {
        'task': task,
        'now_text': datetime.now().isoformat(),
    })
    if req is None:
        return None
    try:
        dispatch = dispatch_scheduled_turn(
            conversation_id=req['target_conv_id'],
            user_message=req['user_message'],
            tools_config=req['tools_config'],
            user_id=req['user_id'],
            command_id=req['command_id'],
            log_prefix=log_prefix,
        )
    except Exception as exc:
        logger.error('%s Scheduled turn dispatch failed: %s', log_prefix, exc, exc_info=True)
        return None
    if dispatch.disposition != 'started':
        logger.info('%s Scheduled turn not started (%s)', log_prefix, dispatch.disposition)
        return None
    return dispatch.task_id


def is_task_executing(task: dict[str, Any]) -> bool:
    """Check if this proactive task has an execution still running."""
    last_exec_task_id = task.get('last_execution_task_id', '')
    if not last_exec_task_id:
        return False
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    running_task = chat_task_runtime.get_owned(last_exec_task_id, user_id=int(task['user_id']))
    return bool(running_task and running_task.get('status') == 'running')


def should_auto_disable(task: dict[str, Any]) -> bool:
    """Check if a proactive task should be auto-disabled."""
    res = _rust_call('proactive.should_auto_disable', {
        'task': {
            'max_executions': task.get('max_executions', 0),
            'execution_count': task.get('execution_count', 0),
            'expires_at': task.get('expires_at', ''),
        },
        'now_local_naive': datetime.now().isoformat(),
        'now_utc_rfc3339': datetime.now(timezone.utc).isoformat(),
    })
    if res['disable']:
        logger.info('[Proactive:%s] Auto-disabling: %s',
                    task_log_tag(task['id']), res['reason'])
        return True
    return False


__all__ = [
    'gather_system_status', 'poll_decision', 'record_poll', 'get_poll_log',
    'execute_proactive_task', 'is_task_executing', 'should_auto_disable',
    'evaluate_condition_predicate', 'apply_reconcile_poll', 'predicate_status',
]
