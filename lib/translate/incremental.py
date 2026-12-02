"""Incrementally translate narration while an authoritative turn runs."""

from __future__ import annotations

from contextlib import nullcontext
import os
import queue
import threading
import time
import weakref
from typing import Any

from lib.knowledge import _rust_bridge
from lib.log import get_logger, task_log_tag
from lib.translate._completed_cache import CompletedTranslationCache
from lib.translate._operation_buffer import IncrementalOperationBuffer, segment_kind
from runtime_guards import resolve_resource_budget

logger = get_logger(__name__)
_call = _rust_bridge.call
_SOURCE, _STOP = 'English', object()
_PREVIEW_DEADLINE_SECONDS = resolve_resource_budget('TOFU_INCREMENTAL_TRANSLATE_PREVIEW_DEADLINE_SECONDS', minimum=5, maximum=300)
_PREVIEW_SOURCE_CHARS_PER_SECOND, _PREVIEW_DEADLINE_CAP_SECONDS = 180.0, 120.0
_PREVIEW_MAX_429_ATTEMPTS = resolve_resource_budget('TOFU_INCREMENTAL_TRANSLATE_PREVIEW_MAX_429_ATTEMPTS', minimum=1, maximum=8)
_TASK_PREVIEW_STATE = '_incremental_translate_preview_state'
_PREVIEW_STATE_STARTED, _PREVIEW_STATE_CIRCUITS = 'started', 'circuits'
_PREVIEW_STATE_FAILURES, _PREVIEW_STATE_PAUSED_UNTIL, _PREVIEW_STATE_PAUSE_SECONDS = 'failures', 'pausedUntil', 'pauseSeconds'
_PREVIEW_STATE_ATTEMPTS, _PREVIEW_STATE_DEFERRED = 'attempts', 'deferred'
_PREVIEW_FAILURE_LIMIT, _PREVIEW_PAUSE_BASE_SECONDS, _PREVIEW_PAUSE_CAP_SECONDS, _PREVIEW_MAX_ATTEMPTS_PER_BLOCK = 3, 60.0, 600.0, 3

_accumulators: dict[str, '_Accumulator'] = {}
_accumulators_lock = threading.RLock()
_worker_threads: weakref.WeakSet[threading.Thread] = weakref.WeakSet()
_shutdown_started = False
_retired_stamps: dict[int, int] = {}
_shutdown_condition = threading.Condition(_accumulators_lock)


def _preview_deadline_seconds(source: str) -> float:
    return float(_call('translate_incremental_preview_deadline', {'source_chars': len(source), 'floor_seconds': float(_PREVIEW_DEADLINE_SECONDS)}))


def _enabled_for(task: dict[str, Any] | None) -> bool:
    auto = False
    if task:
        from lib.conv_config import resolve_auto_translate
        auto = bool(resolve_auto_translate(task.get('config') or {}))
    return bool(_call('translate_incremental_check_admission', {
        'env_flag': os.environ.get('TOFU_INCREMENTAL_TRANSLATE', '1'),
        'has_task': bool(task), 'has_id': bool(task and task.get('id')),
        'has_conv_id': bool(task and task.get('convId')), 'has_turn_id': bool(task and task.get('_turnId')),
        'auto_translate': auto,
    }))


def _owner_id(task: dict[str, Any]):
    from lib.tasks_pkg.manager._registry import task_user_id
    return task_user_id(task)


def _task_preview_state(task: dict[str, Any], *, create: bool = False) -> dict[str, Any]:
    state = task.get(_TASK_PREVIEW_STATE)
    if isinstance(state, dict):
        return state
    if not create:
        return {}
    task[_TASK_PREVIEW_STATE] = state = {}
    return state


def _task_preview_started(task: dict[str, Any]) -> int:
    try:
        return max(0, int(_task_preview_state(task).get(_PREVIEW_STATE_STARTED) or 0))
    except (TypeError, ValueError):
        return 0


def _preview_circuit(state: dict[str, Any], kind: str) -> dict[str, Any]:
    return state.setdefault(_PREVIEW_STATE_CIRCUITS, {}).setdefault(kind, {})


