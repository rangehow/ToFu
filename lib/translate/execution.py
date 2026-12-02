"""Shared demand-driven execution lane for optional translation."""

from __future__ import annotations

import os
from concurrent.futures import Future
from typing import Any, Callable

from lib.agent_core.fair_work_lane import OwnerFairWorkLane
from lib.agent_core.task_runtime import TaskRuntime
from lib.knowledge import _rust_bridge
from lib.log import get_logger, task_log_tag
from runtime_guards import resolve_resource_budget

from .observability import observed_submission

logger = get_logger(__name__)
_call = _rust_bridge.call


def _worker_idle_seconds() -> float:
    if os.environ.get('TOFU_TRANSLATE_WORKER_IDLE_SECONDS', '').strip() == '0':
        return 0.0
    return float(resolve_resource_budget('TOFU_TRANSLATE_WORKER_IDLE_SECONDS', maximum=86_400))


_translation_lane = OwnerFairWorkLane(
    max_workers=resolve_resource_budget('TOFU_TRANSLATE_WORKERS', maximum=64),
    queue_capacity=0, idle_seconds=_worker_idle_seconds(),
    thread_name_prefix='tofu-translate', metric_pool='translation',
)


def _lane_job_id(runtime: TaskRuntime, task_id: str) -> str:
    return _call('translate_execution_job_id', {'mode': 'runtime', 'prefix': runtime.kind, 'job_id': str(task_id)})


def _attended_lane_job_id(job_id: str) -> str:
    return _call('translate_execution_job_id', {'mode': 'attended', 'job_id': str(job_id or '')})


def _reconstructible_lane_job_id(job_id: str) -> str:
    return _call('translate_execution_job_id', {'mode': 'reconstructible', 'job_id': str(job_id or '')})


def submit_reconstructible_translation(job_id: str, *, owner_user_id: int, function: Callable[[], Any]) -> Future[Any]:
    lane_job_id = _reconstructible_lane_job_id(job_id)
    return observed_submission(lambda w: _translation_lane.submit_task(lane_job_id, owner_user_id, w), lane_job_id, function, kind='reconstructible_worker')


def submit_attended_translation(job_id: str, *, owner_user_id: int, function: Callable[[], Any]) -> Future[Any]:
    lane_job_id = _attended_lane_job_id(job_id)
    return observed_submission(lambda w: _translation_lane.submit_task(lane_job_id, owner_user_id, w, front_of_owner_queue=True), lane_job_id, function, kind='attended_worker')


def cancel_attended_translation(job_id: str) -> bool:
    return _translation_lane.cancel_task(_attended_lane_job_id(job_id))


def submit_translation_task(
    runtime: TaskRuntime, task_id: str, function: Callable[..., Any], *args: Any,
    running_fields: dict[str, Any] | None = None, prioritize: bool = False, **kwargs: Any,
) -> bool:
    lane_job_id = _lane_job_id(runtime, task_id)

    def _run_if_live() -> None:
        task = runtime.get(task_id)
        if task is None:
            return
        if task['abort_event'].is_set():
            runtime.finish(task_id)
            return
        if runtime.mark_running(task_id, fields=running_fields):
            function(*args, **kwargs)

    def _submit(_task_id: str, owner_user_id: int, worker: Callable[[], None]):
        return observed_submission(
            lambda obs: _translation_lane.submit_task(lane_job_id, owner_user_id, obs, front_of_owner_queue=prioritize),
            lane_job_id, worker, kind='background_worker', identity={'task_id': _task_id},
        )

    try:
        runtime.submit_worker(task_id, _submit, _run_if_live)
    except Exception as err:
        from lib.error_envelope import make_envelope
        logger.error('[Translate] background worker admission failed task=%s: %s', task_log_tag(task_id), err, exc_info=True)
        spec = _call('translate_execution_start_failed_spec', {})
        runtime.finish(task_id, error=make_envelope(spec['kind'], detail=spec['detail'], context=spec['context'], source=spec['source']), error_context=spec['context'])
        return False
    return True


def abort_translation_task(runtime: TaskRuntime, task_id: str, *, user_id: int) -> bool:
    if not runtime.abort_owned(task_id, user_id=user_id):
        return False
    if _translation_lane.cancel_task(_lane_job_id(runtime, task_id)):
        runtime.finish(task_id)
    return True


def translation_lane_snapshot() -> dict[str, int | float | bool]:
    return _translation_lane.snapshot()


__all__ = [
    'abort_translation_task', 'cancel_attended_translation', 'submit_reconstructible_translation',
    'submit_attended_translation', 'submit_translation_task', 'translation_lane_snapshot',
]
