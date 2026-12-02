"""Task-local execution timestamps, independent of observers and wall-clock jumps (Rust-backed)."""

from dataclasses import dataclass
import time
import uuid

from lib.agent_core import _rust_bridge


@dataclass(frozen=True, slots=True)
class ExecutionClock:
    origin_at_ms: int
    origin_monotonic_ns: int
    clock_id: str

    @classmethod
    def start(cls, *, origin_at_ms=None, origin_monotonic_ns=None):
        if origin_monotonic_ns is not None and origin_at_ms is None:
            raise ValueError('A captured monotonic origin requires its epoch anchor')
        monotonic_ns = time.monotonic_ns() if origin_monotonic_ns is None else int(origin_monotonic_ns)
        epoch_ms = int(time.time() * 1000) if origin_at_ms is None else int(origin_at_ms)
        return cls(epoch_ms, monotonic_ns, uuid.uuid4().hex)

    def now_ms(self) -> int:
        return int(
            _rust_bridge.call(
                'clock_now_ms',
                {
                    'origin_at_ms': self.origin_at_ms,
                    'origin_monotonic_ns': self.origin_monotonic_ns,
                    'now_monotonic_ns': time.monotonic_ns(),
                },
            )
        )

    def at_monotonic(self, monotonic_seconds: float) -> int:
        return int(
            _rust_bridge.call(
                'clock_at_monotonic_ms',
                {
                    'origin_at_ms': self.origin_at_ms,
                    'origin_monotonic_ns': self.origin_monotonic_ns,
                    'monotonic_seconds': float(monotonic_seconds),
                },
            )
        )


def task_execution_time_ms(task) -> int:
    clock = (task or {}).get('_executionClock')
    return clock.now_ms() if isinstance(clock, ExecutionClock) else int(time.time() * 1000)


def stamp_execution_clock(task, event) -> None:
    """Capture a local producer once; never re-stamp a relayed child frame."""
    clock = task.get('_executionClock')
    if not isinstance(clock, ExecutionClock):
        return
    stamps = _rust_bridge.call(
        'clock_stamp_event',
        {
            'origin_at_ms': clock.origin_at_ms,
            'origin_monotonic_ns': clock.origin_monotonic_ns,
            'clock_id': clock.clock_id,
            'now_monotonic_ns': time.monotonic_ns(),
            'task_id': task.get('id'),
            'task_attempt_id': task.get('_attemptId'),
            'event_task_id': event.get('taskId'),
            'event_attempt_id': event.get('attemptId'),
            'event_type': event.get('type'),
            'has_execution_at_ms': 'executionAtMs' in event,
        },
        sanitize=True,
        nonjson_as_null=True,
    )
    if isinstance(stamps, dict):
        event.update(stamps)
