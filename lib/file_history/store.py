"""Disk-layer primitives for the file-history store (Rust-backed).

Keeps process-local locking, ``lib.json_store`` cross-process locks,
``lib.cgroup_guard`` page-cache eviction on written backup blobs, and test
monkeypatch seams in Python; delegates snapshot-log I/O, v2 delta indexing,
backup staging, compaction, and GC to pure-Rust ``tofu-core-utils``.
"""
from __future__ import annotations

import base64
import contextlib
import functools
import os
import threading
from collections import OrderedDict
from typing import Iterable

from lib.cgroup_guard import fadvise_dontneed
from lib.error_envelope import _rust_bridge
from lib.log import get_logger
from lib.weak_lock_pool import WeakLockPool

logger = get_logger(__name__)

MAX_VERSIONS_PER_FILE = 20
MAX_BACKUP_SIZE_BYTES = 16 * 1024 * 1024
SOFT_DISK_BUDGET_BYTES = 256 * 1024 * 1024
SNAPSHOT_LOG_REWRITE_BYTES = SOFT_DISK_BUDGET_BYTES // 4
MAX_SNAPSHOT_RECORD_BYTES = 16 * 1024 * 1024
MAX_SNAPSHOT_TAIL_BYTES = 8 * 1024 * 1024
SNAPSHOT_TAIL_READ_CHUNK_BYTES = 64 * 1024
MAX_REFERENCE_CACHE_PROJECTS = 8
MAX_REFERENCE_CACHE_PAIRS = 100_000
MAX_SNAPSHOTS = 2000
COMPACT_CHECK_EVERY = 200

_PROJECT_LOCKS = WeakLockPool(threading.RLock)
_REFERENCE_CACHE: OrderedDict[str, dict] = OrderedDict()
_REFERENCE_CACHE_MUTEX = threading.Lock()


def _abs(base_path: str) -> str:
    return os.path.abspath(base_path)


def _log_call(op: str, base_path: str, **extra):
    return _rust_bridge.call(op, {
        'base_path': _abs(base_path),
        'max_record_bytes': MAX_SNAPSHOT_RECORD_BYTES,
        'max_tail_bytes': MAX_SNAPSHOT_TAIL_BYTES,
        **extra,
    })


def _project_lock(base_path: str) -> threading.RLock:
    return _PROJECT_LOCKS.lock_for(_abs(base_path))


def with_project_lock(f):
    """Serialise mutations to the on-disk store for one project."""
    @functools.wraps(f)
    def wrapper(base_path, *args, **kwargs):
        with _project_lock(base_path):
            return f(base_path, *args, **kwargs)
    return wrapper


def store_dir(base_path: str) -> str:
    return os.path.join(_abs(base_path), '.tofu', 'file-history')


def snapshots_path(base_path: str) -> str:
    return os.path.join(store_dir(base_path), 'snapshots.jsonl')


def tracked_path(base_path: str) -> str:
    return os.path.join(store_dir(base_path), 'tracked.json')


def snapshot_tail_path(base_path: str) -> str:
    return os.path.join(store_dir(base_path), 'snapshot-tail.json')


def backups_dir(base_path: str) -> str:
    return os.path.join(store_dir(base_path), 'backups')


def readme_path(base_path: str) -> str:
    return os.path.join(store_dir(base_path), 'README.txt')


def _hash_rel_path(rel_path: str) -> str:
    return str(_rust_bridge.call('fh_hash_rel_path', {'rel_path': rel_path}))


def backup_blob_path(base_path: str, rel_path: str, version: int) -> str:
    return str(_rust_bridge.call('fh_backup_blob_path', {
        'base_path': _abs(base_path), 'rel_path': rel_path, 'version': int(version),
    }))


def ensure_store(base_path: str) -> str:
    """Idempotent store bootstrap; raises ``FileNotFoundError`` for missing root."""
    return str(_rust_bridge.call('fh_ensure_store', {'base_path': _abs(base_path)}))


def _atomic_write_json(path: str, payload) -> None:
    from lib.json_store import write_json_atomic
    write_json_atomic(path, payload, fsync=True, indent=2)


def _atomic_write_compact_json(path: str, payload) -> None:
    from lib.json_store import write_json_atomic
    write_json_atomic(path, payload, fsync=True, indent=None)


def load_tracked(base_path: str) -> dict:
    from lib.json_store import read_json
    p = tracked_path(base_path)
    data = read_json(p, default={})
    if not isinstance(data, dict):
        logger.warning('[FileHistory] tracked.json malformed (not a dict) at %s — resetting', p)
        return {}
    return data


