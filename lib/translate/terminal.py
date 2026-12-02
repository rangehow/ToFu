"""Schedule automatic translation from a committed terminal turn event."""

from __future__ import annotations

import threading
import time
import uuid
from typing import Any, Mapping

from lib.knowledge import _rust_bridge
from lib.log import get_logger
from lib.translate.commit import content_guard_refusal_recorded

logger = get_logger(__name__)
_call = _rust_bridge.call

_SWEEP_MAX_RESPAWN = 16
_BOOT_SWEEP_CONVERSATION_LIMIT = 32
_BOOT_SWEEP_MAX_AGE_MS = 7 * 24 * 3600 * 1000
_RECOVERY_DEBOUNCE_SECONDS = 300.0
_RECOVERY_TRACKED_CONVERSATIONS = 512
_recovery_guard = threading.Lock()
_recovery_last_attempt: dict[str, float] = {}
_recovery_executor = None


def _admit_turn(conversation_id: str, turn_id: str, content: str, target: str,
                target_code: str, user_id: Any, message_id: str) -> bool:
    from lib.translate.skip_policy import should_skip_automatic_translation

    if should_skip_automatic_translation(content, target, target_code):
        from lib.translate.commit import mark_turn_translation_complete
        mark_turn_translation_complete(conversation_id, turn_id, user_id=user_id)
        _push_noop(conversation_id, turn_id, message_id, user_id=user_id)
        return False
    _spawn_whole_turn_translation(
        conversation_id=conversation_id, turn_id=turn_id, content=content,
        target=target, user_id=user_id, message_id=message_id,
    )
    return True


def schedule_terminal_turn_translations(task: dict[str, Any]) -> bool:
    """Start one detached coordinator for a newly settled executor task."""
    if not task.get('convId') or not task.get('_turnId') or task.get('_terminalTranslationScheduled'):
        return False
    task['_terminalTranslationScheduled'] = True
    from lib.conv_config import resolve_auto_translate
    if not resolve_auto_translate(task.get('config') or {}):
        _cancel_incremental(task)
        return False
    threading.Thread(
        target=_translate_settled_turns, args=(task,), daemon=True,
        name=f"terminal-translate-{str(task['_turnId'])[:8]}",
    ).start()
    return True


def schedule_settled_visible_turn_translations(task: dict[str, Any]) -> int:
    """Eagerly translate each newly settled Flow-visible turn (goal mode)."""
    if not task.get('convId') or not task.get('_turnId'):
        return 0
    from lib.conv_config import resolve_auto_translate
    if not resolve_auto_translate(task.get('config') or {}):
        return 0
    scheduled = task.setdefault('_visibleTurnTranslationsScheduled', set())
    candidates = _call('translate_terminal_visible_candidates', {
        'root_turn_id': str(task['_turnId']),
        'visible_ids': list(task.get('_turnVisibleRunTurnIds') or ()),
        'scheduled': list(scheduled),
    })
    admitted = 0
    for turn_id in candidates:
        if _schedule_one_settled_visible_turn(task, turn_id):
            scheduled.add(turn_id)
            admitted += 1
    return admitted


def _schedule_one_settled_visible_turn(task: dict[str, Any], turn_id: str) -> bool:
    try:
        from lib.conv_config import resolve_translate_target, target_lang_code
        from lib.tasks_pkg.manager._registry import task_user_id
        from lib.translate.commit import content_guard_refusal_recorded as _refused
        from lib.turn_lifecycle import get_turn

        conversation_id, user_id = str(task['convId']), task_user_id(task)
        turn = get_turn(conversation_id, turn_id, user_id=user_id)
        proj = turn.get('projection') or {}
        res = _call('translate_terminal_classify_visible_turn', {
            'turn': turn,
            'content_guard_refused': _refused(proj) if str(proj.get('content') or '').strip() else False,
        })
        if res['action'] == 'wait':
            return False
        if res['action'] == 'admitted_noop':
            return True
        target = resolve_translate_target(task.get('config') or {})
        if _admit_turn(conversation_id, turn_id, res['content'], target, target_lang_code(target), user_id, ''):
            logger.info('[AutoTranslate] scheduled settled flow turn conv=%s turn=%s', conversation_id, turn_id[:8])
        return True
    except Exception as exc:
        logger.debug('[AutoTranslate] settled flow turn schedule failed turn=%s: %s', str(turn_id)[:8], exc)
        return False