def _preview_paused(state: dict[str, Any], kind: str) -> bool:
    circuit = (state.get(_PREVIEW_STATE_CIRCUITS) or {}).get(kind) or {}
    return bool(_call('translate_incremental_preview_paused', {'circuit': circuit, 'now': time.monotonic()}))


def _sync_circuit(circuit: dict[str, Any], updated: dict[str, Any]) -> None:
    circuit.clear()
    circuit.update(updated)


def _pop_if_same(task_id: str, acc: Any) -> None:
    with _accumulators_lock:
        if _accumulators.get(task_id) is acc:
            _accumulators.pop(task_id, None)


def _defer_preview(state: dict[str, Any], key: int | str, text: str, *, failed: bool = False) -> bool:
    with state.setdefault('cacheLock', threading.Lock()):
        attempts = state.setdefault(_PREVIEW_STATE_ATTEMPTS, {})
        plan = _call('translate_incremental_defer_plan', {
            'cancelled': bool(state.get('cancelled')), 'failed': bool(failed),
            'current_attempts': int(attempts.get(key, 0)), 'max_attempts': int(_PREVIEW_MAX_ATTEMPTS_PER_BLOCK),
        })
        if plan['action'] == 'cancelled':
            return False
        if plan['update_attempts']:
            attempts[key] = plan['spent']
        deferred = state.get(_PREVIEW_STATE_DEFERRED)
        if plan['action'] == 'exhausted':
            if deferred is not None:
                deferred.pop(key, None)
            return False
        if deferred is None:
            deferred = state[_PREVIEW_STATE_DEFERRED] = CompletedTranslationCache().view('originals')
        deferred[key] = str(text)
        return True


def _clear_task_preview_state(task: dict[str, Any] | None, *, cancelled: bool = False) -> None:
    state = task.pop(_TASK_PREVIEW_STATE, None) if isinstance(task, dict) else None
    if not isinstance(state, dict):
        return
    lock = state.get('cacheLock')
    with lock if lock is not None else nullcontext():
        if (deferred := state.get(_PREVIEW_STATE_DEFERRED)) is not None:
            deferred.clear()
        if not cancelled:
            return
        state['cancelled'] = True
        if (cache := state.get('cache')) is not None:
            cache.clear()
        else:
            state.get('translations', {}).clear()
            state.get('originals', {}).clear()


def _model_batch_segment_key(task: dict[str, Any], segment_type: str, round_num: int) -> str:
    from lib.tool_results.tool_round_identity import model_batch_segment_block_id
    return model_batch_segment_block_id(
        segment_type, round_num,
        attempt_id=task.get('_attemptId') or task.get('attemptId') or '',
        task_id=task.get('id') or task.get('taskId') or '',
    )