def save_tracked(base_path: str, tracked: dict) -> None:
    _atomic_write_json(tracked_path(base_path), tracked)


def tracked_index_lock(base_path: str):
    from lib.json_store import locked_path
    return locked_path(tracked_path(base_path))


def highest_version(entry: dict) -> int:
    return max(int(entry.get('latest_version') or 0), int(entry.get('highest_version') or 0))


def _drop_blob_cache(blob_path: str) -> None:
    try:
        fadvise_dontneed(blob_path)
    except Exception as e:
        logger.debug('[FileHistory] fadvise on backup blob skipped: %s', e)


def stage_backup(base_path: str, rel_path: str,
                 *, explicit_content: bytes | str | None = None,
                 task_id: str | None = None) -> int | None:
    """Record the contents of ``rel_path`` as the next backup version."""
    with tracked_index_lock(base_path):
        tracked = load_tracked(base_path)
        req = {
            'base_path': _abs(base_path), 'rel_path': rel_path, 'tracked': tracked,
            'task_id': task_id, 'max_backup_bytes': MAX_BACKUP_SIZE_BYTES,
            'max_versions_per_file': MAX_VERSIONS_PER_FILE,
        }
        if explicit_content is not None:
            if isinstance(explicit_content, str):
                data = explicit_content.encode('utf-8', 'replace')
            elif isinstance(explicit_content, (bytes, bytearray)):
                data = bytes(explicit_content)
            else:
                logger.debug('[FileHistory] _stage_explicit: unsupported type %s for %s',
                             type(explicit_content).__name__, rel_path)
                return None
            if len(data) > MAX_BACKUP_SIZE_BYTES:
                logger.info('[FileHistory] skipping explicit backup of %s (%d bytes > cap %d)',
                            rel_path, len(data), MAX_BACKUP_SIZE_BYTES)
                return None
            res = _rust_bridge.call('fh_stage_explicit', {
                **req, 'content_b64': base64.b64encode(data).decode('ascii'),
            })
        else:
            res = _rust_bridge.call('fh_stage_from_disk', req)
        if res.get('tooLarge'):
            logger.info('[FileHistory] skipping backup of %s (%d bytes > cap %d)',
                        rel_path, int(res.get('size') or 0), MAX_BACKUP_SIZE_BYTES)
        if res.get('copyFailed'):
            logger.debug('[FileHistory] copy backup for %s failed: %s', rel_path, res.get('error'))
        if res.get('writeFailed'):
            logger.warning('[FileHistory] explicit backup write failed for %s: %s',
                           rel_path, res.get('error'))
        if res.get('blobPath'):
            _drop_blob_cache(res['blobPath'])
        if res.get('updated'):
            tracked[rel_path] = res['entry']
            save_tracked(base_path, tracked)
        version = res.get('version')
        if res.get('gcNeeded') and version is not None:
            _gc_old_versions(base_path, rel_path, int(version))
        return version


def _gc_old_versions(base_path: str, rel_path: str, latest: int) -> None:
    if latest - (MAX_VERSIONS_PER_FILE - 1) <= 1:
        return
    referenced = _versions_referenced_by_snapshots(base_path, rel_path)
    if referenced is None:
        logger.debug('[FileHistory] version GC deferred for %s: snapshot refs uncertain', rel_path)
        return
    _rust_bridge.call('fh_gc_old_versions', {
        'base_path': _abs(base_path), 'rel_path': rel_path, 'latest': int(latest),
        'max_versions_per_file': MAX_VERSIONS_PER_FILE, 'referenced': sorted(referenced),
    })


def _snapshot_log_fingerprint(base_path: str) -> dict | None:
    return _rust_bridge.call('fh_snapshot_log_fingerprint', {'base_path': _abs(base_path)})


def _reference_cache_evict_locked() -> None:
    while (
        len(_REFERENCE_CACHE) > MAX_REFERENCE_CACHE_PROJECTS
        or sum(int(i.get('pairCount') or 0) for i in _REFERENCE_CACHE.values()) > MAX_REFERENCE_CACHE_PAIRS
    ):
        _REFERENCE_CACHE.popitem(last=False)


def _reference_cache_get(base_path: str) -> dict | None:
    key = _abs(base_path)
    fingerprint = _snapshot_log_fingerprint(base_path)
    with _REFERENCE_CACHE_MUTEX:
        entry = _REFERENCE_CACHE.get(key)
        if entry is None or entry.get('fingerprint') != fingerprint:
            _REFERENCE_CACHE.pop(key, None)
            return None
        _REFERENCE_CACHE.move_to_end(key)
        return entry


