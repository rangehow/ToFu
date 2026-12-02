"""One authority watch per execution service, with cancellation routed by task.

Watch response validation executes in pure Rust (`packages/tofu-storage-ops`).
"""

import threading

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.commit_wake import StorageCommitWakeSource
from lib.storage.errors import StorageError
from lib.storage.generated_worker_control import FORMAT


def _map_storage_error(error_type, message, code, detail):
    del detail
    if error_type == 'StorageError':
        return StorageError(code or 'database_protocol_error', message)
    return None


class WorkerControlSignals:
    def __init__(self):
        self._lock = threading.Lock()
        self._active = {}

    def subscribe(self, task_id, wake):
        with self._lock:
            self._active.setdefault(task_id, set()).add(wake)

        def close():
            with self._lock:
                events = self._active[task_id]
                events.remove(wake)
                if not events:
                    del self._active[task_id]
        return close

    def refresh(self, task_ids):
        with self._lock:
            groups = self._active.values() if task_ids is None else (
                self._active.get(task_id, ()) for task_id in task_ids)
            for events in groups:
                for event in events:
                    event.set()


class StorageWorkerWakeSource(StorageCommitWakeSource):
    def __init__(self, client_factory, policy):
        super().__init__(
            client_factory, watch_method='worker_watch',
            interval_ms=policy['heartbeatIntervalMilliseconds'],
            backoff_ms=policy['failureBackoffMilliseconds'],
            thread_name='durable-worker-wake',
        )
        self.signals = WorkerControlSignals()

    def _validate(self, response):
        try:
            _ops_call(
                'storage.worker_wake.validate',
                {'response': response, 'format': FORMAT},
                error_mapper=_map_storage_error,
            )
        except (TypeError, ValueError) as exc:
            raise StorageError('database_protocol_error', 'Invalid worker watch response') from exc

    def _observe(self, cursor, response, hint):
        current = response['cursor']
        if cursor is None or current['epoch'] != cursor['epoch'] or current['queue'] != cursor['queue']:
            hint('authority-commit')
        if cursor is None or current['epoch'] != cursor['epoch']:
            self.signals.refresh(None)
        elif response['cancelTasks'] is None or response['cancelTasks']:
            self.signals.refresh(response['cancelTasks'])

    def _interrupted(self, hint):
        self.signals.refresh(None)