class _Accumulator:
    def __init__(self, task: dict[str, Any]) -> None:
        from lib.conv_config import resolve_translate_target, target_lang_code

        self._preview_state = _task_preview_state(task, create=True)
        self.task_id, self.conversation_id, self.turn_id = str(task['id']), str(task['convId']), str(task['_turnId'])
        self.message_id, self.user_id = str(task.get('_assistantMsgId') or ''), _owner_id(task)
        self.target = resolve_translate_target(task.get('config') or {})
        self.target_code = target_lang_code(self.target)
        self._lock = self._preview_state.setdefault('cacheLock', threading.Lock())
        with self._lock:
            cache = self._preview_state.get('cache')
            if cache is None:
                cache = CompletedTranslationCache()
                originals, translations = cache.view('originals'), cache.view('translations')
                originals.update(self._preview_state.get('originals', {}))
                translations.update(self._preview_state.get('translations', {}))
                self._preview_state.update(cache=cache, originals=originals, translations=translations)
            self._cache, self.originals, self.translations = cache, self._preview_state['originals'], self._preview_state['translations']
        self.model, self._preview_segments_started = 'unknown', _task_preview_started(task)
        self._cancel_event, self._startup_gate, self._startup_requested = threading.Event(), threading.Event(), False
        self._queue = IncrementalOperationBuffer()
        self._thread = threading.Thread(target=self._run, daemon=True, name=f'turn-translate-{self.turn_id[:8]}')

    def start(self) -> None:
        with _accumulators_lock:
            if _shutdown_started or self._cancel_event.is_set():
                raise RuntimeError('incremental translation owner is closing')
            if self._thread.ident is not None:
                raise RuntimeError('incremental translation worker already started')
            self._startup_requested = True
            _worker_threads.add(self._thread)
            try:
                self._thread.start()
            except BaseException:
                if not self._thread.is_alive():
                    _worker_threads.discard(self._thread)
                self._cancel_event.set()
                self._queue.close()
                self._startup_gate.set()
                raise
            self._startup_gate.set()

    def submit(self, key: int | str, text: str) -> bool:
        if self._queue.put_segment(key, str(text or '')) < 0:
            return False
        if key != 'thinking:terminal':
            self._requeue_deferred(key)
        return True

    def _requeue_deferred(self, submitted: int | str) -> None:
        with self._lock:
            deferred = self._preview_state.get(_PREVIEW_STATE_DEFERRED)
            if not deferred:
                return
            deferred.pop(submitted, None)
            for key in list(deferred):
                if _preview_paused(self._preview_state, segment_kind(key)):
                    continue
                if self._queue.put_segment(key, deferred[key]) < 0:
                    return
                del deferred[key]

    def finalize(self, content: str) -> bool:
        return self.stamp_only()

    def stamp_only(self) -> bool:
        if self._cancel_event.is_set():
            return False
        return self._queue.put_terminal(('stamp',), replace=True, preserve_segment_keys=frozenset({'thinking:terminal'})) >= 0

    def cancel(self) -> bool:
        self._cancel_event.set()
        with self._lock:
            self._preview_state['cancelled'] = True
            self._cache.clear()
            if (deferred := self._preview_state.get(_PREVIEW_STATE_DEFERRED)) is not None:
                deferred.clear()
        dropped = self._queue.put_terminal(_STOP, replace=True, discard_segments=True)
        if self._thread.ident is None:
            self._queue.close()
            _pop_if_same(self.task_id, self)
        return dropped >= 0

    def _run(self) -> None:
        try:
            if self._startup_requested:
                self._startup_gate.wait()
                if self._cancel_event.is_set():
                    return
            while True:
                try:
                    item = self._queue.get(timeout=0)
                except queue.Empty:
                    logger.debug('[IncTranslate] task=%s idle worker retired; completed segment cache retained for terminal handoff', task_log_tag(self.task_id))
                    return
                if item is _STOP:
                    return
                if item[0] == 'segment':
                    self._process_preview_segment(item[1], item[2])
                    continue
                if item[0] == 'stamp':
                    self._commit_segments_only()
                    return
                raise RuntimeError(f'Unknown incremental translation operation: {item[0]}')
        except Exception as exc:
            logger.error('[IncTranslate] task=%s failed: %s', task_log_tag(self.task_id), exc, exc_info=True)
            self._push({'type': 'error', 'status': 'error', 'error': str(exc)[:300]})
        finally:
            try:
                self._queue.close()
            finally:
                _pop_if_same(self.task_id, self)

    def _process_preview_segment(self, key: int | str, original: str) -> None:
        terminal_reasoning, kind = key == 'thinking:terminal', segment_kind(key)
        if not terminal_reasoning and _preview_paused(self._preview_state, kind):
            _defer_preview(self._preview_state, key, original)
            return
        if not terminal_reasoning:
            self._preview_segments_started += 1
            self._preview_state[_PREVIEW_STATE_STARTED] = self._preview_segments_started
        try:
            self._translate_segment(
                key, original,
                max_429_attempts=None if terminal_reasoning else _PREVIEW_MAX_429_ATTEMPTS,
                defer_on_shared_contention=not terminal_reasoning,
            )
        except Exception as exc:
            policy = {
                'now': time.monotonic(), 'failure_limit': _PREVIEW_FAILURE_LIMIT,
                'pause_base': _PREVIEW_PAUSE_BASE_SECONDS, 'pause_cap': _PREVIEW_PAUSE_CAP_SECONDS,
                'task_tag': task_log_tag(self.task_id), 'kind': kind,
            }
            if not terminal_reasoning and getattr(exc, 'is_shared_contention', False):
                circuit = _preview_circuit(self._preview_state, kind)
                res = _call('translate_incremental_on_contention', {
                    **policy, 'circuit': circuit,
                    'request_dispatched': not getattr(exc, 'request_not_dispatched', False),
                    'retry_after_s': getattr(exc, 'retry_after_s', None),
                })
                _sync_circuit(circuit, res['circuit'])
                _defer_preview(self._preview_state, key, original, failed=res['defer_failed'])
                logger.info('%s', res['log_message'])
                return
            circuit = _preview_circuit(self._preview_state, kind) if not terminal_reasoning else {}
            res = _call('translate_incremental_on_failure', {
                **policy, 'terminal_reasoning': terminal_reasoning, 'circuit': circuit,
                'key_str': str(key), 'exc_str': str(exc),
            })
            if not terminal_reasoning:
                _sync_circuit(circuit, res['circuit'])
                _defer_preview(self._preview_state, key, original, failed=True)
            for warn in res['warnings']:
                logger.warning('%s', warn)
        else:
            if terminal_reasoning:
                return
            circuit = _preview_circuit(self._preview_state, kind)
            res = _call('translate_incremental_on_success', {
                'terminal_reasoning': False, 'circuit': circuit, 'task_tag': task_log_tag(self.task_id), 'kind': kind,
            })
            if res['pop_attempt']:
                self._preview_state.get(_PREVIEW_STATE_ATTEMPTS, {}).pop(key, None)
            _sync_circuit(circuit, res['circuit'])
            if res['resumed_log']:
                logger.info('%s', res['resumed_log'])

    def _translate_segment(self, key: int | str, original: str, *, max_429_attempts: int | None, defer_on_shared_contention: bool) -> None:
        original = str(original or '')
        if not original.strip():
            return
        with self._lock:
            if key in self.originals:
                return
        translated, model = self._translate(
            original, progress_cb=lambda partial: self._push_segment_progress(key, partial),
            overall_deadline=_preview_deadline_seconds(original),
            max_429_attempts=max_429_attempts, defer_on_shared_contention=defer_on_shared_contention,
        )
        with self._lock:
            if self._cancel_event.is_set() or self._preview_state.get('cancelled'):
                return
            self._cache.put_pair(key, original, translated)
            if model:
                self.model = model
        self._push_segment_progress(key, translated)

    def _translate(self, original: str, progress_cb=None, overall_deadline: float | None = None,
                   max_429_attempts: int | None = None, defer_on_shared_contention: bool = False) -> tuple[str, str]:
        prep = _call('translate_incremental_prepare_translate', {'original': original})
        if prep['short_circuit']:
            for warn in prep['warnings']:
                logger.warning('%s', warn)
            return prep['translated'], prep['model']
        from lib.translate.skip_policy import should_skip_automatic_translation
        if should_skip_automatic_translation(original, self.target, self.target_code):
            return original, 'skipped'
        from lib.translate.engine import _translate_freetext
        from lib.translate.notranslate import _reattach_notranslate_blocks_partial
        from lib.translate.prompt import _build_translate_prompt

        protected = prep['protected']
        translated, usage = _translate_freetext(
            prep['body'], _build_translate_prompt(self.target, _SOURCE), source=_SOURCE, target=self.target,
            progress_cb=(lambda p: progress_cb(_reattach_notranslate_blocks_partial(p, protected))) if progress_cb is not None else None,
            overall_deadline=overall_deadline, abort_check=self._cancel_event.is_set,
            max_429_attempts=max_429_attempts, defer_on_shared_contention=defer_on_shared_contention,
        )
        fin = _call('translate_incremental_finalize_translate', {
            'translated': str(translated or ''), 'usage': usage if isinstance(usage, dict) else None, 'protected': protected,
        })
        for warn in fin['warnings']:
            logger.warning('%s', warn)
        return fin['translated'], fin['model']

    def _commit_segments_only(self, *, terminal: bool = True) -> bool:
        with self._lock:
            if self._cancel_event.is_set() or self._preview_state.get('cancelled'):
                return False
            snapshot = self._cache.freeze(read_lock=self._lock)
        try:
            return self._commit_cache_snapshot(snapshot, terminal=terminal)
        finally:
            snapshot.close()

    def _commit_cache_snapshot(self, snapshot, *, terminal: bool) -> bool:
        by_round, sources = snapshot.translations, snapshot.originals
        if not by_round:
            return False
        from lib.translate.commit import commit_translation_to_turn
        from lib.turn_lifecycle import LifecycleConflict
        try:
            commit_translation_to_turn(
                self.conversation_id, self.turn_id, None, '', user_id=self.user_id,
                segment_translations=by_round, segment_sources=sources,
            )
        except Exception as exc:
            if terminal:
                raise
            if isinstance(exc, LifecycleConflict) and exc.code == 'turn_in_progress':
                logger.debug('[IncTranslate] task=%s cache awaits Turn settlement', task_log_tag(self.task_id))
            else:
                logger.warning('[IncTranslate] task=%s idle stamp deferred: %s', task_log_tag(self.task_id), exc)
            return False
        if terminal:
            with self._lock:
                self._cache.clear()
            self._push({'type': 'done', 'status': 'done'})
        return True

    def _push_segment_progress(self, key: int | str, partial: str) -> None:
        res = _call('translate_incremental_push_payload', {'segment_progress': True, 'key_str': str(key), 'partial': str(partial or '')})
        if res['emit']:
            self._push(res['payload'], latest_value_key=res['latest_value_key'])

    def _push(self, payload: dict[str, Any], *, latest_value_key: str | None = None) -> None:
        if self._cancel_event.is_set():
            return
        try:
            from lib.agent_core.push import push_event
            envelope = _call('translate_incremental_push_payload', {
                'payload': payload, 'conversation_id': self.conversation_id, 'turn_id': self.turn_id, 'message_id': self.message_id,
            })
            push_event('translate', self.task_id, envelope, user_id=self.user_id, latest_value_key=latest_value_key)
        except Exception as exc:
            logger.debug('[IncTranslate] task=%s push failed: %s', task_log_tag(self.task_id), exc)


