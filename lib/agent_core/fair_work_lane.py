"""Demand-driven owner-scoped background execution (Rust-backed round-robin scheduler)."""

from __future__ import annotations

from collections.abc import Callable, Hashable
from concurrent.futures import Future
from dataclasses import dataclass
import threading
import time
from typing import Any

from lib.agent_core import _rust_bridge
from lib.log import get_logger
from lib.observability import (
    observe_executor_queue_wait,
    publish_executor_state,
    record_executor_idle_retirement,
    record_executor_rejection,
)

logger = get_logger(__name__)


def _observe(function, *args, **kwargs) -> None:
    try:
        function(*args, **kwargs)
    except Exception as error:
        logger.debug('[WorkLane] observation failed: %s', error)


@dataclass(slots=True)
class _WorkItem:
    job_id: str
    future: Future[Any]
    function: Callable[[], Any]
    queued_at: float


class OwnerFairWorkLane:
    """Lazy demand-driven lane backed by pure-Rust round-robin `FairLaneState`."""

    def __init__(
        self,
        *,
        max_workers: int,
        queue_capacity: int = 0,
        idle_seconds: float,
        thread_name_prefix: str,
        metric_pool: str,
    ) -> None:
        created = _rust_bridge.call(
            'fair_lane_new',
            {'max_workers': int(max_workers), 'queue_capacity': int(queue_capacity), 'idle_seconds': float(idle_seconds)},
        )
        self._handle: int = int(created['handle'])
        self.max_workers = int(max_workers)
        self.queue_capacity = 0
        self.idle_seconds = float(idle_seconds)
        self.thread_name_prefix = str(thread_name_prefix or 'tofu-fair-work')
        self.metric_pool = str(metric_pool or 'fair-work')
        self._condition = threading.Condition(threading.RLock())
        self._jobs_by_id: dict[str, _WorkItem] = {}
        self._running_ids: set[str] = set()
        self._threads: set[threading.Thread] = set()
        self._thread_serial = 0
        self._publish_locked()

    def __del__(self) -> None:
        handle = getattr(self, '_handle', 0)
        bridge = globals().get('_rust_bridge')
        if handle and bridge is not None:
            self._handle = 0
            bridge.queue_drop('fair_lane_drop', {'handle': handle})

    def _state(self) -> dict[str, Any]:
        return _rust_bridge.call('fair_lane_state', {'handle': self._handle, 'resident_threads': len(self._threads)})

    def submit_task(
        self,
        job_id: str,
        owner_key: Hashable,
        function: Callable[[], Any],
        *,
        front_of_owner_queue: bool = False,
    ) -> Future[Any]:
        normalized_job_id = str(job_id or '')
        if not normalized_job_id:
            raise ValueError('job_id must be non-empty')
        if owner_key is None or isinstance(owner_key, bool):
            raise ValueError('owner_key must be explicit')
        try:
            hash(owner_key)
        except TypeError as exc:
            raise ValueError('owner_key must be hashable') from exc
        if not callable(function):
            raise TypeError('function must be callable')
        if not isinstance(front_of_owner_queue, bool):
            raise TypeError('front_of_owner_queue must be boolean')

        owner_tag = f'{type(owner_key).__qualname__}:{owner_key!r}'
        future: Future[Any] = Future()
        now = time.monotonic()
        item = _WorkItem(job_id=normalized_job_id, future=future, function=function, queued_at=now)
        with self._condition:
            res = _rust_bridge.call(
                'fair_lane_submit',
                {
                    'handle': self._handle,
                    'job_id': normalized_job_id,
                    'owner_key': owner_tag,
                    'front_of_owner_queue': front_of_owner_queue,
                    'queued_at': now,
                },
            )
            if not res['ok']:
                _observe(record_executor_rejection, self.metric_pool, reason=res['reason'])
                raise RuntimeError(res['error'])
            self._jobs_by_id[normalized_job_id] = item
            future.add_done_callback(lambda completed, jid=normalized_job_id: self._forget_cancelled(jid, completed))
            try:
                self._ensure_workers_locked()
            except BaseException:
                _rust_bridge.call('fair_lane_rollback', {'handle': self._handle, 'job_id': normalized_job_id})
                self._jobs_by_id.pop(normalized_job_id, None)
                future.cancel()
                _observe(record_executor_rejection, self.metric_pool, reason='worker_start_failed')
                self._publish_locked()
                self._condition.notify_all()
                raise
            self._publish_locked()
            self._condition.notify_all()
        return future

    def cancel_task(self, job_id: str) -> bool:
        jid = str(job_id or '')
        with self._condition:
            res = _rust_bridge.call('fair_lane_cancel', {'handle': self._handle, 'job_id': jid})
            if not res['cancelled']:
                return False
            item = self._jobs_by_id.pop(jid, None)
            self._publish_locked()
            self._condition.notify_all()
        return item.future.cancel() if item is not None else False

    def snapshot(self) -> dict[str, int | float | bool]:
        with self._condition:
            return _rust_bridge.call('fair_lane_snapshot', {'handle': self._handle, 'resident_threads': len(self._threads)})

    def shutdown(self, *, wait: bool = True, cancel_pending: bool = False) -> None:
        cancelled_items: list[_WorkItem] = []
        with self._condition:
            res = _rust_bridge.call('fair_lane_shutdown', {'handle': self._handle, 'cancel_pending': bool(cancel_pending)})
            for jid in res['cancelled_ids']:
                item = self._jobs_by_id.pop(jid, None)
                if item is not None:
                    cancelled_items.append(item)
            threads = tuple(self._threads)
            self._publish_locked()
            self._condition.notify_all()
        for item in cancelled_items:
            item.future.cancel()
        if wait:
            current = threading.current_thread()
            for thread in threads:
                if thread is not current:
                    thread.join()

    def _forget_cancelled(self, job_id: str, future: Future[Any]) -> None:
        if not future.cancelled():
            return
        with self._condition:
            res = _rust_bridge.call('fair_lane_forget_cancelled', {'handle': self._handle, 'job_id': job_id})
            if res['removed']:
                self._jobs_by_id.pop(job_id, None)
                self._publish_locked()
                self._condition.notify_all()
        future.set_running_or_notify_cancel()

    def _ensure_workers_locked(self) -> None:
        st = self._state()
        if st['shutdown']:
            return
        desired = int(st['desired_workers'])
        while len(self._threads) < desired:
            self._thread_serial += 1
            thread = threading.Thread(
                target=self._worker,
                name=f'{self.thread_name_prefix}-{self._thread_serial}',
                daemon=True,
            )
            self._threads.add(thread)
            try:
                thread.start()
            except BaseException:
                self._threads.discard(thread)
                raise

    def _worker(self) -> None:
        current = threading.current_thread()
        retired_for_idle = False
        try:
            while True:
                with self._condition:
                    while True:
                        st = self._state()
                        if st['pending_count'] > 0:
                            break
                        if st['should_retire_idle']:
                            retired_for_idle = True
                            return
                        if st['shutdown']:
                            return
                        if self.idle_seconds <= 0:
                            self._condition.wait()
                            continue
                        notified = self._condition.wait(self.idle_seconds)
                        if self._state()['pending_count'] == 0 and not notified:
                            retired_for_idle = True
                            return
                    popped = _rust_bridge.call('fair_lane_pop_next', {'handle': self._handle})
                    raw_jid = popped['job_id']
                    if not isinstance(raw_jid, str):
                        continue
                    jid = raw_jid
                    item = self._jobs_by_id.get(jid)
                    if item is None:
                        continue
                    if not item.future.set_running_or_notify_cancel():
                        _rust_bridge.call('fair_lane_mark_started', {'handle': self._handle, 'job_id': jid, 'accepted': False})
                        self._jobs_by_id.pop(jid, None)
                        self._publish_locked()
                        item = None
                        continue
                    _rust_bridge.call('fair_lane_mark_started', {'handle': self._handle, 'job_id': jid, 'accepted': True})
                    self._running_ids.add(jid)
                    self._publish_locked()

                _observe(observe_executor_queue_wait, self.metric_pool, time.monotonic() - item.queued_at)
                result = None
                try:
                    result = item.function()
                except BaseException as exc:
                    item.future.set_exception(exc)
                else:
                    item.future.set_result(result)
                finally:
                    with self._condition:
                        self._running_ids.discard(item.job_id)
                        self._jobs_by_id.pop(item.job_id, None)
                        _rust_bridge.call('fair_lane_mark_finished', {'handle': self._handle, 'job_id': item.job_id})
                        self._ensure_workers_locked()
                        self._publish_locked()
                        self._condition.notify_all()
                    item = None
                    result = None
        finally:
            with self._condition:
                self._threads.discard(current)
                if retired_for_idle:
                    _rust_bridge.call('fair_lane_record_retirement', {'handle': self._handle})
                    _observe(record_executor_idle_retirement, self.metric_pool, 1)
                if not self._state()['shutdown']:
                    self._ensure_workers_locked()
                self._publish_locked()
                self._condition.notify_all()

    def _publish_locked(self) -> None:
        pub = self._state()['publish']
        _observe(
            publish_executor_state,
            self.metric_pool,
            workers=pub['workers'],
            queued=pub['queued'],
            active=pub['active'],
            resident_threads=pub['resident_threads'],
        )


__all__ = ['OwnerFairWorkLane']
