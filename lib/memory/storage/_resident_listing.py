"""Resident memory listing: prefetch corpus without a walk on the read path (Rust-backed)."""

from __future__ import annotations

import os
import threading
import time
from collections import deque
import weakref

from lib.log import get_logger
from lib.memory import _rust_bridge as _rb

from . import _dirs
from ._files import ListedMemoryEntry, _list_entries_in_dir, _read_named_listed_entry

logger = get_logger(__name__)
_SNAPSHOT_SUBDIR = os.path.join('cache', 'memory-listing')


def _to_json_entry(e: ListedMemoryEntry) -> dict:
    return {'name': e.name, 'record': e.record,
            'fingerprint': list(e.fingerprint) if e.fingerprint is not None else None,
            'reusable': e.reusable}


def _from_json_entry(raw: dict) -> ListedMemoryEntry:
    fp = raw.get('fingerprint')
    return ListedMemoryEntry(raw['name'], raw['record'], tuple(fp) if fp is not None else None, bool(raw.get('reusable')))


def _walk(directory: str, scope: str, previous=(), *, background=False):
    return tuple(_list_entries_in_dir(
        directory, scope, {e.name: e for e in previous or ()}, overlap=not background))


def _snapshot_path(directory: str, scope: str) -> str:
    stem = _rb.call('storage', {'action': 'snapshot_identity_hex', 'directory': directory, 'scope': scope})
    return os.path.join(_dirs._server_data_dir(), _SNAPSHOT_SUBDIR, stem + '.json')


def _load_persisted(directory: str, scope: str):
    parsed = _rb.call('storage', {
        'action': 'load_persisted_snapshot_file',
        'data_dir': _dirs._server_data_dir(), 'directory': directory, 'scope': scope,
    })
    if parsed is None:
        return None
    return tuple(ListedMemoryEntry(n, rec, None, False) for n, rec in parsed['entries']), float(parsed['walked_at'])


class _RefreshWorker:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._ready = threading.Condition(self._lock)
        self._jobs: deque = deque()
        self._thread: threading.Thread | None = None

    def submit(self, function, *args) -> None:
        with self._lock:
            self._jobs.append((function, args))
            self._ready.notify()
            if self._thread is not None and self._thread.is_alive():
                return
            thread = threading.Thread(target=self._run, daemon=True, name='memory-listing-refresh')
            try:
                thread.start()
            except BaseException:
                self._jobs.pop()
                raise
            self._thread = thread

    def _run(self) -> None:
        while True:
            with self._lock:
                while not self._jobs:
                    self._ready.wait()
                function, args = self._jobs.popleft()
            try:
                function(*args)
            except Exception:
                logger.warning('[MemoryListing] background listing work failed', exc_info=True)


_refresh_worker = _RefreshWorker()


def _submit_refresh(function, *args):
    _refresh_worker.submit(function, *args)


def _key(directory: str, scope: str) -> tuple[str, str]:
    return os.path.normpath(os.path.abspath(directory)), scope


def _queue_resident_drop(handle_box: list[tuple[int, int] | None]) -> None:
    entry = handle_box[0]
    if entry is not None:
        _rb.queue_drop('resident', {'action': 'drop', 'handle': entry[0]}, entry[1])