def _submit_keyed(task, key: int | str, text) -> bool:
    try:
        if not text or not str(text).strip() or not _enabled_for(task):
            return False
        preview_state = _task_preview_state(task)
        if key != 'thinking:terminal' and _preview_paused(preview_state, segment_kind(key)):
            _defer_preview(preview_state, key, str(text))
            return False
        task_id = str(task['id'])
        while True:
            created = False
            with _accumulators_lock:
                if _shutdown_started or task.get('_incremental_translate_terminal_requested'):
                    return False
                acc = _accumulators.get(task_id)
                if acc is None:
                    acc = _accumulators[task_id] = _Accumulator(task)
                    task['_incremental_translate_active'] = True
                    created = True
            try:
                if not acc.submit(key, str(text)):
                    if getattr(acc, '_queue', None) is not None and acc._queue.retired_for_idle():
                        _pop_if_same(task_id, acc)
                        continue
                    if created:
                        acc._queue.close()
                        _pop_if_same(task_id, acc)
                    return False
                with _accumulators_lock:
                    thread = getattr(acc, '_thread', None)
                    if (created and thread is None) or (thread is not None and thread.ident is None):
                        acc.start()
                return True
            except Exception:
                q = getattr(acc, '_queue', None)
                with _accumulators_lock:
                    thread, cancelled = getattr(acc, '_thread', None), getattr(acc, '_cancel_event', None)
                    keep = thread is not None and not (cancelled and cancelled.is_set())
                    if keep and thread.ident is None:
                        if q is not None and q.snapshot()['depth'] and not _shutdown_started:
                            try:
                                acc.start()
                            except Exception as err:
                                logger.debug('_submit_keyed failure handled: %s', type(err).__name__)
                                keep = False
                        else:
                            keep = False
                    if not keep:
                        if q is not None:
                            q.close()
                        if _accumulators.get(task_id) is acc:
                            _accumulators.pop(task_id, None)
                        task.pop('_incremental_translate_active', None)
                raise
    except Exception as exc:
        logger.warning('[IncTranslate] submit failed: %s', exc)
        return False


