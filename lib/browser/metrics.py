"""Request-local, content-free browser timings; no persistent metric registry (Rust-backed)."""
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
import threading

from . import _rust_bridge

_current = ContextVar('browser_timings', default=None)


@dataclass
class BrowserTimings:
    samples: list = field(default_factory=list)
    dropped: int = 0
    _lock: object = field(default_factory=threading.Lock, repr=False)

    def record(self, *, queue_ms, total_ms, execution_ms=None, failed=False, phase='other'):
        row = _rust_bridge.call('metrics_normalize_sample', {
            'queue_ms': float(queue_ms),
            'total_ms': float(total_ms),
            'execution_ms': None if execution_ms is None else float(execution_ms),
            'failed': bool(failed),
            'phase': str(phase or 'other'),
        })
        with self._lock:
            if len(self.samples) >= 128:
                self.dropped += 1
                return
            self.samples.append(row)

    def summary(self):
        with self._lock:
            rows = list(self.samples)
            dropped = self.dropped
        return _rust_bridge.call('metrics_summarize_timings', {
            'samples': rows, 'dropped': int(dropped),
        })


@contextmanager
def measure_browser(collector=None):
    collector = collector or _current.get() or BrowserTimings()
    token = _current.set(collector)
    try:
        yield collector
    finally:
        _current.reset(token)
