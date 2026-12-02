"""Adaptive duplicate coalescing for production WARNING+ log records.

Window state, checkpoint admission, eviction, carry-over, drain planning, and
next-deadline calculation run in the pure-Rust ``logging_pkg.rate_limit_*`` engine.
"""

from __future__ import annotations

import copy
from dataclasses import dataclass
import itertools
import logging
import os
import threading
import time

from lib.logging_pkg.log_record_values import text_value
from lib.runtime._rust_bridge import call as _rust_call

_FILTER_IDS = itertools.count(1)


@dataclass
class _Window:
    latest_record: logging.LogRecord | None = None


def coalescing_enabled() -> bool:
    return os.environ.get('TOFU_LOG_COALESCE', '1').strip().lower() not in (
        '0', 'false', 'no', 'off')


class DuplicateCoalescingFilter(logging.Filter):
    """Suppress duplicate WARNING/ERROR floods without losing event counts."""

    def __init__(self, *, burst: int | None = None, window_seconds: float | None = None,
                 heartbeat_seconds: float | None = None, state_cap: int = 20_000,
                 clock=None):
        super().__init__()
        self._filter_id = next(_FILTER_IDS)
        self._burst = burst
        self._window_seconds = window_seconds
        self._heartbeat_seconds = heartbeat_seconds
        self._state_cap = max(128, min(100_000, int(state_cap)))
        self._clock = clock or time.monotonic
        self._lock = threading.Lock()
        self._windows: dict[str, _Window] = {}
        self._pending_sink = None
        self._flush_lifecycle_lock = threading.Lock()
        self._flush_stop = threading.Event()
        self._flush_wake = threading.Event()
        self._flush_enabled = False
        self._flush_armed_once = False
        self._flush_thread: threading.Thread | None = None

    def _settings(self) -> tuple[int, float, float]:
        res = _rust_call('logging_pkg.rate_limit_settings', {
            'burst': int(self._burst) if self._burst is not None else None,
            'window_seconds': float(self._window_seconds) if self._window_seconds is not None else None,
            'heartbeat_seconds': float(self._heartbeat_seconds) if self._heartbeat_seconds is not None else None,
            'env_burst': os.environ.get('TOFU_LOG_COALESCE_BURST', ''),
            'env_window': os.environ.get('TOFU_LOG_COALESCE_WINDOW_SEC', ''),
            'env_heartbeat': os.environ.get('TOFU_LOG_COALESCE_HEARTBEAT_SEC', ''),
        })
        return int(res['burst']), float(res['window']), float(res['heartbeat'])

    @staticmethod
    def _full_text(record: logging.LogRecord) -> str:
        try:
            text = record.getMessage()
        except Exception:
            return text_value(record.msg, max_chars=16_384)
        if record.exc_info:
            try:
                text = '%s\n%s' % (text, logging.Formatter().formatException(record.exc_info))
            except Exception:
                pass
        return text_value(text, max_chars=16_384)

    @staticmethod
    def _fingerprint(record: logging.LogRecord, text: str) -> tuple[str, str]:
        try:
            from lib.logging_pkg.log_aggregates import fingerprint_text
            return fingerprint_text(record.levelname, record.name, text)
        except Exception:
            import hashlib
            raw = '%s|%s|%s' % (record.levelname, record.name, text[:512])
            return hashlib.sha1(raw.encode('utf-8', 'replace')).hexdigest()[:16], text.split('\n', 1)[0][:200]

    @staticmethod
    def _stamp(record: logging.LogRecord, *, fingerprint: str, template: str,
               delta: int = 1, window_count: int = 1, note: str | None = None) -> None:
        record.tofu_fingerprint = fingerprint
        record.tofu_template = template
        record.tofu_occurrence_delta = max(1, int(delta))
        record.tofu_window_count = max(1, int(window_count))
        if note is not None:
            record.tofu_coalesce_note = note
        elif delta > 1:
            record.tofu_coalesce_note = '[coalesced %d identical occurrences; window_total=%d] ' % (delta, window_count)
        else:
            record.tofu_coalesce_note = ''

    @staticmethod
    def _snapshot(record: logging.LogRecord, text: str) -> logging.LogRecord:
        snapshot = copy.copy(record)
        snapshot.msg, snapshot.args = text, ()
        snapshot.exc_info = snapshot.exc_text = snapshot.stack_info = None
        snapshot.__dict__.pop('message', None)
        event_fields = getattr(snapshot, 'tofu_event_fields', None)
        if event_fields:
            try:
                from lib.logging_pkg.log_record_values import sanitize_value
                snapshot.tofu_event_fields = sanitize_value(event_fields, max_items=30, max_string_chars=600)
            except Exception:
                snapshot.tofu_event_fields = {}
        return snapshot

    def drain_pending(self, *, force: bool = False, now: float | None = None) -> list[logging.LogRecord]:
        current = self._clock() if now is None else float(now)
        _burst, window_seconds, heartbeat_seconds = self._settings()
        pending: list[logging.LogRecord] = []
        with self._lock:
            snapshot_fps = [fp for fp, st in self._windows.items() if st.latest_record is not None]
            res = _rust_call('logging_pkg.rate_limit_drain', {
                'filter_id': self._filter_id, 'force': bool(force), 'now': current,
                'window_seconds': window_seconds, 'heartbeat_seconds': heartbeat_seconds,
                'snapshot_fps': snapshot_fps,
            })
            for item in res['due']:
                fp = item['fingerprint']
                st = self._windows.get(fp)
                if st is not None and st.latest_record is not None:
                    record = copy.copy(st.latest_record)
                    self._stamp(record, fingerprint=fp,
                                template=str(getattr(record, 'tofu_template', '') or ''),
                                delta=int(item['delta']), window_count=int(item['window_count']),
                                note=str(item['note']))
                    pending.append(record)
            for fp in res['expired']:
                self._windows.pop(fp, None)
        return pending

    def _deliver_pending(self, records: list[logging.LogRecord]) -> None:
        sink = self._pending_sink
        if sink is None:
            return
        for record in records:
            try:
                sink(record)
            except Exception:
                continue

    def _next_pending_delay(self) -> float | None:
        current = self._clock()
        _burst, _window, heartbeat = self._settings()
        with self._lock:
            snapshot_fps = [fp for fp, st in self._windows.items() if st.latest_record is not None]
            res = _rust_call('logging_pkg.rate_limit_next_delay', {
                'filter_id': self._filter_id, 'now': current,
                'heartbeat_seconds': heartbeat, 'snapshot_fps': snapshot_fps,
            })
        return float(res['delay']) if res['delay'] is not None else None

    def _detach_if_idle(self, thread: threading.Thread) -> bool:
        with self._flush_lifecycle_lock:
            current = self._clock()
            _burst, _window, heartbeat = self._settings()
            with self._lock:
                snapshot_fps = [fp for fp, st in self._windows.items() if st.latest_record is not None]
                res = _rust_call('logging_pkg.rate_limit_next_delay', {
                    'filter_id': self._filter_id, 'now': current,
                    'heartbeat_seconds': heartbeat, 'snapshot_fps': snapshot_fps,
                })
                if res['delay'] is not None or res['has_pending']:
                    return False
                for st in self._windows.values():
                    st.latest_record = None
            if self._flush_thread is thread:
                self._flush_thread = None
            return True

    def _flush_loop(self) -> None:
        thread = threading.current_thread()
        while not self._flush_stop.is_set():
            self._flush_wake.clear()
            delay = self._next_pending_delay()
            if delay is None:
                if self._detach_if_idle(thread):
                    return
                continue
            self._flush_wake.wait(delay)
            if self._flush_stop.is_set():
                break
            self._deliver_pending(self.drain_pending())
        with self._flush_lifecycle_lock:
            if self._flush_thread is thread:
                self._flush_thread = None

    def _ensure_pending_flush(self) -> bool | None:
        with self._flush_lifecycle_lock:
            if not self._flush_enabled or self._pending_sink is None or self._flush_stop.is_set():
                return None
            thread = self._flush_thread
            if thread is not None and thread.is_alive():
                self._flush_wake.set()
                return True
            thread = threading.Thread(target=self._flush_loop, name='tofu-log-coalesce-flush', daemon=True)
            self._flush_thread = thread
            try:
                thread.start()
            except Exception:
                if self._flush_thread is thread:
                    self._flush_thread = None
                return False
            self._flush_wake.set()
            return True

    def start_pending_flush(self, sink) -> bool:
        with self._flush_lifecycle_lock:
            newly_enabled = not self._flush_enabled
            self._pending_sink = sink
            self._flush_enabled = True
            self._flush_armed_once = True
            self._flush_stop.clear()
        if self._next_pending_delay() is not None and self._ensure_pending_flush() is False:
            self._deliver_pending(self.drain_pending(force=True))
        return newly_enabled

    def stop_pending_flush(self, *, timeout: float = 5.0, final_flush: bool = True) -> bool:
        with self._flush_lifecycle_lock:
            self._flush_enabled = False
            self._flush_stop.set()
            self._flush_wake.set()
            thread = self._flush_thread
        try:
            wait_seconds = max(0.0, float(timeout))
        except (TypeError, ValueError, OverflowError):
            wait_seconds = 5.0
        if thread is not None and thread is not threading.current_thread():
            thread.join(wait_seconds)
        stopped = thread is None or not thread.is_alive()
        if stopped:
            with self._flush_lifecycle_lock:
                if self._flush_thread is thread:
                    self._flush_thread = None
        if final_flush:
            self._deliver_pending(self.drain_pending(force=True))
        if stopped:
            with self._flush_lifecycle_lock:
                self._pending_sink = None
        return stopped

    def filter(self, record: logging.LogRecord) -> bool:
        if record.levelno < logging.WARNING:
            record.tofu_occurrence_delta, record.tofu_window_count, record.tofu_coalesce_note = 1, 1, ''
            return True
        text = self._full_text(record)
        fingerprint, template = self._fingerprint(record, text)
        with self._flush_lifecycle_lock:
            delivery_has_stopped = self._flush_armed_once and not self._flush_enabled
        if (not coalescing_enabled() or record.levelno >= logging.CRITICAL
                or bool(getattr(record, 'tofu_no_coalesce', False)) or delivery_has_stopped):
            self._stamp(record, fingerprint=fingerprint, template=template)
            return True
        burst, window_seconds, heartbeat_seconds = self._settings()
        now = self._clock()
        with self._lock:
            res = _rust_call('logging_pkg.rate_limit_observe', {
                'filter_id': self._filter_id, 'state_cap': self._state_cap,
                'fingerprint': fingerprint, 'now': now, 'burst': burst,
                'window_seconds': window_seconds, 'heartbeat_seconds': heartbeat_seconds,
            })
            for victim in res['evicted']:
                self._windows.pop(victim, None)
            if res['admit']:
                if res['clear_snapshot']:
                    self._windows.setdefault(fingerprint, _Window()).latest_record = None
            else:
                snap = self._snapshot(record, text)
                snap.tofu_fingerprint, snap.tofu_template = fingerprint, template
                self._windows[fingerprint] = _Window(latest_record=snap)
        if not res['admit']:
            if self._ensure_pending_flush() is not False:
                return False
            with self._lock:
                fo = _rust_call('logging_pkg.rate_limit_fail_open', {
                    'filter_id': self._filter_id, 'fingerprint': fingerprint, 'now': now,
                })
                if not fo['emit']:
                    return False
                if fingerprint in self._windows:
                    self._windows[fingerprint].latest_record = None
            self._stamp(record, fingerprint=fingerprint, template=template,
                        delta=int(fo['delta']), window_count=int(fo['window_count']),
                        note=str(fo['note']))
            return True
        self._stamp(record, fingerprint=fingerprint, template=template,
                    delta=int(res['delta']), window_count=int(res['window_count']),
                    note=str(res['note']))
        return True


__all__ = ['DuplicateCoalescingFilter', 'coalescing_enabled']
