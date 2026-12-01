"""Resident memory listing: prefetch corpus without a walk on the read path (Rust-backed)."""

from __future__ import annotations

import itertools
import os
import threading
import time
from collections import deque

from lib.json_store import write_text_atomic
from lib.log import get_logger
from lib.memory import _rust_bridge as _rb

from . import _dirs
from ._files import ListedMemoryEntry, _list_entries_in_dir, _read_named_listed_entry

logger = get_logger(__name__)

_SNAPSHOT_SCHEMA = 1
_SNAPSHOT_SUBDIR = os.path.join('cache', 'memory-listing')
_generations = itertools.count(1)


class _Directory:
    __slots__ = ('path', 'scope', 'entries', 'walked_at', 'generation',
                 'refreshing', 'refresh_queued', 'written', 'walk_required', 'persisted')

    def __init__(self, path: str, scope: str) -> None:
        self.path = path
        self.scope = scope
        self.entries: tuple[ListedMemoryEntry, ...] | None = None
        self.walked_at = 0.0
        self.generation = 0
        self.refreshing = False
        self.refresh_queued = False
        self.written: set[str] = set()
        self.walk_required = False
        self.persisted: tuple[dict, ...] | None = None


def _walk_order(entry: ListedMemoryEntry) -> tuple[bool, str]:
    return bool(entry.record['is_package']), entry.name


def _with_entries(entries, directory: str, scope: str, names):
    names = set(names)
    kept = [entry for entry in entries if entry.name not in names]
    for name in names:
        entry = _read_named_listed_entry(directory, scope, name)
        if entry is not None:
            kept.append(entry)
    return tuple(sorted(kept, key=_walk_order))


def _walk(directory: str, scope: str, previous=(), *, background=False):
    return tuple(_list_entries_in_dir(
        directory, scope, {entry.name: entry for entry in previous or ()}, overlap=not background))


def _snapshot_path(directory: str, scope: str) -> str:
    stem = _rb.call('storage', {'action': 'snapshot_identity_hex', 'directory': directory, 'scope': scope})
    return os.path.join(_dirs._server_data_dir(), _SNAPSHOT_SUBDIR, stem + '.json')


def _load_persisted(directory: str, scope: str):
    try:
        with open(_snapshot_path(directory, scope), encoding='utf-8') as handle:
            raw = handle.read()
    except FileNotFoundError:
        return None
    except OSError:
        logger.debug('[MemoryListing] persisted snapshot of %s is unusable', directory, exc_info=True)
        return None
    parsed = _rb.call('storage', {
        'action': 'parse_persisted_snapshot', 'raw_json': raw, 'directory': directory, 'scope': scope,
    })
    if parsed is None:
        return None
    entries = tuple(ListedMemoryEntry(name, rec, None, False) for name, rec in parsed['entries'])
    return entries, float(parsed['walked_at'])


def _persist(directory: str, scope: str, entries, walked_at: float) -> None:
    path = _snapshot_path(directory, scope)
    payload = _rb.call('storage', {
        'action': 'serialize_persisted_snapshot',
        'directory': directory, 'scope': scope,
        'entries': [[e.name, e.record] for e in entries],
        'walked_at': float(walked_at),
    })
    os.makedirs(os.path.dirname(path), exist_ok=True)
    write_text_atomic(path, payload, fsync=False, mode=0o600)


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


