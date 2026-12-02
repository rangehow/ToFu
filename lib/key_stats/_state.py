"""lib/key_stats/_state.py — Thin thread/lock/storage shell delegating state logic to Rust."""

import atexit
import os
import sys as _sys
import threading
from contextvars import ContextVar
from datetime import date
from typing import Callable

from lib.config_dir import config_path
from lib.error_envelope import _rust_bridge as _bridge
from lib.json_store import JsonStoreReadError, locked_path, read_json, write_json_atomic
from lib.log import get_logger

logger = get_logger(__name__)
_bridge.register_error_type('JsonStoreReadError', lambda _r, msg: JsonStoreReadError(msg))

MIN_ATTEMPTS = 5
MIN_SUCCESS_RATE = 0.5
KEY_STATS_FLUSH_INTERVAL_SECONDS = 2.0
_TELEMETRY_FIELDS = frozenset((
    'success', 'failure', 'credential_failures', 'rate_limited',
    'gateway_errors', 'consecutive_429', 'last_error', 'last_credential_error',
))

_STATS_PATH = config_path('key_stats.json')
_lock = threading.Lock()
_cache = {'day': '', 'stats': {}, 'overrides': {}, 'loaded': False}
_FINGERPRINT_UNKNOWN = object()
_disk_fingerprint = _FINGERPRINT_UNKNOWN
_cache_path: str | None = None
_pending_mutations: list = []
_inflight_path: str | None = None
_inflight_batch: list = []
_inflight_base = None
_persist_lock = threading.Lock()
_flusher: threading.Thread | None = None
_flusher_stop = threading.Event()
_last_resort_logged: set[tuple[str, str]] = set()
_SELECTION_CREDENTIALS: ContextVar[Callable[[str], list] | None] = ContextVar(
    'key_admission_credentials', default=None)


def _pkg():
    return _sys.modules.get('lib.key_stats')


def _stats_path() -> str:
    pkg = _pkg()
    return getattr(pkg, '_STATS_PATH', _STATS_PATH) if pkg is not None else _STATS_PATH


def _today() -> str:
    return date.today().isoformat()


def _current_day() -> str:
    pkg = _pkg()
    return pkg._today() if pkg is not None else _today()


def _pair_key(provider_id: str, key_name: str) -> str:
    return str(_bridge.call('ks_pair_key', {'provider_id': provider_id or '', 'key_name': key_name or ''}))


def _telemetry_path(path: str) -> str:
    return str(_bridge.call('ks_telemetry_path', {'path': path}))


def _new_entry() -> dict:
    return _bridge.call('ks_new_entry', {})


def _list_siblings(provider_id: str) -> list:
    namespace = provider_id or 'default'
    try:
        credentials = _SELECTION_CREDENTIALS.get()
        if credentials is None:
            from lib.llm_dispatch.factory import get_dispatcher
            credentials = get_dispatcher().slots.key_stats_key_names
        names = credentials(namespace)
    except Exception as e:
        logger.debug('[KeyStats] siblings lookup failed (non-fatal): %s', e)
        return []
    return [_pair_key(namespace, name) for name in names]


def _namespace_fold_map() -> dict:
    try:
        from lib import _load_server_config
        from lib.llm_dispatch.provider_face import account_namespace_map
        return account_namespace_map((_load_server_config() or {}).get('providers') or [])
    except Exception as e:
        logger.debug('[KeyStats] namespace fold map unavailable (non-fatal): %s', e)
        return {}


def _log_fold_result(folded: bool, warnings: list, mapping: dict) -> None:
    for pk in warnings:
        logger.warning('[KeyStats] namespace fold: unrecognised key name in %s — kept as-is', pk)
    if folded:
        logger.info('[KeyStats] folded absorbed face namespace(s) into account namespace: %s', mapping)


def _file_fingerprint(path: str):
    try:
        st = os.stat(path)
        return (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns)
    except FileNotFoundError as error:
        logger.debug('[KeyStats] stats file is not present yet: %s (%s)', path, error)
        return ('missing',)
    except OSError as error:
        logger.debug('[KeyStats] could not fingerprint %s: %s', path, error)
        return _FINGERPRINT_UNKNOWN


