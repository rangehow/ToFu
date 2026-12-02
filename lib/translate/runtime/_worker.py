"""Background worker for one asynchronous translation task."""

from __future__ import annotations

import threading
import time
from typing import Any

from lib.knowledge import _rust_bridge
from lib.log import get_logger, task_log_tag

from ..commit import _is_retryable_storage_error, commit_translation_to_turn
from ..engine import _translate_freetext, translation_total_deadline_seconds
from ..prompt import _build_translate_prompt
from ..status import _format_status_message
from ._segments import _build_segment_translation_map
from ._state import _translate_runtime

logger = get_logger(__name__)
_call = _rust_bridge.call
_COMMIT_RETRY_DELAYS_S = (30.0, 120.0, 300.0)
_TERMINAL_DELIVERABLE_BLOCK_ID = 'text:terminal'


def _enrich_committed_turn_segments(
    task_id: str, conversation_id: str, turn_id: str,
    system_prompt: str, source: str, target: str, *, user_id: Any,
) -> None:
    try:
        segment_sources: dict[Any, str] = {}
        segment_translations = _build_segment_translation_map(
            conversation_id, turn_id, system_prompt, source, target,
            user_id=user_id, segment_sources=segment_sources,
        )
        if not segment_translations:
            return
        commit_translation_to_turn(
            conversation_id, turn_id, None, '', user_id=user_id,
            segment_translations=segment_translations, segment_sources=segment_sources,
        )
        logger.info('[Translate] optional segment enrichment complete task=%s conv=%s turn=%s segments=%d',
                    task_log_tag(task_id), conversation_id, turn_id[:8], len(segment_translations))
    except Exception as segment_error:
        logger.warning('[Translate] optional segment enrichment failed after whole-turn terminal settlement task=%s conv=%s turn=%s: %s',
                       task_log_tag(task_id), conversation_id, turn_id[:8], segment_error)


def _schedule_segment_enrichment(
    task_id: str, conversation_id: str, turn_id: str,
    system_prompt: str, source: str, target: str, *, user_id: Any,
) -> None:
    from ..execution import submit_reconstructible_translation
    try:
        submit_reconstructible_translation(
            f'segments:{task_id}', owner_user_id=int(user_id),
            function=lambda: _enrich_committed_turn_segments(
                task_id, conversation_id, turn_id, system_prompt, source, target, user_id=user_id,
            ),
        )
    except Exception as err:
        logger.warning('[Translate] optional segment enrichment not admitted task=%s conv=%s turn=%s: %s',
                       task_log_tag(task_id), conversation_id, turn_id[:8], err)


def _finish_done(
    task_id: str, conversation_id: str, turn_id: str, message_id: str, field: str,
    translated: str, model: str | None, input_length: int, *,
    user_id: Any, system_prompt: str, source: str, target: str,
) -> None:
    frame = _frame_identity(conversation_id, turn_id, message_id, field,
                            type='done', status='done', translated=translated, model=model)
    _translate_runtime.update_fields(
        task_id, fields={'model': model},
        remove_fields=('statusMessage', 'statusKind', 'statusUpdatedAt', 'partial', 'partialUpdatedAt'),
        only_if_status='running',
    )
    _translate_runtime.finish(task_id, result=translated, terminal_event_fields=frame)
    logger.info('[Translate] task=%s complete %d→%d chars conv=%s turn=%s model=%s',
                task_log_tag(task_id), input_length, len(translated),
                conversation_id or '-', turn_id[:8] if turn_id else '-', model)
    if conversation_id and turn_id and field == 'translatedContent':
        _schedule_segment_enrichment(task_id, conversation_id, turn_id, system_prompt, source, target, user_id=user_id)


def _finish_aborted(task_id: str, conversation_id: str, turn_id: str, message_id: str, field: str) -> None:
    _translate_runtime.finish(
        task_id, terminal_event_fields=_frame_identity(conversation_id, turn_id, message_id, field, type='aborted', status='aborted'),
    )


def _settle_ctx_error(task: dict[str, Any], ctx: dict[str, Any], exc: Exception) -> None:
    _settle_error(
        task, ctx['task_id'], exc, ctx['conv_id'], ctx['turn_id'], ctx['msg_id'], ctx['field'],
        user_id=ctx['user_id'], system_prompt=ctx['system_prompt'], source=ctx['source'], target=ctx['target'],
    )