class ResidentMemoryListing:
    """Per-directory snapshots of the prefetch corpus, kept fresh off the path."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._published = threading.Condition(self._lock)
        self._directories: dict[tuple[str, str], _Directory] = {}
        self._merged: tuple[tuple, tuple, list[dict]] | None = None

    def _directory_locked(self, key) -> _Directory:
        state = self._directories.get(key)
        if state is None:
            state = self._directories[key] = _Directory(*key)
        return state

    def eligible(self, store_dirs, details=None) -> list[dict]:
        keys, snapshots, sources = [], [], set()
        for directory, scope in store_dirs:
            key = _key(directory, scope)
            entries, generation, walked_at, source = self._snapshot(key)
            keys.append(key)
            snapshots.append((entries, generation, walked_at))
            sources.add(source)
        keys_t = tuple(keys)
        generations = tuple(s[1] for s in snapshots)
        merged = self._merged
        if merged is not None and merged[0] == keys_t and merged[1] == generations:
            rows = merged[2]
        else:
            rows = self._merge(s[0] for s in snapshots)
            self._merged = (keys_t, generations, rows)
        if details is not None:
            oldest = min((s[2] for s in snapshots), default=None)
            details.update(
                listing=('walked' if 'walked' in sources else
                         'persisted' if 'persisted' in sources else 'resident'),
                snapshotAgeMs=(0.0 if oldest is None else max(0.0, time.time() - oldest) * 1000))
        return list(rows)

    @staticmethod
    def _merge(directories) -> list[dict]:
        return _rb.call('storage', {
            'action': 'merge_listing_snapshots',
            'directories': [[e.record for e in entries] for entries in directories],
        })

    def _snapshot(self, key):
        with self._lock:
            state = self._directory_locked(key)
            while state.entries is None and state.refreshing:
                self._published.wait()
            if state.entries is None:
                state.refreshing = True
                walk_required = state.walk_required
                captured = None
            else:
                captured = (state.entries, state.generation, state.walked_at)
                start = self._request_refresh_locked(state)
        if captured is None:
            return self._load(state, walk_required)
        if start:
            self._start_refresh(state)
        return (*captured, 'resident')

    def _load(self, state: _Directory, walk_required: bool):
        source = 'walked'
        try:
            loaded = None if walk_required else _load_persisted(state.path, state.scope)
            if loaded is not None:
                entries, walked_at = loaded
                source = 'persisted'
            else:
                walked_at = time.time()
                entries = _walk(state.path, state.scope)
            self._publish(state, entries, walked_at)
        except BaseException:
            with self._lock:
                state.refreshing = False
                self._published.notify_all()
            raise
        with self._lock:
            if source == 'persisted':
                state.persisted = tuple(entry.record for entry in entries)
            captured = (state.entries, state.generation, state.walked_at)
            state.refreshing = False
            state.refresh_queued = False
            start = self._request_refresh_locked(state)
        if start:
            self._start_refresh(state)
        return (*captured, source)

    def note_write(self, directory: str, scope: str, name: str) -> None:
        path, scope = key = _key(directory, scope)
        with self._lock:
            state = self._directory_locked(key)
            if state.refreshing or state.entries is None:
                state.written.add(name)
            if state.entries is None:
                return
        try:
            written = _read_named_listed_entry(path, scope, name)
        except Exception:
            logger.warning('[MemoryListing] could not read written entry %s in %s; the next read walks the directory',
                           name, path, exc_info=True)
            with self._lock:
                state.entries = None
                state.walk_required = True
            return
        with self._lock:
            if state.entries is None:
                return
            kept = [entry for entry in state.entries if entry.name != name]
            if written is not None:
                kept.append(written)
                kept.sort(key=_walk_order)
            state.entries = tuple(kept)
            state.generation = next(_generations)
            start = self._request_refresh_locked(state)
        if start:
            self._start_refresh(state)

    @staticmethod
    def _request_refresh_locked(state: _Directory) -> bool:
        if state.refreshing:
            state.refresh_queued = True
            return False
        state.refreshing = True
        return True

    def _continue_locked(self, state: _Directory) -> bool:
        if state.refresh_queued:
            state.refresh_queued = False
            return True
        state.refreshing = False
        self._published.notify_all()
        return False

    def _start_refresh(self, state: _Directory) -> None:
        try:
            _submit_refresh(self._refresh, state)
        except Exception:
            with self._lock:
                state.refresh_queued = False
                self._continue_locked(state)
            logger.warning('[MemoryListing] refresh of %s not started; its snapshot stays until the next request',
                           state.path, exc_info=True)

    def _refresh(self, state: _Directory) -> None:
        again = True
        try:
            while again:
                walked_at = time.time()
                try:
                    with self._lock:
                        previous = state.entries
                    self._publish(state, _walk(state.path, state.scope, previous, background=True), walked_at)
                    self._store(state, walked_at)
                except Exception:
                    logger.warning('[MemoryListing] refresh of %s failed; the previous snapshot stays',
                                   state.path, exc_info=True)
                with self._lock:
                    again = self._continue_locked(state)
        except BaseException:
            with self._lock:
                state.refresh_queued = False
                self._continue_locked(state)
            raise

    def _publish(self, state: _Directory, entries, walked_at: float) -> None:
        entries = tuple(entries)
        while True:
            with self._lock:
                written, state.written = state.written, set()
                current = state.entries
            if written:
                try:
                    entries = _with_entries(entries, state.path, state.scope, written)
                except BaseException:
                    with self._lock:
                        state.written |= written
                    raise
                continue
            unchanged = entries == current
            with self._lock:
                if state.written:
                    continue
                if not unchanged:
                    state.entries = entries
                    state.generation = next(_generations)
                state.walked_at = walked_at
                state.walk_required = False
                self._published.notify_all()
                return

    def _store(self, state: _Directory, walked_at: float) -> None:
        with self._lock:
            entries = state.entries
        if entries is None:
            return
        records = tuple(entry.record for entry in entries)
        if records == state.persisted:
            state.persisted = records
            return
        try:
            _persist(state.path, state.scope, entries, walked_at)
        except (OSError, TypeError, ValueError):
            logger.warning('[MemoryListing] snapshot of %s not persisted; a restarted process walks it once',
                           state.path, exc_info=True)
            return
        state.persisted = records


resident_listing = ResidentMemoryListing()

__all__ = ['ResidentMemoryListing', 'resident_listing']