def _translate_settled_turns(task: dict[str, Any]) -> None:
    from lib.conv_config import resolve_translate_target, target_lang_code
    from lib.tasks_pkg.manager._registry import task_user_id
    from lib.turn_lifecycle import get_turn

    conversation_id, root_turn_id, user_id = str(task['convId']), str(task['_turnId']), task_user_id(task)
    target = resolve_translate_target(task.get('config') or {})
    target_code = target_lang_code(target)
    candidate_ids = _call('translate_terminal_settled_candidates', {
        'root_turn_id': root_turn_id,
        'visible_ids': list(task.get('_turnVisibleRunTurnIds') or ()),
        'eagerly_scheduled': list(task.get('_visibleTurnTranslationsScheduled') or ()),
    })
    incremental_handoff = False
    if terminal_thinking := str(task.get('thinking') or '').strip():
        try:
            from lib.translate.incremental import submit_thinking_segment
            submit_thinking_segment(task, 'thinking:terminal', terminal_thinking)
        except Exception as exc:
            logger.debug('[AutoTranslate] terminal thinking submit failed: %s', exc)
    try:
        from lib.tasks_pkg.orchestrator._tool_loop_breaker import IDLE_COORDINATOR_WAIT_TEXT
        clean_reason = str((task.get('_toolLoopCleanFinish') or {}).get('reason') or '')
        assistant_msg_id = str(task.get('_assistantMsgId') or '')
        for turn_id in candidate_ids:
            try:
                turn = get_turn(conversation_id, turn_id, user_id=user_id)
            except Exception as exc:
                logger.warning('[AutoTranslate] cannot read conv=%s turn=%s: %s', conversation_id, turn_id[:8], exc)
                continue
            proj = turn.get('projection') or {}
            res = _call('translate_terminal_classify_settled_turn', {
                'turn': turn, 'is_root': turn_id == root_turn_id,
                'content_guard_refused': content_guard_refusal_recorded(proj) if str(proj.get('content') or '').strip() else False,
                'idle_wait_text': IDLE_COORDINATOR_WAIT_TEXT,
                'tool_loop_clean_reason': clean_reason, 'assistant_msg_id': assistant_msg_id,
            })
            if res['stamp_root']:
                from lib.translate.incremental import finalize_incremental_stamp_only
                incremental_handoff = finalize_incremental_stamp_only(task)
            action = res['action']
            if action in ('skip_in_progress', 'skip_terminal'):
                continue
            if action == 'mark_idle_wait':
                from lib.translate.commit import mark_turn_translation_complete
                mark_turn_translation_complete(conversation_id, turn_id, user_id=user_id, reason='coordinator_idle_wait')
                _push_noop(conversation_id, turn_id, res['message_id'], user_id=user_id)
                continue
            _admit_turn(conversation_id, turn_id, res['content'], target, target_code, user_id, res['message_id'])
    except Exception as exc:
        logger.error('[AutoTranslate] coordinator failed conv=%s: %s', conversation_id, exc, exc_info=True)
    finally:
        if not incremental_handoff:
            _cancel_incremental(task)


def _conversation_translate_settings(conversation_id: str, *, user_id: Any) -> dict[str, Any]:
    try:
        from lib.storage import get_storage_client
        doc = get_storage_client().query('conversation.get', {'conv_id': conversation_id, 'user_id': int(user_id), 'derive_messages': False})
        settings = ((doc or {}).get('metadata') or {}).get('settings')
        return settings if isinstance(settings, dict) else {}
    except Exception as exc:
        logger.debug('[AutoTranslate] settings read failed conv=%s: %s', conversation_id, exc)
        return {}