def _reference_cache_put(base_path: str, fingerprint: dict | None, references: dict[str, set[int]]) -> None:
    pair_count = sum(len(vs) for vs in references.values())
    if fingerprint is None or pair_count > MAX_REFERENCE_CACHE_PAIRS:
        return
    key = _abs(base_path)
    with _REFERENCE_CACHE_MUTEX:
        _REFERENCE_CACHE[key] = {'fingerprint': fingerprint, 'references': references, 'pairCount': pair_count}
        _REFERENCE_CACHE.move_to_end(key)
        _reference_cache_evict_locked()


def _reference_cache_advance(
    base_path: str, old_fingerprint: dict | None, new_fingerprint: dict | None, files: dict,
) -> None:
    key = _abs(base_path)
    with _REFERENCE_CACHE_MUTEX:
        entry = _REFERENCE_CACHE.get(key)
        if entry is None or entry.get('fingerprint') != old_fingerprint:
            _REFERENCE_CACHE.pop(key, None)
            return
        references = entry['references']
        pair_count = int(entry.get('pairCount') or 0)
        for rel_path, version in files.items():
            if isinstance(version, int) and not isinstance(version, bool) and version > 0:
                vs = references.setdefault(rel_path, set())
                if version not in vs:
                    vs.add(version)
                    pair_count += 1
        if new_fingerprint is None or pair_count > MAX_REFERENCE_CACHE_PAIRS:
            _REFERENCE_CACHE.pop(key, None)
            return
        entry['fingerprint'] = new_fingerprint
        entry['pairCount'] = pair_count
        _REFERENCE_CACHE.move_to_end(key)
        _reference_cache_evict_locked()


def _versions_referenced_by_snapshots(base_path: str, rel_path: str) -> set[int] | None:
    cached = _reference_cache_get(base_path)
    if cached is not None:
        return set(cached['references'].get(rel_path, ()))
    fp_before = _snapshot_log_fingerprint(base_path)
    try:
        res = _rust_bridge.call('fh_collect_snapshot_refs', {
            'snapshots': list(iter_snapshots(base_path)),
            'rel_path': rel_path, 'max_pairs': MAX_REFERENCE_CACHE_PAIRS,
        })
        fp_after = _snapshot_log_fingerprint(base_path)
        if fp_before != fp_after:
            return None
        if res['cacheable']:
            _reference_cache_put(base_path, fp_after, {k: set(v) for k, v in res['references'].items()})
        return set(res['targetVersions'])
    except Exception as error:
        logger.debug('[FileHistory] snapshot scan for refs failed: %s', error)
        return None


def _publish_tail_payload(base_path: str, tail_payload: dict | None) -> None:
    if tail_payload is None:
        return
    try:
        _atomic_write_compact_json(snapshot_tail_path(base_path), tail_payload)
    except Exception as error:
        logger.debug('[FileHistory] snapshot tail cache write skipped: %s', error)


def _iter_materialized_snapshot_entries(base_path: str) -> Iterable[tuple[dict, int]]:
    rows = _rust_bridge.call('fh_read_materialized_snapshots', {
        'base_path': _abs(base_path), 'max_record_bytes': MAX_SNAPSHOT_RECORD_BYTES,
    })
    for row in rows:
        yield row['snapshot'], int(row['deltaDepth'])


def iter_snapshots(base_path: str) -> Iterable[dict]:
    for snapshot, _depth in _iter_materialized_snapshot_entries(base_path):
        yield snapshot


@with_project_lock
def append_snapshot_record(base_path: str, record: dict) -> int:
    ensure_store(base_path)
    from lib.json_store import locked_path

    with locked_path(snapshots_path(base_path)):
        res = _log_call('fh_append_snapshot_record', base_path, record=record)
        _publish_tail_payload(base_path, res.get('tailPayload'))
        files = record.get('files') if isinstance(record, dict) else None
        if isinstance(files, dict):
            _reference_cache_advance(base_path, res.get('oldFingerprint'), res.get('newFingerprint'), files)
        return int(res['snapshotCount'])


def latest_snapshot_id(base_path: str) -> str | None:
    return _log_call('fh_latest_snapshot_id', base_path)