def submit_round_segment(task, round_num, text) -> bool:
    try:
        return _submit_keyed(task, _model_batch_segment_key(task, 'text', int(round_num)), text)
    except (TypeError, ValueError):
        return False


def submit_thinking_segment(task, block_id, text) -> bool:
    parsed = _call('translate_incremental_parse_thinking_key', {'block_id': str(block_id or '')})
    if not parsed['valid']:
        return False
    key = _model_batch_segment_key(task, 'thinking', parsed['round_number']) if parsed['needs_batch_key'] else parsed['key']
    return _submit_keyed(task, key, text)


def _stamp_retired_cache(task) -> bool:
    tid = threading.get_ident()
    with _accumulators_lock:
        if _shutdown_started:
            return False
        _retired_stamps[tid] = _retired_stamps.get(tid, 0) + 1
    try:
        return _stamp_retired_cache_owned(task)
    finally:
        with _shutdown_condition:
            rem = _retired_stamps[tid] - 1
            if rem:
                _retired_stamps[tid] = rem
            else:
                del _retired_stamps[tid]
            _shutdown_condition.notify_all()


def _stamp_retired_cache_owned(task) -> bool:
    if not _task_preview_state(task).get('translations'):
        _clear_task_preview_state(task)
        return False
    try:
        committed = _Accumulator(task)._commit_segments_only()
    except Exception as exc:
        logger.warning('[IncTranslate] retired cache handoff failed: %s', exc)
        return False
    _clear_task_preview_state(task)
    return committed