def _schedule_commit_retry(ctx: dict[str, Any], attempt: int) -> bool:
    plan = _call('translate_worker_commit_retry_delay', {'attempt': attempt, 'delays': list(_COMMIT_RETRY_DELAYS_S)})
    if not plan['should_retry']:
        return False
    delay = float(plan['delay'])

    def _submit() -> None:
        from ..execution import submit_reconstructible_translation
        try:
            submit_reconstructible_translation(
                f"commit-retry:{ctx['task_id']}:{attempt}", owner_user_id=int(ctx['user_id']),
                function=lambda: _run_commit_retry(
                    ctx['task_id'], ctx['conv_id'], ctx['turn_id'], ctx['field'],
                    ctx['translated'], ctx['model'],
                    message_id=ctx['msg_id'], user_id=ctx['user_id'],
                    system_prompt=ctx['system_prompt'], source=ctx['source'],
                    target=ctx['target'], input_length=ctx['input_length'],
                    attempt=attempt,
                ),
            )
        except Exception as err:
            if (task := _translate_runtime.get(ctx['task_id'])) is not None:
                logger.warning('[Translate] commit retry %d not admitted task=%s conv=%s turn=%s: %s',
                               attempt, task_log_tag(ctx['task_id']), ctx['conv_id'], ctx['turn_id'][:8], err)
                _settle_ctx_error(task, ctx, err)

    timer = threading.Timer(delay, _submit)
    timer.daemon = True
    timer.start()
    logger.warning('[Translate] commit retry %d/%d scheduled in %.0fs task=%s conv=%s turn=%s',
                   attempt, plan['total'], delay, task_log_tag(ctx['task_id']), ctx['conv_id'], ctx['turn_id'][:8])
    return True


def _run_commit_retry(
    task_id: str,
    conversation_id: str,
    turn_id: str,
    field: str,
    translated: str,
    model: str | None,
    *,
    message_id: str,
    user_id: Any,
    system_prompt: str,
    source: str,
    target: str,
    input_length: int,
    attempt: int,
) -> None:
    ctx = {
        'task_id': task_id, 'conv_id': conversation_id, 'turn_id': turn_id,
        'msg_id': message_id, 'field': field, 'translated': translated,
        'model': model, 'user_id': user_id, 'system_prompt': system_prompt,
        'source': source, 'target': target, 'input_length': input_length,
    }
    task = _translate_runtime.get(task_id)
    if task is None:
        return
    if task['abort_event'].is_set():
        _finish_aborted(task_id, conversation_id, turn_id, message_id, field)
        logger.info('[Translate] task=%s aborted before commit retry', task_log_tag(task_id))
        return
    try:
        commit_translation_to_turn(conversation_id, turn_id, field, translated, user_id=user_id, model=model)
    except Exception as exc:
        if task['abort_event'].is_set():
            _finish_aborted(task_id, conversation_id, turn_id, message_id, field)
            logger.info('[Translate] task=%s aborted', task_log_tag(task_id))
            return
        if _is_retryable_storage_error(exc) and _schedule_commit_retry(ctx, attempt + 1):
            return
        _settle_ctx_error(task, ctx, exc)
        return
    _finish_done(
        task_id, conversation_id, turn_id, message_id, field,
        translated, model, input_length,
        user_id=user_id, system_prompt=system_prompt, source=source, target=target,
    )


