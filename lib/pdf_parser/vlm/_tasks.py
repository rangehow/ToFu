"""Demand-driven owner-scoped task lifecycle for VLM PDF transcription (Rust-backed queries)."""

import threading
import time as _time

from lib.agent_core.fair_work_lane import OwnerFairWorkLane
from lib.billing import _rust_bridge
from lib.error_envelope import from_exception, make_envelope
from lib.identity import require_user_id
from lib.ids import short_id
from lib.llm.llm_errors import AbortedError
from lib.log import get_logger
from lib.pdf_parser.vlm._parse import vlm_parse_pdf
from lib.pdf_parser.vlm._policy import vlm_task_timeout_seconds, vlm_task_workers, vlm_worker_idle_seconds

logger = get_logger(__name__)
_vlm_tasks: dict[str, dict] = {}
_vlm_lock = threading.Lock()
_TASK_TTL = 1800
_VLM_TASK_WORKERS = vlm_task_workers()
_VLM_QUEUE_CAPACITY = 0
_TERMINAL_STATUSES = frozenset({'done', 'error'})
_vlm_lane = OwnerFairWorkLane(
    max_workers=_VLM_TASK_WORKERS, queue_capacity=_VLM_QUEUE_CAPACITY,
    idle_seconds=vlm_worker_idle_seconds(), thread_name_prefix='tofu-pdf-vlm', metric_pool='pdf-vlm',
)


def start_vlm_task(pdf_bytes: bytes, filename: str = 'document.pdf', model: str | None = None, *, user_id: int) -> str:
    owner_user_id, task_id, abort_event = require_user_id(user_id, context='VLM parse task'), short_id(n=12), threading.Event()
    _cleanup_old_tasks()
    with _vlm_lock:
        _vlm_tasks[task_id] = {
            'status': 'processing', 'progress': 'queued', 'result': None, 'error': None,
            'filename': filename, 'created': _time.time(), 'user_id': owner_user_id,
            '_abort_event': abort_event, '_input_bytes': len(pdf_bytes),
        }

    def _run():
        deadline_at = _time.monotonic() + vlm_task_timeout_seconds()
        _abort_check = lambda: abort_event.is_set() or _time.monotonic() >= deadline_at
        try:
            with _vlm_lock:
                if current := _vlm_tasks.get(task_id):
                    current.update(progress='0/?', started=_time.time())

            def _prog(done, total):
                with _vlm_lock:
                    if t := _vlm_tasks.get(task_id):
                        t['progress'] = f'{done}/{total}'

            md = vlm_parse_pdf(pdf_bytes, model=model, progress_cb=_prog, abort_check=_abort_check)
            if _abort_check():
                raise AbortedError('VLM PDF task stopped before publication')
            with _vlm_lock:
                if t := _vlm_tasks.get(task_id):
                    t.update(status='done', result=md, finished=_time.time())
        except Exception as exc:
            public_error = TimeoutError('VLM PDF task exceeded its bounded execution deadline') if (isinstance(exc, AbortedError) and not abort_event.is_set() and _time.monotonic() >= deadline_at) else exc
            with _vlm_lock:
                if t := _vlm_tasks.get(task_id):
                    t.update(status='error', error=from_exception(public_error, context='vlm-pdf-parse', source='pdf-parser'), finished=_time.time())
        finally:
            _cleanup_old_tasks()

    def _isolated_run() -> None:
        import contextvars
        contextvars.Context().run(_run)

    try:
        _vlm_lane.submit_task(task_id, owner_user_id, _isolated_run)
    except Exception:
        with _vlm_lock:
            _vlm_tasks.pop(task_id, None)
        raise
    return task_id


def get_vlm_task(task_id: str, *, user_id: int) -> dict | None:
    owner_user_id = require_user_id(user_id, context='VLM task lookup')
    _cleanup_old_tasks()
    with _vlm_lock:
        t = _vlm_tasks.get(task_id)
        return {k: v for k, v in t.items() if not k.startswith('_')} if (t and int(t.get('user_id') or 0) == owner_user_id) else None


def find_vlm_tasks_by_filename(filename: str, *, user_id: int) -> list[dict]:
    owner_user_id = require_user_id(user_id, context='VLM task search')
    _cleanup_old_tasks()
    with _vlm_lock:
        snapshot = [{'taskId': tid, 'status': t['status'], 'progress': t['progress'], 'filename': t['filename'], 'created': t['created'], 'user_id': int(t.get('user_id') or 0), 'error': t.get('error')} for tid, t in _vlm_tasks.items()]
    return _rust_bridge.call('pdf_vlm_find_tasks', {'tasks': snapshot, 'owner_user_id': owner_user_id, 'filename': filename}, sanitize=True)


def cancel_vlm_task(task_id: str, *, user_id: int) -> bool | None:
    owner_user_id = require_user_id(user_id, context='VLM task cancel')
    with _vlm_lock:
        task = _vlm_tasks.get(task_id)
        if not task or int(task.get('user_id') or 0) != owner_user_id:
            return None
        if task.get('status') in _TERMINAL_STATUSES:
            return False
        if isinstance(ae := task.get('_abort_event'), threading.Event):
            ae.set()
    if _vlm_lane.cancel_task(task_id):
        with _vlm_lock:
            task = _vlm_tasks.get(task_id)
            if task and task.get('status') not in _TERMINAL_STATUSES:
                task.update(status='error', error=make_envelope('aborted', detail='VLM PDF task cancelled before execution', context='vlm-pdf-parse', source='pdf-parser'), finished=_time.time())
    return True


def vlm_task_snapshot() -> dict[str, int | float | bool]:
    lane = _vlm_lane.snapshot()
    with _vlm_lock:
        active = sum(t.get('status') not in _TERMINAL_STATUSES for t in _vlm_tasks.values())
        retained = sum(int(t.get('_input_bytes') or 0) for t in _vlm_tasks.values() if t.get('status') not in _TERMINAL_STATUSES)
        terminal = len(_vlm_tasks) - active
    return {**lane, 'registryActive': active, 'registryTerminal': terminal, 'retainedInputBytes': retained, 'resultCapacity': 0}


def _cleanup_old_tasks() -> int:
    now = _time.time()
    with _vlm_lock:
        snapshot = [{'taskId': tid, 'status': t.get('status'), 'finished': t.get('finished'), 'created': t.get('created')} for tid, t in _vlm_tasks.items()]
    remove_ids = _rust_bridge.call('pdf_vlm_expired_task_ids', {'tasks': snapshot, 'now': float(now), 'ttl': float(_TASK_TTL)}, sanitize=True)
    with _vlm_lock:
        return sum(_vlm_tasks.pop(tid, None) is not None for tid in remove_ids)