def _finalize_with(task, method_name: str, *args: Any) -> bool:
    task_id = str((task or {}).get('id') or '')
    with _accumulators_lock:
        if isinstance(task, dict):
            task['_incremental_translate_terminal_requested'] = True
        acc = _accumulators.get(task_id)
    if acc is not None and getattr(acc, method_name)(*args):
        _clear_task_preview_state(task)
        return True
    return _stamp_retired_cache(task)


def finalize_incremental(task, content, **_ignored) -> bool:
    return _finalize_with(task, 'finalize', str(content or ''))


def finalize_incremental_stamp_only(task, **_ignored) -> bool:
    return _finalize_with(task, 'stamp_only')


def cancel_incremental(task) -> bool:
    task_id = str((task or {}).get('id') or '')
    with _accumulators_lock:
        if isinstance(task, dict):
            task['_incremental_translate_terminal_requested'] = True
        acc = _accumulators.get(task_id)
    accepted = acc.cancel() if acc is not None else False
    _clear_task_preview_state(task, cancelled=True)
    return accepted


def shutdown_incremental_translations() -> None:
    global _shutdown_started
    with _accumulators_lock:
        threads = tuple(_worker_threads)
        if threading.current_thread() in threads or threading.get_ident() in _retired_stamps:
            raise RuntimeError('incremental translation callback cannot join its own owner')
        _shutdown_started = True
        accs = tuple(_accumulators.values())
    for acc in accs:
        acc.cancel()
    for thread in threads:
        thread.join()
    with _shutdown_condition:
        _shutdown_condition.wait_for(lambda: not _retired_stamps)
        for thread in threads:
            _worker_threads.discard(thread)


def preview_translations_for_conversation(conversation_id: str, *, user_id: int) -> list[dict[str, Any]]:
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    candidates = [
        {
            'convId': str(t.get('convId') or ''), 'status': t.get('status'),
            'aborted': bool(t.get('aborted')), 'turnId': str(t.get('_turnId') or ''),
            'translations': _completed_preview_translations(t),
        }
        for t in chat_task_runtime.snapshot_owned(user_id=user_id)
        if str(t.get('convId') or '') == conversation_id
    ]
    return _call('translate_incremental_rehydrate_filter', {'conversation_id': conversation_id, 'tasks': candidates})


def _completed_preview_translations(task: dict[str, Any]) -> dict[str, str]:
    state = _task_preview_state(task)
    lock = state.get('cacheLock')
    if lock is None:
        return {}
    with lock:
        translations = state.get('translations')
        if state.get('cancelled') or not translations:
            return {}
        return {str(key): translations[key] for key in list(translations)}


__all__ = [
    'preview_translations_for_conversation', 'submit_round_segment', 'submit_thinking_segment',
    'finalize_incremental', 'finalize_incremental_stamp_only', 'cancel_incremental', 'shutdown_incremental_translations',
]