def _store_fingerprint(path: str):
    decisions, telemetry = _file_fingerprint(path), _file_fingerprint(_telemetry_path(path))
    if decisions is _FINGERPRINT_UNKNOWN or telemetry is _FINGERPRINT_UNKNOWN:
        return _FINGERPRINT_UNKNOWN
    return decisions, telemetry


def _observe_store() -> tuple[str, object]:
    path = _stats_path()
    return path, _store_fingerprint(path)


def _read_file_fp(path: str, *, strict: bool):
    try:
        with open(path, 'rb') as handle:
            st = os.fstat(handle.fileno())
            payload = handle.read()
    except FileNotFoundError:
        return None, ('missing',)
    except OSError as error:
        if strict:
            raise JsonStoreReadError(f'failed to read key stats store {path}') from error
        logger.debug('[KeyStats] telemetry document unreadable: %s', error)
        return None, _FINGERPRINT_UNKNOWN
    fp = (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns)
    try:
        return payload.decode('utf-8'), fp
    except UnicodeDecodeError as error:
        if strict:
            raise JsonStoreReadError(f'invalid JSON in key stats store {path}') from error
        logger.debug('[KeyStats] ignoring a torn telemetry document: %s', error)
        return None, fp


def _apply_document_unlocked(document: dict) -> None:
    previous_day = _cache.get('day')
    _cache.update(day=document['day'], stats=document['stats'], overrides=document['overrides'], loaded=True)
    if previous_day and previous_day != document['day']:
        _last_resort_logged.clear()


def _roll_cache_day_unlocked(today: str) -> None:
    if _cache['day'] == today:
        return
    logger.info('[KeyStats] Day rollover (in-memory) %s -> %s (preserving %d manual override(s))',
                _cache['day'], today, len(_cache.get('overrides') or {}))
    _cache['day'] = today
    _cache['stats'] = _bridge.call('ks_carried_billing_stops', {'stats': _cache.get('stats') or {}})
    _last_resort_logged.clear()


def _tail_batch_unlocked(path: str, day: str) -> dict:
    tail = _pending_mutations[-1] if _pending_mutations else None
    if isinstance(tail, dict) and tail.get('kind') == 'telemetry' and tail.get('path') == path and tail.get('day') == day:
        return tail
    tail = {'kind': 'telemetry', 'path': path, 'day': day, 'by_key': {}}
    _pending_mutations.append(tail)
    return tail


def _requeue_failed_unlocked(path: str, batch: list) -> None:
    _pending_mutations[:] = _bridge.call('ks_requeue_failed', {
        'path': path, 'batch': batch, 'pending': _pending_mutations})


def _claim_flusher_unlocked() -> threading.Thread | None:
    global _flusher
    if _flusher is not None:
        return None
    _flusher = threading.Thread(target=_flush_loop, name='tofu-key-stats-flush', daemon=True)
    return _flusher


def _start_flusher(thread: threading.Thread | None) -> None:
    global _flusher
    if thread is None:
        return
    try:
        thread.start()
    except RuntimeError as error:
        with _lock:
            if _flusher is thread:
                _flusher = None
        logger.warning('[KeyStats] Could not start the flush worker: %s — mutations stay pending until the next flush', error)


def _flush_loop() -> None:
    global _flusher
    me, retired = threading.current_thread(), False
    try:
        while not retired:
            stopping = _flusher_stop.wait(KEY_STATS_FLUSH_INTERVAL_SECONDS)
            try:
                flush_key_stats()
            except Exception:
                logger.exception('[KeyStats] Flush failed; mutations stay pending for the next attempt')
            with _lock:
                if stopping or not _pending_mutations:
                    if _flusher is me:
                        _flusher = None
                    retired = True
    finally:
        if not retired:
            with _lock:
                if _flusher is me:
                    _flusher = None