def find_latest_snapshot_id_by_metadata(
    base_path: str, *, task_id: str | None = None, conv_id: str | None = None,
) -> str | None:
    if not task_id and not conv_id:
        return None
    return _log_call('fh_find_latest_by_metadata', base_path, task_id=task_id, conv_id=conv_id)


def get_snapshot_file_maps(base_path: str, from_id: str | None, to_id: str) -> tuple[dict, dict] | None:
    if not to_id:
        return None
    res = _log_call('fh_get_snapshot_file_maps', base_path, from_id=from_id, to_id=to_id)
    return (res['fromFiles'], res['toFiles']) if res is not None else None


def find_snapshot(base_path: str, snapshot_id: str) -> dict | None:
    return _log_call('fh_find_snapshot', base_path, snapshot_id=snapshot_id) if snapshot_id else None


def find_snapshot_with_previous(base_path: str, snapshot_id: str) -> tuple[dict | None, dict | None]:
    if not snapshot_id:
        return None, None
    res = _log_call('fh_find_snapshot_with_previous', base_path, snapshot_id=snapshot_id)
    return res.get('target'), res.get('previous')


def read_blob(base_path: str, rel_path: str, version: int) -> bytes | None:
    try:
        with open(backup_blob_path(base_path, rel_path, version), 'rb') as f:
            return f.read()
    except FileNotFoundError as _e_audit:
        logger.debug('[store] read_blob caught %s: %s', type(_e_audit).__name__, _e_audit)
        return None
    except OSError as e:
        logger.warning('[FileHistory] read blob v%d for %s failed: %s', version, rel_path, e)
        return None


@with_project_lock
def compact_store(base_path: str) -> dict:
    """Trim ``snapshots.jsonl`` to ``MAX_SNAPSHOTS`` and reclaim orphan blobs."""
    ensure_store(base_path)
    path = snapshots_path(base_path)
    from lib.json_store import locked_path

    with locked_path(path):
        plan = _log_call('fh_compact_prepare', base_path,
                         max_snapshots=MAX_SNAPSHOTS, rewrite_bytes=SNAPSHOT_LOG_REWRITE_BYTES)
        action, result = plan['action'], plan['result']
        if action == 'noop':
            _publish_tail_payload(base_path, plan.get('tailPayload'))
            return result
        if action == 'refused':
            logger.warning(
                '[FileHistory] compact_store: refusing rewrite of %d raw row(s) '
                'with only %d materializable snapshot(s)',
                plan['rawRecordCount'], plan['snapshotCount'],
            )
            return result
        if action != 'replace':
            if action == 'failed':
                logger.warning('[FileHistory] compact_store: rewrite failed: %s', plan.get('error'))
            return result

        temporary = plan['tempPath']
        try:
            os.replace(temporary, path)
        except Exception as error:
            logger.warning('[FileHistory] compact_store: rewrite failed: %s', error)
            with contextlib.suppress(OSError):
                os.unlink(temporary)
            return result

        fin = _rust_bridge.call('fh_compact_finalize', {
            'base_path': _abs(base_path), 'written': plan['written'],
            'latest': plan.get('latest'), 'previous': plan.get('previous'),
            'delta_depth': plan['deltaDepth'], 'references': plan.get('references'),
            'tracked': load_tracked(base_path), 'max_tail_bytes': MAX_SNAPSHOT_TAIL_BYTES,
        })
        result.update(
            snapshots_after=int(plan['written']),
            bytes_after=int(fin['bytesAfter']),
            blobs_removed=int(fin['blobsRemoved']),
        )
        _publish_tail_payload(base_path, fin.get('tailPayload'))
        _reference_cache_put(base_path, fin.get('fingerprint'),
                             {k: set(v) for k, v in (plan.get('references') or {}).items()})
        logger.info(
            '[FileHistory] compacted store: %d → %d snapshots, %d → %d bytes, %d orphan blob(s) removed',
            result['snapshots_before'], result['snapshots_after'],
            result['bytes_before'], result['bytes_after'], result['blobs_removed'],
        )
        return result


def maybe_compact_store(base_path: str, snapshot_count: int) -> None:
    if snapshot_count <= 0:
        return
    try:
        oversized_log = os.path.getsize(snapshots_path(base_path)) > SNAPSHOT_LOG_REWRITE_BYTES
    except OSError:
        oversized_log = False
    if not oversized_log and snapshot_count % COMPACT_CHECK_EVERY != 0:
        return
    try:
        compact_store(base_path)
    except Exception as e:
        logger.debug('[FileHistory] maybe_compact_store skipped: %s', e)