class ResidentMemoryListing:
    """Per-directory snapshots of the prefetch corpus backed by Rust ResidentListingStore."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._published = threading.Condition(self._lock)
        self._handle_box: list[tuple[int, int] | None] = [None]
        self._finalizer = weakref.finalize(self, _queue_resident_drop, self._handle_box)

    def _ensure_handle_locked(self) -> int:
        entry = self._handle_box[0]
        gen = _rb.daemon_generation()
        if entry is not None and entry[1] == gen and gen > 0:
            return entry[0]
        handle = int(_rb.call('resident', {'action': 'create'})['handle'])
        self._handle_box[0] = (handle, _rb.daemon_generation())
        return handle

    def _call_locked(self, action: str, **kw):
        return _rb.call('resident', {'action': action, 'handle': self._ensure_handle_locked(), **kw}, retry=False)

    def eligible(self, store_dirs, details=None) -> list[dict]:
        keys, gens, walked_ats, sources = [], [], [], []
        for directory, scope in store_dirs:
            key = _key(directory, scope)
            gen, walked_at, source = self._snapshot(key)
            keys.append(list(key))
            gens.append(gen)
            walked_ats.append(walked_at)
            sources.append(source)
        with self._lock:
            res = self._call_locked(
                'eligible_merge', keys=keys, generations=gens, walked_ats=walked_ats,
                sources=sources, now_secs=time.time(), want_details=details is not None,
            )
        if details is not None and res.get('details') is not None:
            details.update(res['details'])
        return res['rows']

    def _snapshot(self, key: tuple[str, str]):
        path, scope = key
        with self._lock:
            while True:
                res = self._call_locked('begin_snapshot', path=path, scope=scope)
                if res['action'] == 'wait':
                    self._published.wait()
                    continue
                if res['action'] == 'load':
                    walk_required = bool(res['walk_required'])
                    captured = None
                    break
                captured = (res['generation'], res['walked_at'])
                start = bool(res['start_refresh'])
                break
        if captured is None:
            return self._load(key, walk_required)
        if start:
            self._start_refresh(key)
        return (*captured, 'resident')

    def _load(self, key: tuple[str, str], walk_required: bool):
        path, scope, source = key[0], key[1], 'walked'
        try:
            loaded = None if walk_required else _load_persisted(path, scope)
            if loaded is not None:
                entries, walked_at, source = loaded[0], loaded[1], 'persisted'
            else:
                walked_at, entries = time.time(), _walk(path, scope)
            self._publish(key, entries, walked_at)
        except BaseException:
            with self._lock:
                self._call_locked('abort_load', path=path, scope=scope)
                self._published.notify_all()
            raise
        with self._lock:
            persisted = [e.record for e in entries] if source == 'persisted' else None
            fin = self._call_locked('finish_load', path=path, scope=scope, source=source, persisted_records=persisted)
        if fin['start_refresh']:
            self._start_refresh(key)
        return fin['generation'], fin['walked_at'], source

    def note_write(self, directory: str, scope: str, name: str) -> None:
        path, scope = key = _key(directory, scope)
        with self._lock:
            if not self._call_locked('begin_note_write', path=path, scope=scope, name=name):
                return
        try:
            written = _read_named_listed_entry(path, scope, name)
        except Exception:
            logger.warning('[MemoryListing] could not read written entry %s in %s; the next read walks the directory',
                           name, path, exc_info=True)
            with self._lock:
                self._call_locked('apply_note_write', path=path, scope=scope, name=name, read_failed=True)
            return
        with self._lock:
            start = self._call_locked(
                'apply_note_write', path=path, scope=scope, name=name,
                entry=_to_json_entry(written) if written is not None else None, read_failed=False,
            )
        if start:
            self._start_refresh(key)

    def _start_refresh(self, key: tuple[str, str]) -> None:
        try:
            _submit_refresh(self._refresh, key)
        except Exception:
            with self._lock:
                self._call_locked('continue_refresh', path=key[0], scope=key[1], force_stop=True)
                self._published.notify_all()
            logger.warning('[MemoryListing] refresh of %s not started; its snapshot stays until the next request',
                           key[0], exc_info=True)

    def _refresh(self, key: tuple[str, str]) -> None:
        path, scope, again = key[0], key[1], True
        try:
            while again:
                walked_at = time.time()
                try:
                    with self._lock:
                        prev_raw = self._call_locked('get_entries', path=path, scope=scope)
                    previous = tuple(_from_json_entry(e) for e in prev_raw) if prev_raw is not None else None
                    self._publish(key, _walk(path, scope, previous, background=True), walked_at)
                    with self._lock:
                        res = self._call_locked('store_if_changed', path=path, scope=scope,
                                                data_dir=_dirs._server_data_dir(), walked_at=walked_at)
                    if res.get('error'):
                        logger.warning('[MemoryListing] snapshot of %s not persisted; a restarted process walks it once: %s',
                                       path, res['error'])
                except Exception:
                    logger.warning('[MemoryListing] refresh of %s failed; the previous snapshot stays',
                                   path, exc_info=True)
                with self._lock:
                    again = bool(self._call_locked('continue_refresh', path=path, scope=scope, force_stop=False))
                    if not again:
                        self._published.notify_all()
        except BaseException:
            with self._lock:
                self._call_locked('continue_refresh', path=path, scope=scope, force_stop=True)
                self._published.notify_all()
            raise

    def _publish(self, key: tuple[str, str], entries, walked_at: float) -> None:
        path, scope = key
        entries_json = [_to_json_entry(e) for e in entries]
        while True:
            with self._lock:
                step = self._call_locked('publish_step', path=path, scope=scope,
                                         entries=entries_json, walked_at=float(walked_at))
                if step['done']:
                    self._published.notify_all()
                    return
                written = step['written']
            try:
                replacements = [_to_json_entry(e) for name in written
                                if (e := _read_named_listed_entry(path, scope, name)) is not None]
            except BaseException:
                with self._lock:
                    self._call_locked('requeue_written', path=path, scope=scope, names=written)
                raise
            entries_json = _rb.call('resident', {
                'action': 'merge_written_entries', 'entries': entries_json,
                'replaced_names': written, 'replacements': replacements,
            })


resident_listing = ResidentMemoryListing()

__all__ = ['ResidentMemoryListing', 'resident_listing']