def _do_translate(
    task_id: str, text: str, target: str, source: str,
    conversation_id: str, turn_id: str, field: str, *, user_id: Any, message_id: str = '',
) -> None:
    """Translate text and, when bound, commit it to ``turn_id``."""
    task = _translate_runtime.get(task_id)
    if not task:
        return
    binding = _call('translate_worker_validate_binding', {
        'conversation_id': conversation_id or '', 'turn_id': turn_id or '', 'user_id_present': user_id not in (None, ''),
    })
    bound_to_turn = bool(binding['bound_to_turn'])
    if not binding['valid']:
        _settle_error(task, task_id, ValueError(binding['error_message']), conversation_id, turn_id, message_id, field)
        return

    system_prompt, input_length = _build_translate_prompt(target, source), len(text)
    last_partial_at, protected_blocks = 0.0, []

    def push_running(**extra):
        if conversation_id:
            _translate_runtime.append_event(
                task_id, _frame_identity(conversation_id, turn_id, message_id, field, type='running', status='running', **extra),
            )

    def on_status(event):
        message, kind = _format_status_message(event), event.get('kind', '')
        if _translate_runtime.update_fields(
            task_id, fields={'statusMessage': message, 'statusKind': kind, 'statusUpdatedAt': time.time()}, only_if_status='running',
        ):
            push_running(statusMessage=message, statusKind=kind)

    def on_progress(partial):
        nonlocal last_partial_at
        plan = _call('translate_worker_progress_plan', {
            'now': time.time(), 'last_partial_at': last_partial_at, 'partial': str(partial or ''),
            'protected_blocks': protected_blocks, 'bound_to_turn': bound_to_turn,
            'conversation_id': conversation_id or '', 'turn_id': turn_id or '', 'message_id': message_id or '', 'field': field,
        })
        if not plan['emit']:
            return
        last_partial_at = float(plan['last_partial_at'])
        if _translate_runtime.update_fields(task_id, fields=plan['fields'], only_if_status='running') and plan['frame'] is not None:
            _translate_runtime.append_event(task_id, plan['frame'])

    push_running()
    translated, model = '', None
    try:
        prep = _call('translate_worker_prepare_text', {'text': text})
        protected_blocks = prep['protected_blocks']
        if prep['is_protected_only']:
            translated, model = prep['stripped_original'], 'skipped'
        else:
            body = prep['translatable_text']
            raw_translated, usage = _translate_freetext(
                body, system_prompt, source=source, target=target, status_cb=on_status, progress_cb=on_progress,
                abort_check=task['abort_event'].is_set,
                overall_deadline=translation_total_deadline_seconds(len(body)) if bound_to_turn else None,
            )
            fin = _call('translate_worker_finalize_translation', {
                'translated': str(raw_translated or ''), 'usage': usage if isinstance(usage, dict) else None,
                'protected_blocks': protected_blocks,
            })
            for warn in fin['warnings']:
                logger.warning('%s', warn)
            translated, model = fin['translated'], fin['model']
        if not translated:
            raise RuntimeError('Translation produced empty content')
        if bound_to_turn:
            commit_translation_to_turn(conversation_id, turn_id, field, translated, user_id=user_id, model=model)
        _finish_done(
            task_id, conversation_id, turn_id, message_id, field, translated, model, input_length,
            user_id=user_id, system_prompt=system_prompt, source=source, target=target,
        )
    except Exception as exc:
        if task['abort_event'].is_set():
            _finish_aborted(task_id, conversation_id, turn_id, message_id, field)
            logger.info('[Translate] task=%s aborted', task_log_tag(task_id))
            return
        retry_ctx = {
            'task_id': task_id, 'conv_id': conversation_id, 'turn_id': turn_id, 'field': field,
            'translated': translated, 'model': model, 'msg_id': message_id, 'user_id': user_id,
            'system_prompt': system_prompt, 'source': source, 'target': target, 'input_length': input_length,
        }
        if translated and bound_to_turn and _is_retryable_storage_error(exc) and _schedule_commit_retry(retry_ctx, 1):
            return
        _settle_error(
            task, task_id, exc, conversation_id, turn_id, message_id, field,
            user_id=user_id, system_prompt=system_prompt, source=source, target=target,
        )


def _frame_identity(conversation_id: str, turn_id: str, message_id: str, field: str, **payload) -> dict[str, Any]:
    return _call('translate_worker_frame_identity', {
        'conversation_id': conversation_id or '', 'turn_id': turn_id or '',
        'message_id': message_id or '', 'field': field, 'extra': payload,
    })


def _settle_error(
    task: dict[str, Any], task_id: str, exc: Exception,
    conversation_id: str, turn_id: str, message_id: str, field: str, *,
    user_id: Any = None, system_prompt: str | None = None, source: str = '', target: str = '',
) -> None:
    from lib.error_envelope import from_exception
    from lib.translate.errors import TranslationContentRefused, TranslationDeadlineExhausted, TranslationNoAdmissibleProvider

    err_class = (
        'content_refused' if isinstance(exc, TranslationContentRefused)
        else 'no_admissible_provider' if isinstance(exc, TranslationNoAdmissibleProvider)
        else 'deadline_exhausted' if isinstance(exc, TranslationDeadlineExhausted)
        else 'other'
    )
    plan = _call('translate_worker_classify_error', {
        'error_class': err_class, 'exc_str': str(exc),
        'task_user_id': task.get('_userId'), 'meta_user_id': (task.get('meta') or {}).get('userId'), 'arg_user_id': user_id,
        'conversation_id': conversation_id or '', 'turn_id': turn_id or '', 'message_id': message_id or '', 'field': field,
        'has_system_prompt': system_prompt is not None, 'target': target or '',
        'aborted': bool(task.get('abort_event') and task['abort_event'].is_set()),
    })
    envelope = from_exception(exc, model=task.get('model', '') or '', context='translate', source='lib.translate.runtime', kind=plan['kind'])
    if plan['refused']:
        logger.warning('[Translate] task=%s refused by content guard: %s', task_log_tag(task_id), exc)
    else:
        logger.error('[Translate] task=%s failed: %s', task_log_tag(task_id), exc, exc_info=True)
    if plan['should_mark_failed']:
        try:
            from lib.translate.commit import mark_turn_translation_failed
            mark_turn_translation_failed(conversation_id, turn_id, user_id=plan['owner'], reason=plan['mark_reason'], error=plan['error_message'])
        except Exception as mark_exc:
            logger.debug('[Translate] failure verdict write failed: %s', mark_exc)
    finished = _translate_runtime.finish(task_id, error=envelope, error_context='translate', terminal_event_fields=plan['error_frame'])
    if finished and plan['should_enrich_if_finished']:
        _schedule_segment_enrichment(task_id, conversation_id, turn_id, system_prompt, source, target, user_id=plan['owner'])


__all__ = ['_do_translate']