def _commit_batch(path: str, batch: list, today: str):
    global _inflight_base
    fold_map = _namespace_fold_map()
    with locked_path(path):
        raw = read_json(path, default=None, strict=True)
        base = _store_fingerprint(path)
        with _lock:
            _inflight_base = base
        tel_text, _ = _read_file_fp(_telemetry_path(path), strict=False)
        res = _bridge.call('ks_commit_batch', {
            'raw': raw, 'telemetry_text': tel_text, 'batch': batch, 'today': today, 'fold_map': fold_map})
        if res.get('telemetry_error'):
            logger.debug('[KeyStats] ignoring a torn telemetry document: %s', res['telemetry_error'])
        _log_fold_result(bool(res['folded']), res['fold_warnings'], fold_map)
        if res['write_kind'] == 'decision':
            write_json_atomic(path, res['write_payload'], allow_nan=False)
        else:
            write_json_atomic(_telemetry_path(path), res['write_payload'], fsync=False, allow_nan=False)
        fingerprint = _store_fingerprint(path)
    return res['document'], fingerprint


def _persist_path_locked(path: str) -> bool:
    global _inflight_path, _inflight_batch, _inflight_base, _disk_fingerprint, _cache_path
    with _lock:
        batch = [item for item in _pending_mutations if item['path'] == path]
        if not batch:
            return True
        _pending_mutations[:] = [item for item in _pending_mutations if item['path'] != path]
        _inflight_path, _inflight_batch, _inflight_base = path, batch, None
        today = _current_day()
    try:
        document, fingerprint = _commit_batch(path, batch, today)
    except (OSError, ValueError, JsonStoreReadError) as error:
        with _lock:
            _inflight_path, _inflight_batch, _inflight_base = None, [], None
            _requeue_failed_unlocked(path, batch)
        logger.warning('[KeyStats] Failed to update %s: %s — keeping %d pending mutation(s) in memory without overwriting disk',
                       path, error, len(batch))
        return False
    except BaseException:
        with _lock:
            _inflight_path, _inflight_batch, _inflight_base = None, [], None
            _requeue_failed_unlocked(path, batch)
        raise
    with _lock:
        _inflight_path, _inflight_batch, _inflight_base = None, [], None
        if path == _stats_path():
            if any(item['path'] == path for item in _pending_mutations):
                document = _bridge.call('ks_replay_pending', {
                    'path': path, 'document': document, 'items': _pending_mutations})
            _apply_document_unlocked(document)
            _cache_path, _disk_fingerprint = path, fingerprint
    return True


def flush_key_stats(timeout: float | None = None) -> bool:
    if not _persist_lock.acquire(timeout=-1 if timeout is None else max(0.0, timeout)):
        return False
    try:
        with _lock:
            paths = list(dict.fromkeys(item['path'] for item in _pending_mutations))
        committed = True
        for path in paths:
            committed = _persist_path_locked(path) and committed
        return committed
    finally:
        _persist_lock.release()


def shutdown_key_stats() -> bool:
    with _lock:
        thread = _flusher
    _flusher_stop.set()
    try:
        if thread is not None and thread is not threading.current_thread():
            try:
                thread.join()
            except RuntimeError:
                logger.debug('[KeyStats] flush worker not started at shutdown')
        return flush_key_stats()
    finally:
        _flusher_stop.clear()


def _record_telemetry(pk: str, delta: dict):
    today, path = _current_day(), _stats_path()
    with _lock:
        cache_loaded = bool(_cache['loaded'] and _cache_path == path)
        if cache_loaded:
            _roll_cache_day_unlocked(today)
        tail = _tail_batch_unlocked(path, today)
        res = _bridge.call('ks_record_telemetry', {
            'cache_loaded': cache_loaded, 'entry': _cache['stats'].get(pk) if cache_loaded else None,
            'tail_delta': tail['by_key'].get(pk), 'delta': delta})
        if cache_loaded:
            _cache['stats'][pk] = res['entry']
        tail['by_key'][pk] = res['merged_delta']
        receipt = res.get('probed_stop_receipt')
        worker = _claim_flusher_unlocked()
    _start_flusher(worker)
    return receipt


def _commit_decision(decision: dict, *, day_scoped: bool) -> bool:
    today, path = _current_day(), _stats_path()
    item = {'kind': 'decision', 'path': path, 'day': today, 'day_scoped': day_scoped, **decision}
    pk = item['pk']
    with _persist_lock:
        with _lock:
            if _cache['loaded'] and _cache_path == path:
                _roll_cache_day_unlocked(today)
                res = _bridge.call('ks_apply_decision', {
                    'item': item,
                    'stats': {pk: _cache['stats'][pk]} if pk in _cache['stats'] else {},
                    'overrides': {pk: _cache['overrides'][pk]} if pk in _cache['overrides'] else {},
                })
                if pk in res['stats']:
                    _cache['stats'][pk] = res['stats'][pk]
                if pk in res['overrides']:
                    _cache['overrides'][pk] = res['overrides'][pk]
                else:
                    _cache['overrides'].pop(pk, None)
            _pending_mutations.append(item)
        committed = _persist_path_locked(path)
    if not committed:
        with _lock:
            worker = _claim_flusher_unlocked()
        _start_flusher(worker)
    return committed