def run_boot_translation_sweep(*, user_id: Any, now_ms: int | None = None) -> dict[str, int]:
    summary = {'scanned': 0, 'swept': 0, 'respawned': 0}
    if user_id in (None, ''):
        return summary
    try:
        from lib.conversations.catalog import list_conversation_metadata
        now = int(now_ms if now_ms is not None else time.time() * 1000)
        rows = list_conversation_metadata(
            user_id=int(user_id), limit=_BOOT_SWEEP_CONVERSATION_LIMIT,
            order_by='updated_at_desc', settings_keys=('autoTranslate', 'uiLang'),
        )
        for item in _call('translate_terminal_filter_boot_rows', {'rows': list(rows), 'now_ms': now, 'max_age_ms': _BOOT_SWEEP_MAX_AGE_MS}):
            summary['scanned'] += 1
            try:
                if respawned := sweep_conversation_translations(item['conv_id'], user_id=user_id, config=item['config']):
                    summary['swept'] += 1
                    summary['respawned'] += respawned
            except Exception as exc:
                logger.debug('[AutoTranslate] boot sweep conv=%s failed: %s', item['conv_id'], exc)
        if summary['respawned']:
            logger.info('[AutoTranslate] boot translation sweep: %s', summary)
        return summary
    except Exception as exc:
        logger.warning('[AutoTranslate] boot translation sweep failed: %s', exc)
        return summary


def sweep_conversation_translations(
    conversation_id: str, *, user_id: Any, config: Mapping[str, Any] | None = None, max_respawn: int = _SWEEP_MAX_RESPAWN,
) -> int:
    if not conversation_id or user_id in (None, ''):
        return 0
    respawned = 0
    try:
        from lib.conv_config import resolve_auto_translate, resolve_translate_target, target_lang_code
        from lib.translate.commit import (
            content_guard_refusal_recorded as _refused,
            translation_unavailable_recorded as _unavailable,
        )
        from lib.translate.skip_policy import should_skip_automatic_translation
        from lib.turn_lifecycle import iter_turn_translation_states_newest_first

        cfg = _conversation_translate_settings(conversation_id, user_id=user_id) if config is None else config
        if not resolve_auto_translate(cfg):
            return 0
        target = resolve_translate_target(cfg)
        target_code = target_lang_code(target)
        active_turns = [t for c, t in _active_whole_turn_keys() if c == conversation_id]
        for row in iter_turn_translation_states_newest_first(conversation_id, user_id=user_id):
            if respawned >= max_respawn:
                break
            try:
                proj = row.get('projection') or {} if isinstance(row, dict) else {}
                has_content = bool(isinstance(row, dict) and str(proj.get('content') or '').strip())
                verdict = _call('translate_terminal_classify_sweep_turn', {
                    'row': row if isinstance(row, dict) else None, 'active_turn_ids': active_turns,
                    'content_guard_refused': _refused(proj) if has_content else False,
                    'unavailable_recorded': _unavailable(proj) if has_content else False,
                })
                if not verdict['eligible'] or should_skip_automatic_translation(verdict['content'], target, target_code):
                    continue
                if _spawn_whole_turn_translation(
                    conversation_id=conversation_id, turn_id=verdict['turn_id'], content=verdict['content'],
                    target=target, user_id=user_id, message_id='', prioritize=False,
                ):
                    respawned += 1
            except Exception as exc:
                logger.debug('[AutoTranslate] sweep skipped one turn conv=%s: %s', conversation_id, exc)
        if respawned:
            logger.info('[AutoTranslate] sweep respawned %d translation(s) conv=%s', respawned, conversation_id)
        return respawned
    except Exception as exc:
        logger.warning('[AutoTranslate] conversation sweep failed conv=%s: %s', conversation_id, exc)
        return respawned


def _active_whole_turn_keys() -> set[tuple[str, str]]:
    try:
        from lib.translate.runtime._state import _translate_runtime
        pairs = _call('translate_terminal_active_whole_turn_keys', {
            'tasks': [{k: t.get(k) for k in ('field', 'status', 'convId', 'turnId')} for t in _translate_runtime.snapshot() if isinstance(t, dict)],
        })
        return {(c, t) for c, t in pairs}
    except Exception as exc:
        logger.debug('[AutoTranslate] live-task probe failed: %s', exc)
        return set()


