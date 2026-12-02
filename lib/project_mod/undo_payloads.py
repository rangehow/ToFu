"""Immutable undo content behind the project undo journal authority.

Reference validation, pack payload reading/verification, compaction chunk
planning, removed-pack diffing, and orphan candidate scanning live in Rust
(`undo_intents_core.rs`); Python keeps POSIX flock & fsync durability hooks.
"""
import base64
import hashlib
import os
from pathlib import Path
import re
import time
import uuid

from lib.project_mod import _rust_bridge, file_lock
from lib.tools.execution_timing import timing_phase

FIELDS = ('originalContent', 'reversePatch')
KIND = 'undo-payload-v1'


def is_reference(value):
    return isinstance(value, dict) and value.get('kind') == KIND


def validate_reference(value):
    _rust_bridge.call('up_validate_reference', {'value': value})


def _directory(session_dir):
    return Path(session_dir) / 'undo-payloads-v1'


def _open_directory(session_dir, *, create=False):
    directory = _directory(session_dir)
    if create:
        try:
            os.mkdir(directory, 0o700)
        except FileExistsError:
            pass
        parent = os.open(session_dir, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            os.fsync(parent)
        finally:
            os.close(parent)
    return os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)


def read_payload(session_dir, reference):
    validate_reference(reference)
    with timing_phase('undo_payload_read', bytes_read=reference['bytes']):
        return _rust_bridge.call('up_read_payload', {
            'session_dir': str(session_dir), 'reference': reference,
        })


def compact_records(session_dir, records, *, buffer_budget=4 * 1024 * 1024, hold=None):
    """Pack new/legacy contents once; existing references never read old payloads."""
    plan = _rust_bridge.call('up_plan_compaction', {
        'records': list(records), 'buffer_budget': int(buffer_budget),
    })
    result = plan['records']
    chunks_b64 = plan['chunks_b64']
    slots = plan['slots']
    if not chunks_b64:
        return result

    directory = _open_directory(session_dir, create=True)
    chunk_packs = []
    try:
        for chunk_b64 in chunks_b64:
            blob = base64.b64decode(chunk_b64)
            pack = hashlib.sha256(uuid.uuid4().bytes + blob).hexdigest()
            temporary = '.payload-' + uuid.uuid4().hex
            try:
                descriptor = os.open(
                    temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                    0o600, dir_fd=directory)
                if hold is not None:
                    try:
                        file_lock.lock(descriptor, shared=True, blocking=True)
                        hold.append(os.dup(descriptor))
                    except BaseException:
                        os.close(descriptor)
                        raise
                with timing_phase('undo_payload_write', bytes_written=len(blob), records=1):
                    with os.fdopen(descriptor, 'wb') as handle:
                        handle.write(blob)
                        handle.flush()
                        os.fsync(handle.fileno())
                os.replace(temporary, pack + '.pack', src_dir_fd=directory, dst_dir_fd=directory)
                temporary = None
                os.fsync(directory)
                chunk_packs.append(pack)
            finally:
                if temporary is not None:
                    try:
                        os.unlink(temporary, dir_fd=directory)
                    except FileNotFoundError:
                        pass
    finally:
        os.close(directory)

    for slot in slots:
        result[slot['rec_idx']][slot['field']] = {
            'kind': KIND,
            'digest': slot['digest'],
            'bytes': slot['bytes'],
            'pack': chunk_packs[slot['chunk_idx']],
            'offset': slot['offset'],
        }
    return result


def hydrate_record(session_dir, record):
    result = dict(record)
    for field in FIELDS:
        if is_reference(result.get(field)):
            result[field] = read_payload(session_dir, result[field])
            if field == 'originalContent' and not isinstance(result[field], str):
                raise ValueError('Invalid original undo payload')
            if field == 'reversePatch' and (not isinstance(result[field], dict)
                    or not all(isinstance(result[field].get(key), str) for key in ('search', 'replace'))):
                raise ValueError('Invalid reverse undo payload')
    return result


def reclaim_removed(session_dir, before, after):
    """Reclaim only payloads removed by a confirmed index rewrite (rewrite lock held)."""
    removed = _rust_bridge.call('up_removed_packs', {
        'before': list(before), 'after': list(after),
    })
    if not removed:
        return
    directory = _open_directory(session_dir)
    try:
        for digest in removed:
            try:
                os.unlink(digest + '.pack', dir_fd=directory)
            except FileNotFoundError:
                pass
        os.fsync(directory)
    finally:
        os.close(directory)


def reclaim_orphans(session_dir, records, *, committed_since, minimum_age_seconds=60):
    """One complete pass over unreferenced crash artifacts; caller holds the rewrite lock."""
    scanned = _rust_bridge.call('up_scan_orphan_candidates', {
        'session_dir': str(session_dir), 'records': list(records),
        'now_s': time.time(), 'min_age_s': float(minimum_age_seconds),
    })
    if not scanned['exists']:
        return 0
    candidates = scanned['candidates']
    if not candidates:
        return 0
    directory = _open_directory(session_dir)
    removed = 0
    try:
        held = []
        try:
            for name in candidates:
                try:
                    descriptor = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK,
                                         dir_fd=directory)
                except FileNotFoundError:
                    continue
                try:
                    file_lock.lock(descriptor, shared=False, blocking=False)
                except BlockingIOError:
                    os.close(descriptor)
                    continue
                except BaseException:
                    os.close(descriptor)
                    raise
                held.append((name, descriptor))
            late = set()
            if held:
                late = {value['pack'] for row in committed_since() for field in FIELDS
                        if is_reference(value := row.get(field))}
            for name, descriptor in held:
                pack = re.fullmatch(r'([0-9a-f]{64})\.pack', name)
                if pack and pack[1] in late:
                    continue
                try:
                    current = os.stat(name, dir_fd=directory, follow_symlinks=False)
                except FileNotFoundError:
                    continue
                locked = os.fstat(descriptor)
                if (current.st_dev, current.st_ino) == (locked.st_dev, locked.st_ino):
                    os.unlink(name, dir_fd=directory)
                    removed += 1
        finally:
            for _, descriptor in held:
                os.close(descriptor)
        if removed:
            os.fsync(directory)
    finally:
        os.close(directory)
    return removed