def _load_unlocked():
    global _disk_fingerprint, _cache_path
    today, stats_path = _current_day(), _stats_path()
    try:
        raw_text, raw_fp = _read_file_fp(stats_path, strict=True)
        if (raw_text is None and _cache['loaded'] and _cache_path == stats_path
                and _disk_fingerprint not in (None, _FINGERPRINT_UNKNOWN)
                and _disk_fingerprint[0] != ('missing',)):
            _disk_fingerprint = _store_fingerprint(stats_path)
            return
        tel_text, tel_fp = _read_file_fp(_telemetry_path(stats_path), strict=False)
        fingerprint = _FINGERPRINT_UNKNOWN if tel_fp is _FINGERPRINT_UNKNOWN else (raw_fp, tel_fp)
        items = (_inflight_batch + _pending_mutations
                 if _inflight_base in (None, fingerprint) and _inflight_path == stats_path
                 else _pending_mutations)
        fold_map = _namespace_fold_map()
        res = _bridge.call('ks_load_document', {
            'path': stats_path, 'today': today, 'raw_text': raw_text,
            'telemetry_text': tel_text, 'fold_map': fold_map, 'pending': items})
    except JsonStoreReadError as error:
        logger.warning('[KeyStats] Failed to read %s: %s — serving the last loaded state and pending mutations without changing the file',
                       stats_path, error)
        if not (_cache['loaded'] and _cache_path == stats_path):
            items = _inflight_batch + _pending_mutations if _inflight_path == stats_path else _pending_mutations
            doc = _bridge.call('ks_replay_pending', {
                'path': stats_path, 'items': items,
                'document': {'day': today, 'stats': {}, 'overrides': {}, 'generation': 0}})
            _apply_document_unlocked(doc)
            _cache_path = stats_path
        _disk_fingerprint = _store_fingerprint(stats_path)
        return
    if res.get('telemetry_error'):
        logger.debug('[KeyStats] ignoring a torn telemetry document: %s', res['telemetry_error'])
    stored_day, document = res['stored_day'], res['document']
    if stored_day and stored_day != today:
        logger.info('[KeyStats] Day rollover %s -> %s — resetting stats (preserving %d manual override(s))',
                    stored_day, today, len(document['overrides']))
    _log_fold_result(bool(res['folded']), res['fold_warnings'], fold_map)
    _apply_document_unlocked(document)
    _cache_path, _disk_fingerprint = stats_path, fingerprint
    if stored_day != today or res['folded']:
        _tail_batch_unlocked(stats_path, today)


def _ensure_fresh_unlocked(observed: tuple[str, object] | None = None):
    stats_path = _stats_path()
    if not _cache['loaded'] or _cache_path != stats_path:
        _load_unlocked()
        return
    today = _current_day()
    if _cache['day'] != today:
        _roll_cache_day_unlocked(today)
        _tail_batch_unlocked(stats_path, today)
        return
    if _inflight_path == stats_path:
        return
    fingerprint = observed[1] if observed is not None and observed[0] == stats_path else _store_fingerprint(stats_path)
    if _disk_fingerprint is _FINGERPRINT_UNKNOWN or fingerprint != _disk_fingerprint:
        _load_unlocked()


def _after_fork_in_child() -> None:
    global _flusher, _inflight_path, _inflight_batch, _inflight_base
    _lock._at_fork_reinit()
    _persist_lock._at_fork_reinit()
    _pending_mutations.clear()
    _flusher = None
    _inflight_path, _inflight_batch, _inflight_base = None, [], None
    _cache['loaded'] = False


if hasattr(os, 'register_at_fork'):
    os.register_at_fork(after_in_child=_after_fork_in_child)
atexit.register(shutdown_key_stats)