def _recovery_sweeps():
    global _recovery_executor
    with _recovery_guard:
        if _recovery_executor is None:
            from lib.agent_core.worker_executor import RecoverableAgentExecutor
            _recovery_executor = RecoverableAgentExecutor(
                max_workers=1, queue_capacity=0, max_abandoned_workers=1,
                thread_name_prefix='translate-recovery', metric_pool='translate-recovery', daemon_workers=True,
            )
        return _recovery_executor


def schedule_translation_recovery(conversation_id: str, *, user_id: Any) -> bool:
    if not conversation_id or user_id in (None, ''):
        return False
    now = time.monotonic()
    with _recovery_guard:
        last = _recovery_last_attempt.get(conversation_id)
        if last is not None and now - last < _RECOVERY_DEBOUNCE_SECONDS:
            return False
        if len(_recovery_last_attempt) >= _RECOVERY_TRACKED_CONVERSATIONS:
            _recovery_last_attempt.pop(min(_recovery_last_attempt, key=_recovery_last_attempt.get), None)
        _recovery_last_attempt[conversation_id] = now

    def _run() -> None:
        try:
            if respawned := sweep_conversation_translations(conversation_id, user_id=user_id):
                logger.info('[AutoTranslate] open-path recovery respawned %d translation(s) conv=%s', respawned, conversation_id)
        except Exception as exc:
            logger.debug('[AutoTranslate] open-path recovery failed conv=%s: %s', conversation_id, exc)

    _recovery_sweeps().submit(_run).add_done_callback(_log_refused_recovery)
    return True


def _log_refused_recovery(sweep) -> None:
    if not sweep.cancelled() and sweep.exception() is not None:
        logger.debug('[AutoTranslate] open-path recovery could not start: %s', sweep.exception())


def _spawn_whole_turn_translation(
    *, conversation_id: str, turn_id: str, content: str, target: str, user_id: Any, message_id: str, prioritize: bool = True,
) -> bool:
    from lib.translate import _do_translate, _translate_runtime
    from lib.translate.execution import submit_translation_task

    if (conversation_id, turn_id) in _active_whole_turn_keys():
        logger.debug('[AutoTranslate] turn already translating conv=%s turn=%s', conversation_id, turn_id[:8])
        return False
    task_id = uuid.uuid4().hex[:12]
    payloads = _call('translate_terminal_build_payloads', {
        'mode': 'spawn', 'conversation_id': conversation_id, 'turn_id': turn_id,
        'message_id': message_id, 'user_id': user_id, 'target': target, 'text_len': len(content),
    })
    _translate_runtime.create(user_id=int(user_id), task_id=task_id, meta=payloads['meta'])
    _translate_runtime.update_fields(task_id, fields=payloads['fields'])
    submit_translation_task(
        _translate_runtime, task_id, _do_translate,
        task_id, content, target, 'English', conversation_id, turn_id, 'translatedContent',
        running_fields=payloads['running_fields'], prioritize=prioritize, user_id=user_id, message_id=message_id,
    )
    return True


def _push_noop(conversation_id: str, turn_id: str, message_id: str, *, user_id: Any) -> None:
    try:
        from lib.agent_core.push import push_event
        payload = _call('translate_terminal_build_payloads', {
            'mode': 'noop', 'conversation_id': conversation_id, 'turn_id': turn_id, 'message_id': message_id,
        })
        push_event('translate', f'noop-{uuid.uuid4().hex[:12]}', payload, user_id=user_id)
    except Exception as exc:
        logger.debug('[AutoTranslate] no-op push failed: %s', exc)


def _cancel_incremental(task: dict[str, Any]) -> None:
    try:
        from lib.translate.incremental import cancel_incremental
        cancel_incremental(task)
    except Exception as exc:
        logger.debug('[AutoTranslate] incremental cancel failed: %s', exc)


__all__ = [
    'schedule_terminal_turn_translations', 'schedule_settled_visible_turn_translations',
    'schedule_translation_recovery', 'sweep_conversation_translations', 'run_boot_translation_sweep',
]
