"""lib/logging_pkg/log_aggregates.py — error.log fingerprint aggregation layer.

Thin Python facade over the pure-Rust ``logging_pkg.aggregates_*`` engine
(normalization, traceback signatures, SHA-1 fingerprinting, bounded aggregate
store, batch sanitization, offline file replay, ISO projection, and backoff).
"""

from __future__ import annotations

import itertools
import logging
import os
import sys
import threading
import time

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_STORE_CAP = 20000
_TEMPLATE_MAX = 200
_SAMPLE_MAX = 2000
_TTL_SWEEP_INTERVAL_SEC = 3600
_FLUSH_BACKOFF_MAX_SEC = 300.0
_STORE_IDS = itertools.count(1)
_SORTS = {
    'count': 'count DESC, last_seen DESC',
    'last_seen': 'last_seen DESC',
    'level': 'level ASC, count DESC',
}


def enabled() -> bool:
    return os.environ.get('TOFU_LOG_AGGREGATES', '1').strip().lower() not in ('0', 'false', 'no', 'off')


def _flush_interval_sec() -> float:
    try:
        return max(1.0, float(os.environ.get('TOFU_LOG_AGG_FLUSH_SEC', '15')))
    except ValueError as e:
        logger.debug('[LogAgg] bad TOFU_LOG_AGG_FLUSH_SEC, defaulting 15s: %s', e)
        return 15.0


def _ttl_days() -> int:
    try:
        return max(1, int(os.environ.get('TOFU_LOG_AGG_TTL_DAYS', '30')))
    except ValueError as e:
        logger.debug('[LogAgg] bad TOFU_LOG_AGG_TTL_DAYS, defaulting 30: %s', e)
        return 30


def _normalize_template(first_line: str) -> str:
    return str(_rust_call('logging_pkg.aggregates_normalize_template', {'first_line': first_line}))


def _exc_signature(text: str) -> str:
    return str(_rust_call('logging_pkg.aggregates_exc_signature', {'text': text}))


_DEFAULT_EXC_SIGNATURE = _exc_signature


def fingerprint_text(level: str, logger_name: str, full_text: str):
    payload = {'level': level, 'logger_name': logger_name, 'full_text': full_text}
    if _exc_signature is not _DEFAULT_EXC_SIGNATURE:
        payload['exc_sig_override'] = _exc_signature(full_text)
    res = _rust_call('logging_pkg.aggregates_fingerprint', payload)
    return res['fingerprint'], res['template']


class AggregateStore:
    """Bounded thread-safe fingerprint count table backed by Rust LoggingState."""

    OVERFLOW_FP = 'overflow'

    def __init__(self, cap: int = _STORE_CAP):
        self._cap = cap
        self._store_id = next(_STORE_IDS)

    def add(self, fp: str, *, level: str, logger_name: str,
            template: str, sample: str, ts_ms: int, occurrences: int = 1) -> bool:
        return bool(_rust_call('logging_pkg.aggregates_store_add', {
            'store_id': self._store_id, 'cap': self._cap, 'fp': fp,
            'level': level, 'logger_name': logger_name, 'template': template,
            'sample': sample, 'ts_ms': int(ts_ms), 'occurrences': int(occurrences or 1),
        }))

    def snapshot(self) -> list:
        return _rust_call('logging_pkg.aggregates_store_snapshot', {'store_id': self._store_id})

    def requeue(self, rows: list) -> None:
        if rows:
            _rust_call('logging_pkg.aggregates_store_requeue', {
                'store_id': self._store_id, 'cap': self._cap, 'rows': rows,
            }, sanitize=True)

    def __len__(self):
        return int(_rust_call('logging_pkg.aggregates_store_len', {'store_id': self._store_id}))


_default_store = AggregateStore()


def get_default_store() -> AggregateStore:
    return _default_store


class FingerprintHandler(logging.Handler):
    """logging.Handler attached on QueueListener thread; never raises."""

    def __init__(self, store: AggregateStore):
        super().__init__(level=logging.WARNING)
        self.store = store

    def emit(self, record: logging.LogRecord) -> None:
        try:
            from lib.logging_pkg.log_record_values import text_value

            text = record.getMessage()
            if record.exc_info:
                text = '%s\n%s' % (text, logging.Formatter().formatException(record.exc_info))
            text = text_value(text, max_chars=_SAMPLE_MAX)
            fp = str(getattr(record, 'tofu_fingerprint', '') or '')
            template = str(getattr(record, 'tofu_template', '') or '')
            if not fp or not template:
                fp, template = fingerprint_text(record.levelname, record.name, text)
            became_nonempty = self.store.add(
                fp, level=record.levelname, logger_name=record.name,
                template=template, sample=text, ts_ms=int(record.created * 1000),
                occurrences=max(1, int(getattr(record, 'tofu_occurrence_delta', 1) or 1)))
            if self.store is _default_store and became_nonempty:
                _wake_flusher()
        except Exception:
            self.handleError(record)


_last_sweep_at = 0.0
_last_fail_log_at = 0.0


def _storage(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


def _sanitize_storage_row(row: dict) -> dict:
    return _rust_call('logging_pkg.aggregates_sanitize_row', {'row': row}, sanitize=True)


def flush_once(store: AggregateStore = None, now_ms: int = None) -> dict:
    global _last_sweep_at, _last_fail_log_at
    store = store if store is not None else _default_store
    now_ms = now_ms if now_ms is not None else int(time.time() * 1000)
    rows = store.snapshot()
    swept = flushed = 0
    now_mono = time.monotonic()
    did_sweep = now_mono - _last_sweep_at >= _TTL_SWEEP_INTERVAL_SEC
    try:
        chunks = _rust_call('logging_pkg.aggregates_sanitize_chunks',
                            {'rows': rows, 'chunk_size': 500}, sanitize=True) if rows else []
        for chunk in chunks:
            result = _storage(write=True).command(
                'log_aggregate.flush', {'rows': chunk}, None, priority='event')
            flushed += int(result.get('flushed') or 0)
        if did_sweep:
            result = _storage(write=True).command(
                'log_aggregate.flush',
                {'rows': [], 'cutoff_ms': now_ms - _ttl_days() * 86400_000},
                None, priority='maintenance')
            swept += int(result.get('swept') or 0)
            _last_sweep_at = now_mono
        return {'ok': True, 'flushed': flushed, 'swept': swept}
    except Exception as e:
        store.requeue(rows[flushed:])
        code = getattr(e, 'code', type(e).__name__)
        retryable = bool(getattr(e, 'retryable', False))
        message = str(getattr(e, 'message', '') or str(e) or type(e).__name__)[:200]
        logger.debug('[LogAgg] Sidecar flush failed (fail-open, rows requeued): code=%s retryable=%s detail=%s',
                     code, retryable, message)
        if time.monotonic() - _last_fail_log_at >= 600:
            _last_fail_log_at = time.monotonic()
            logger.warning('[LogAgg] aggregate flush failing (counts retained in memory, text logs unaffected): code=%s retryable=%s detail=%s',
                           code, retryable, message)
        return {'ok': False, 'flushed': flushed, 'swept': 0}


_flusher_thread = None
_flusher_stop = threading.Event()
_flusher_wake = threading.Event()
_flusher_lock = threading.Lock()


def _next_flush_delay(current: float, result: dict | None) -> float:
    return float(_rust_call('logging_pkg.aggregates_next_flush_delay', {
        'current': float(current), 'base': _flush_interval_sec(),
        'ok': isinstance(result, dict) and result.get('ok') is True,
    }))


def _idle_flush_delay(*, now: float | None = None) -> float:
    return float(_rust_call('logging_pkg.aggregates_idle_flush_delay', {
        'now': time.monotonic() if now is None else float(now),
        'last_sweep_at': float(_last_sweep_at), 'base': _flush_interval_sec(),
    }))


def _wake_flusher() -> None:
    _flusher_wake.set()


def _flusher_loop() -> None:
    base = retry_delay = _flush_interval_sec()
    data_due_at = retry_due_at = None
    while not _flusher_stop.is_set():
        _flusher_wake.clear()
        now = time.monotonic()
        if retry_due_at is not None:
            deadline = retry_due_at
        elif len(_default_store):
            data_due_at = now + base if data_due_at is None else data_due_at
            deadline = data_due_at
        else:
            data_due_at = None
            deadline = now + _idle_flush_delay(now=now)
        _flusher_wake.wait(max(0.0, deadline - time.monotonic()))
        if _flusher_stop.is_set():
            break
        if time.monotonic() < deadline:
            continue
        result = flush_once()
        now = time.monotonic()
        if isinstance(result, dict) and result.get('ok') is True:
            retry_delay, retry_due_at = base, None
            data_due_at = now + base if len(_default_store) else None
        else:
            retry_delay = _next_flush_delay(retry_delay, result)
            retry_due_at, data_due_at = now + retry_delay, None


def start_flusher() -> bool:
    global _flusher_thread
    with _flusher_lock:
        if _flusher_thread is not None and _flusher_thread.is_alive():
            return False
        _flusher_stop.clear()
        _flusher_wake.clear()
        t = threading.Thread(target=_flusher_loop, name='tofu-log-agg', daemon=True)
        _flusher_thread = t
        try:
            t.start()
        except Exception:
            if _flusher_thread is t:
                _flusher_thread = None
            raise
    logger.info('[LogAgg] flusher started (interval=%.0fs, ttl=%dd)', _flush_interval_sec(), _ttl_days())
    return True


def stop_flusher(final_flush: bool = True, timeout: float = 5.0) -> bool:
    global _flusher_thread
    with _flusher_lock:
        t = _flusher_thread
    if t is None:
        return True
    _flusher_stop.set()
    _flusher_wake.set()
    try:
        wait_seconds = max(0.0, float(timeout))
    except (TypeError, ValueError, OverflowError) as exc:
        logger.debug('[LogAgg] invalid stop timeout; using 5.0: %s', exc)
        wait_seconds = 5.0
    if t is not threading.current_thread():
        t.join(timeout=wait_seconds)
    if t.is_alive():
        return False
    with _flusher_lock:
        if _flusher_thread is t:
            _flusher_thread = None
    if final_flush:
        try:
            flush_once()
        except Exception as e:
            logger.debug('[LogAgg] final flush failed: %s', e)
    return True


def query_aggregates(*, level: str = '', sort: str = 'count', limit: int = 100, q: str = '') -> dict:
    result = _storage().query('log_aggregate.query', {
        'level': level, 'sort': sort if sort in _SORTS else 'count',
        'limit': max(1, min(500, int(limit))), 'q': q,
    })
    return _rust_call('logging_pkg.aggregates_project_query', {
        'items': result.get('items') or [],
        'total_rows': int(result.get('total_rows') or 0),
        'total_events': int(result.get('total_events') or 0),
    }, sanitize=True)


def replay_log_lines(lines):
    return [tuple(r) for r in _rust_call('logging_pkg.aggregates_replay_lines', {'lines': list(lines)})]


def replay_log_file(path: str, store: AggregateStore = None) -> dict:
    s = replay_log_files([path], store=store)
    return {
        'path': path, 'total_lines': s['total_lines'], 'total_records': s['total_records'],
        'unique_fingerprints': s['unique_fingerprints'], 'store': s['store'],
    }


def replay_log_files(paths, store: AggregateStore = None) -> dict:
    store = store if store is not None else AggregateStore()
    res = _rust_call('logging_pkg.aggregates_replay_into_store', {
        'store_id': store._store_id, 'cap': store._cap,
        'paths': [os.fspath(p) for p in paths],
    })
    return {
        'paths': list(paths), 'total_lines': int(res['total_lines']),
        'total_records': int(res['total_records']),
        'unique_fingerprints': int(res['unique_fingerprints']), 'store': store,
    }


def _main(argv) -> int:
    import argparse
    ap = argparse.ArgumentParser(prog='python -m lib.logging_pkg.log_aggregates')
    ap.add_argument('paths', nargs='+')
    ap.add_argument('--top', type=int, default=15)
    ap.add_argument('--apply', action='store_true')
    args = ap.parse_args(argv)
    summary = replay_log_files(args.paths)
    store = summary['store']
    rows = store.snapshot()
    sys.stdout.write(_rust_call('logging_pkg.aggregates_format_cli', {
        'paths': [str(p) for p in summary['paths']], 'total_lines': summary['total_lines'],
        'total_records': summary['total_records'],
        'unique_fingerprints': summary['unique_fingerprints'], 'rows': rows, 'top': args.top,
    }, sanitize=True))
    if args.apply:
        store.requeue(rows)
        print('\nflush: %s' % flush_once(store=store))
    return 0


if __name__ == '__main__':
    sys.exit(_main(sys.argv[1:]))
